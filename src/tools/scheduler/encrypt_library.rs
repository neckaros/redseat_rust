use crate::{
    domain::{ElementAction, library::LibraryStatusMessage},
    error::{RsError, RsResult},
    model::{
        ModelController,
        image_files::{CONVERTING_SUFFIX, ENCRYPTING_SUFFIX, IMAGE_FOLDERS},
        libraries::{LibraryEncryptionItem, LibraryEncryptionJob},
        library_crypt::{FileKeys, StoredStream, image_file_subject, library_writer},
        users::ConnectedUser,
    },
    plugins::sources::{AsyncReadPinBox, Source},
    tools::{
        get_time,
        log::{LogServiceType, log_error},
    },
};
use axum::async_trait;
use nanoid::nanoid;
use redseat_crypto::v2::Subject;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::PathBuf, pin::Pin};
use tokio::{
    fs,
    io::{AsyncWrite, AsyncWriteExt, BufReader, BufWriter, copy},
};

use super::{RsSchedulerTask, RsSchedulerWhen, RsTaskType};

const RETRY_DELAY_SECONDS: u64 = 60;
const MAX_RETRIES: u32 = 5;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EncryptLibraryTask {
    pub job_id: String,
    pub library_id: String,
}

impl EncryptLibraryTask {
    pub fn new(job_id: String, library_id: String) -> Self {
        Self { job_id, library_id }
    }
}

#[async_trait]
impl RsSchedulerTask for EncryptLibraryTask {
    async fn execute(&self, mc: ModelController) -> RsResult<()> {
        match self.run(&mc).await {
            Ok(()) => Ok(()),
            Err(error) => {
                let message = format!("{error:#}");
                log_error(
                    LogServiceType::Scheduler,
                    format!(
                        "Library encryption job {} for {} will retry: {}",
                        self.job_id, self.library_id, message
                    ),
                );
                mc.store
                    .set_library_encryption_error(&self.job_id, Some(message.clone()))
                    .await?;
                let retry_count = mc
                    .store
                    .increment_library_encryption_retry(&self.job_id)
                    .await?;
                if retry_count >= MAX_RETRIES {
                    mc.store
                        .fail_library_encryption_job(&self.job_id, message.clone())
                        .await?;
                    mc.send_library_status(LibraryStatusMessage {
                        library: self.library_id.clone(),
                        message: format!("encryption-failed: {message}"),
                    });
                    return Ok(());
                }
                mc.send_library_status(LibraryStatusMessage {
                    library: self.library_id.clone(),
                    message: format!("encryption-retry: {message}"),
                });
                mc.scheduler
                    .add(
                        RsTaskType::EncryptLibrary,
                        RsSchedulerWhen::At(
                            get_time().as_secs().saturating_add(RETRY_DELAY_SECONDS),
                        ),
                        self.clone(),
                    )
                    .await?;
                Ok(())
            }
        }
    }
}

impl EncryptLibraryTask {
    async fn run(&self, mc: &ModelController) -> RsResult<()> {
        let Some(mut job) = mc
            .store
            .get_library_encryption_job(&self.library_id)
            .await?
        else {
            return Ok(());
        };
        if job.id != self.job_id || !job.is_active() {
            return Ok(());
        }
        mc.store.set_library_encryption_error(&job.id, None).await?;

        if !job.snapshot_complete {
            let items = Self::snapshot_items(mc, &job).await?;
            mc.store
                .set_library_encryption_snapshot(&job.id, items)
                .await?;
            job = mc
                .store
                .get_library_encryption_job(&self.library_id)
                .await?
                .ok_or_else(|| RsError::Error("Encryption job disappeared".to_string()))?;
        }

        if job.phase == "running" {
            mc.send_library_status(LibraryStatusMessage {
                library: self.library_id.clone(),
                message: "encryption-running".to_string(),
            });
            let mut items = mc.store.list_library_encryption_items(&job.id).await?;
            for item in &mut items {
                if Self::local_prepared_stage_needs_rebuild(&job, item) {
                    mc.store
                        .reset_library_encryption_item_pending(&item.id)
                        .await?;
                    item.staged_source = None;
                    item.state = "pending".to_string();
                }
                if item.state == "pending" {
                    item.staged_source = Some(Self::prepare_item(mc, &job, item).await?);
                    item.state = "prepared".to_string();
                }
                if item.state == "prepared" {
                    Self::commit_item(mc, &job, item).await?;
                } else if item.state == "committed" {
                    Self::cleanup_committed_item(mc, &job, item).await?;
                }
            }

            mc.store
                .set_library_password(&job.library_id, job.target_password.clone())
                .await?;
            let library = mc
                .store
                .get_library(&job.library_id)
                .await?
                .ok_or_else(|| RsError::Error("Library disappeared during encryption".into()))?;
            mc.cache_update_library(library.clone()).await;
            mc.store.complete_library_encryption_job(&job.id).await?;
            mc.send_library(crate::domain::library::LibraryMessage {
                action: ElementAction::Updated,
                library,
            });
            mc.send_library_status(LibraryStatusMessage {
                library: self.library_id.clone(),
                message: "encryption-completed".to_string(),
            });
        }
        Ok(())
    }

    async fn snapshot_items(
        mc: &ModelController,
        job: &LibraryEncryptionJob,
    ) -> RsResult<Vec<LibraryEncryptionItem>> {
        let source = mc.source_for_library_unchecked(&job.library_id).await?;
        let mut items = Vec::new();
        let mut local_paths = HashSet::new();
        let mut remote_sources = HashSet::new();

        for (media_id, media_source) in mc.get_all_media_id_sources(&job.library_id).await? {
            if let Some(path) = source.local_path(&media_source) {
                let path = path.to_string_lossy().into_owned();
                if local_paths.insert(path.clone()) {
                    items.push(Self::item(&job.id, "local", Some(media_id), path));
                }
            } else if remote_sources.insert(media_source.clone()) {
                items.push(Self::item(&job.id, "remote", Some(media_id), media_source));
            }
        }

        let local = mc
            .library_source_for_library_unchecked(&job.library_id)
            .await?;
        if let Some(root) = local.local_path("") {
            for folder in IMAGE_FOLDERS {
                for path in Self::files_below(root.join(folder)).await? {
                    let path = path.to_string_lossy().into_owned();
                    if local_paths.insert(path.clone()) {
                        items.push(Self::item(&job.id, "local", None, path));
                    }
                }
            }
        }
        Ok(items)
    }

    fn item(
        job_id: &str,
        kind: &str,
        media_id: Option<String>,
        source: String,
    ) -> LibraryEncryptionItem {
        LibraryEncryptionItem {
            id: nanoid!(),
            job_id: job_id.to_string(),
            kind: kind.to_string(),
            media_id,
            source,
            staged_source: None,
            state: "pending".to_string(),
        }
    }

    async fn files_below(root: PathBuf) -> RsResult<Vec<PathBuf>> {
        let mut result = Vec::new();
        let mut pending = vec![root];
        while let Some(folder) = pending.pop() {
            let mut entries = match fs::read_dir(&folder).await {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            while let Some(entry) = entries.next_entry().await? {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.is_file()
                    && !path.to_string_lossy().contains(".redseat-encryption-")
                    && ![CONVERTING_SUFFIX, ENCRYPTING_SUFFIX]
                        .iter()
                        .any(|suffix| path.to_string_lossy().ends_with(suffix))
                {
                    result.push(path);
                }
            }
        }
        Ok(result)
    }

    async fn prepare_item(
        mc: &ModelController,
        job: &LibraryEncryptionJob,
        item: &LibraryEncryptionItem,
    ) -> RsResult<String> {
        match item.kind.as_str() {
            "local" => Self::prepare_local(mc, job, item).await,
            "remote" => Self::prepare_remote(mc, job, item).await,
            kind => Err(RsError::Error(format!(
                "Unknown library encryption item kind {kind}"
            ))),
        }
    }

    async fn prepare_local(
        mc: &ModelController,
        job: &LibraryEncryptionJob,
        item: &LibraryEncryptionItem,
    ) -> RsResult<String> {
        let path = PathBuf::from(&item.source);
        if !path.exists() {
            return Err(RsError::Error(format!(
                "Encryption source file is missing: {}",
                path.display()
            )));
        }
        let staged = Self::local_stage_path(&path, &job.id, &item.id);
        if staged.exists() {
            fs::remove_file(&staged).await?;
        }
        let (subject, former) = Self::item_subjects(mc, job, item).await?;
        let input: AsyncReadPinBox = Box::pin(BufReader::new(fs::File::open(&path).await?));
        let (input, _) = Self::plain_input(input, None, job, &former).await?;
        let output: Pin<Box<dyn AsyncWrite + Send>> =
            Box::pin(BufWriter::new(fs::File::create(&staged).await?));
        Self::write_output(input, output, job, &subject).await?;
        // Opened to be written: Windows refuses to flush a file that is only read.
        fs::File::options()
            .write(true)
            .open(&staged)
            .await?
            .sync_all()
            .await?;
        Self::sync_parent(&staged).await?;
        let staged = staged.to_string_lossy().into_owned();
        mc.store
            .mark_library_encryption_item_prepared(&item.id, &staged)
            .await?;
        Ok(staged)
    }

    async fn prepare_remote(
        mc: &ModelController,
        job: &LibraryEncryptionJob,
        item: &LibraryEncryptionItem,
    ) -> RsResult<String> {
        let source = mc.source_for_library_unchecked(&job.library_id).await?;
        let source_read = source.get_file(&item.source, None).await?;
        let file = source_read
            .into_reader(
                Some(&job.library_id),
                None,
                None,
                Some((mc.clone(), &ConnectedUser::ServerAdmin)),
                None,
            )
            .await?;
        let (subject, former) = Self::item_subjects(mc, job, item).await?;
        let (input, size) = Self::plain_input(file.stream, file.size, job, &former).await?;
        let output_size = match (Self::keys(&job.target_password)?, size) {
            (Some(keys), Some(size)) => Some(keys.stored_size(&subject, size)?),
            (_, size) => size,
        };
        let (staged_source, writer) = source
            .writer(&item.source, output_size, file.mime.clone())
            .await?;
        Self::write_output(input, writer, job, &subject).await?;
        let staged_source = staged_source.await??;
        if staged_source == item.source {
            return Err(RsError::Error(
                "Source provider cannot stage encryption uploads under a new identifier".into(),
            ));
        }
        mc.store
            .mark_library_encryption_item_prepared(&item.id, &staged_source)
            .await?;
        Ok(staged_source)
    }

    fn keys(stored: &Option<String>) -> RsResult<Option<FileKeys>> {
        stored.as_deref().map(FileKeys::parse).transpose()
    }

    /// What an item is encrypted as once done, and what it may be now.
    async fn item_subjects(
        mc: &ModelController,
        job: &LibraryEncryptionJob,
        item: &LibraryEncryptionItem,
    ) -> RsResult<(Subject, Vec<Subject>)> {
        let Some(media_id) = &item.media_id else {
            let images = mc
                .library_source_for_library_unchecked(&job.library_id)
                .await?;
            let subject = image_file_subject(images.root(), std::path::Path::new(&item.source));
            return Ok((subject.clone(), vec![subject]));
        };
        let store = mc.store.get_library_store(&job.library_id)?;
        let source = store.get_media_source(media_id).await?;
        let former = match source {
            Some(media) => {
                mc.media_subjects(&job.library_id, media_id, &media.source)
                    .await?
            }
            None => Vec::new(),
        };
        Ok((Subject::media(media_id), former))
    }

    /// The plain bytes of a stored file, in any version of the format, and their size.
    async fn plain_input(
        input: AsyncReadPinBox,
        stored_size: Option<u64>,
        job: &LibraryEncryptionJob,
        expected: &[Subject],
    ) -> RsResult<(AsyncReadPinBox, Option<u64>)> {
        match Self::keys(&job.source_password)? {
            Some(keys) => (StoredStream::open(input).await?).decrypt(&keys, expected, stored_size),
            None => Ok((input, stored_size)),
        }
    }

    async fn write_output(
        mut input: AsyncReadPinBox,
        output: Pin<Box<dyn AsyncWrite + Send>>,
        job: &LibraryEncryptionJob,
        subject: &Subject,
    ) -> RsResult<()> {
        let keys = Self::keys(&job.target_password)?;
        let mut output = library_writer(keys.as_ref(), subject, output)?;
        copy(&mut input, &mut output).await?;
        output.flush().await?;
        output.shutdown().await?;
        Ok(())
    }

    fn local_prepared_stage_needs_rebuild(
        job: &LibraryEncryptionJob,
        item: &LibraryEncryptionItem,
    ) -> bool {
        if item.kind != "local" || item.state != "prepared" {
            return false;
        }
        let original = PathBuf::from(&item.source);
        let staged = item
            .staged_source
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| Self::local_stage_path(&original, &job.id, &item.id));
        let backup = Self::local_backup_path(&original, &job.id, &item.id);
        original.exists() && !staged.exists() && !backup.exists()
    }

    async fn sync_parent(path: &std::path::Path) -> RsResult<()> {
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            fs::File::open(parent).await?.sync_all().await?;
        }
        Ok(())
    }

    async fn commit_item(
        mc: &ModelController,
        job: &LibraryEncryptionJob,
        item: &LibraryEncryptionItem,
    ) -> RsResult<()> {
        match item.kind.as_str() {
            "local" => Self::commit_local(job, item).await?,
            "remote" => Self::commit_remote(mc, job, item).await?,
            kind => {
                return Err(RsError::Error(format!(
                    "Unknown library encryption item kind {kind}"
                )));
            }
        }
        mc.store
            .mark_library_encryption_item_committed(&item.id)
            .await?;
        Self::cleanup_committed_item(mc, job, item).await?;
        Ok(())
    }

    async fn commit_local(
        job: &LibraryEncryptionJob,
        item: &LibraryEncryptionItem,
    ) -> RsResult<()> {
        let original = PathBuf::from(&item.source);
        let staged = item
            .staged_source
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| Self::local_stage_path(&original, &job.id, &item.id));
        let backup = Self::local_backup_path(&original, &job.id, &item.id);

        if staged.exists() && original.exists() && !backup.exists() {
            fs::rename(&original, &backup).await?;
            Self::sync_parent(&original).await?;
        }
        if staged.exists() && !original.exists() && backup.exists() {
            fs::rename(&staged, &original).await?;
            Self::sync_parent(&original).await?;
        }
        if !staged.exists() && original.exists() && backup.exists() {
            return Ok(());
        }
        if staged.exists() && original.exists() && backup.exists() {
            return Err(RsError::Error(format!(
                "Ambiguous local encryption checkpoint for {}",
                original.display()
            )));
        }
        if !original.exists() {
            return Err(RsError::Error(format!(
                "Unable to recover local encryption checkpoint for {}",
                original.display()
            )));
        }
        if original.exists() && !staged.exists() && !backup.exists() {
            return Err(RsError::Error(format!(
                "Prepared encryption checkpoint is missing for {}",
                original.display()
            )));
        }
        Ok(())
    }

    async fn commit_remote(
        mc: &ModelController,
        job: &LibraryEncryptionJob,
        item: &LibraryEncryptionItem,
    ) -> RsResult<()> {
        let media_id = item
            .media_id
            .as_deref()
            .ok_or_else(|| RsError::Error("Remote encryption item has no media id".into()))?;
        let staged = item
            .staged_source
            .as_deref()
            .ok_or_else(|| RsError::Error("Remote encryption item was not staged".into()))?;
        let store = mc.store.get_library_store(&job.library_id)?;
        let updated = store.update_media_sources(&item.source, staged).await?;
        if updated == 0
            && store
                .get_media_source(media_id)
                .await?
                .is_none_or(|current| current.source != staged)
        {
            return Err(RsError::Error(format!(
                "Media {media_id} source changed during encryption migration"
            )));
        }
        Ok(())
    }

    async fn cleanup_committed_item(
        mc: &ModelController,
        job: &LibraryEncryptionJob,
        item: &LibraryEncryptionItem,
    ) -> RsResult<()> {
        if item.kind == "local" {
            let backup = Self::local_backup_path(&PathBuf::from(&item.source), &job.id, &item.id);
            if backup.exists() {
                fs::remove_file(&backup).await?;
                Self::sync_parent(&backup).await?;
            }
        } else if item.kind == "remote"
            && item.staged_source.as_deref() != Some(item.source.as_str())
        {
            let source = mc.source_for_library_unchecked(&job.library_id).await?;
            if let Err(error) = source.remove(&item.source).await {
                if !matches!(
                    error,
                    RsError::Source(crate::plugins::sources::error::SourcesError::NotFound(_))
                ) {
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn local_stage_path(path: &std::path::Path, job_id: &str, item_id: &str) -> PathBuf {
        Self::local_checkpoint_path(path, job_id, item_id, "stage")
    }

    fn local_backup_path(path: &std::path::Path, job_id: &str, item_id: &str) -> PathBuf {
        Self::local_checkpoint_path(path, job_id, item_id, "backup")
    }

    fn local_checkpoint_path(
        path: &std::path::Path,
        job_id: &str,
        item_id: &str,
        suffix: &str,
    ) -> PathBuf {
        let filename = format!(".redseat-encryption-{job_id}-{item_id}.{suffix}");
        path.parent()
            .map(|parent| parent.join(&filename))
            .unwrap_or_else(|| PathBuf::from(filename))
    }
}

#[cfg(test)]
mod tests {
    use super::EncryptLibraryTask;
    use crate::model::{
        libraries::{LibraryEncryptionItem, LibraryEncryptionJob},
        library_crypt::{FileKeys, tests::first_version},
    };
    use redseat_crypto::v2::Subject;
    use std::path::Path;
    use tokio::fs;
    use tokio::io::{AsyncReadExt, duplex};

    #[test]
    fn encryption_snapshot_includes_movie_artwork() {
        assert!(super::IMAGE_FOLDERS.contains(&".movies"));
    }

    /// Channel logos are encrypted like every library image: left out, they can no longer be
    /// read once the library's encryption changed.
    #[test]
    fn encryption_snapshot_includes_channel_logos() {
        assert!(super::IMAGE_FOLDERS.contains(&".channels"));
    }

    #[test]
    fn local_checkpoints_use_short_names_in_the_original_directory() {
        let original = Path::new("/media").join(format!("{}.mkv", "x".repeat(240)));
        let staged = EncryptLibraryTask::local_stage_path(&original, "job", "item");
        let backup = EncryptLibraryTask::local_backup_path(&original, "job", "item");

        assert_eq!(staged.parent(), original.parent());
        assert_eq!(backup.parent(), original.parent());
        assert_eq!(
            staged.file_name().unwrap(),
            ".redseat-encryption-job-item.stage"
        );
        assert_eq!(
            backup.file_name().unwrap(),
            ".redseat-encryption-job-item.backup"
        );
    }

    #[tokio::test]
    async fn local_commit_resumes_at_each_rename_checkpoint() {
        let job = LibraryEncryptionJob {
            id: "job".into(),
            library_id: "library".into(),
            source_password: None,
            target_password: Some("password".into()),
            phase: "running".into(),
            snapshot_complete: true,
            total_items: 1,
            completed_items: 0,
            last_error: None,
            retry_count: 0,
        };

        for checkpoint in 0..=2 {
            let directory = tempfile::tempdir().unwrap();
            let original = directory.path().join("movie.mkv");
            let staged = EncryptLibraryTask::local_stage_path(&original, &job.id, "item");
            let backup = EncryptLibraryTask::local_backup_path(&original, &job.id, "item");
            fs::write(&original, b"old").await.unwrap();
            fs::write(&staged, b"new").await.unwrap();
            if checkpoint >= 1 {
                fs::rename(&original, &backup).await.unwrap();
            }
            if checkpoint >= 2 {
                fs::rename(&staged, &original).await.unwrap();
            }

            let item = LibraryEncryptionItem {
                id: "item".into(),
                job_id: job.id.clone(),
                kind: "local".into(),
                media_id: None,
                source: original.to_string_lossy().into_owned(),
                staged_source: Some(staged.to_string_lossy().into_owned()),
                state: "prepared".into(),
            };
            EncryptLibraryTask::commit_local(&job, &item).await.unwrap();

            assert_eq!(fs::read(&original).await.unwrap(), b"new");
            assert_eq!(fs::read(&backup).await.unwrap(), b"old");
            assert!(!staged.exists());
        }
    }

    #[tokio::test]
    async fn local_commit_rejects_a_missing_prepared_stage() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("movie.mkv");
        fs::write(&original, b"old").await.unwrap();
        let job = LibraryEncryptionJob {
            id: "job".into(),
            library_id: "library".into(),
            source_password: None,
            target_password: Some("password".into()),
            phase: "running".into(),
            snapshot_complete: true,
            total_items: 1,
            completed_items: 0,
            last_error: None,
            retry_count: 0,
        };
        let item = LibraryEncryptionItem {
            id: "item".into(),
            job_id: job.id.clone(),
            kind: "local".into(),
            media_id: None,
            source: original.to_string_lossy().into_owned(),
            staged_source: Some(
                EncryptLibraryTask::local_stage_path(&original, &job.id, "item")
                    .to_string_lossy()
                    .into_owned(),
            ),
            state: "prepared".into(),
        };

        assert!(EncryptLibraryTask::local_prepared_stage_needs_rebuild(
            &job, &item
        ));
        assert!(EncryptLibraryTask::commit_local(&job, &item).await.is_err());
        assert_eq!(fs::read(original).await.unwrap(), b"old");
    }

    /// A library gets a protection, and loses it: its files of both versions come out plain.
    #[tokio::test]
    async fn files_are_encrypted_and_decrypted_back() {
        let plain = b"redseat durable encryption".repeat(5000);
        let subject = Subject::media("media");
        let job = |source: Option<String>, target: Option<String>| LibraryEncryptionJob {
            id: "job".into(),
            library_id: "library".into(),
            source_password: source,
            target_password: target,
            phase: "running".into(),
            snapshot_complete: true,
            total_items: 1,
            completed_items: 0,
            last_error: None,
            retry_count: 0,
        };
        let run = async |input: Vec<u8>, job: LibraryEncryptionJob| {
            let (writer, mut reader) = duplex(1024);
            let written = async {
                let size = Some(input.len() as u64);
                let expected = [subject.clone()];
                let input = Box::pin(std::io::Cursor::new(input));
                let (input, _) = EncryptLibraryTask::plain_input(input, size, &job, &expected)
                    .await
                    .unwrap();
                EncryptLibraryTask::write_output(input, Box::pin(writer), &job, &subject)
                    .await
                    .unwrap();
            };
            let mut output = Vec::new();
            let (_, read) = tokio::join!(written, reader.read_to_end(&mut output));
            read.unwrap();
            output
        };

        let keys = FileKeys::generate(Some("old password".into())).unwrap();
        let stored = Some(keys.stored().unwrap());
        let encrypted = run(plain.clone(), job(None, stored.clone())).await;
        assert!(redseat_crypto::v2::is_object(&encrypted));
        let former = first_version("old password", &plain).await;
        for encrypted in [encrypted, former] {
            assert!(run(encrypted, job(stored.clone(), None)).await == plain);
        }
    }
}
