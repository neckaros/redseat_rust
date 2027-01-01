//! Converts the files a library was protected with in the first version of the format. One
//! at a time, in the background, the library staying usable: both versions are read. See
//! `docs/MEDIA_FILES.md`, "Conversion of the files of the first version".

use std::{
    path::{Path, PathBuf},
    pin::Pin,
    time::{Duration, Instant},
};

use nanoid::nanoid;
use redseat_crypto::v2::Subject;
use rs_plugin_common_interfaces::domain::media::MediaForUpdate;
use tokio::{
    fs,
    io::{AsyncWrite, AsyncWriteExt, BufWriter, copy},
    sync::OwnedRwLockWriteGuard,
};

use super::{
    ModelController,
    gps_repair::library_root_reachable,
    image_files::{
        CONVERTING_SUFFIX, ENCRYPTING_SUFFIX, IMAGE_FILES_LOCK, IMAGE_FOLDERS, file_state,
        files_below,
    },
    library_crypt::{FileKeys, StoredStream, image_file_subject},
    plain_infos::HashingWriter,
    users::ConnectedUser,
};
use crate::{
    error::{RsError, RsResult},
    plugins::sources::{Source, UnsavedFile, is_missing_file_error},
    tools::{
        image_tools::image_mime,
        log::{LogServiceType, log_error, log_info},
    },
};

/// Between two tries to put a converted file in place while the library is read.
const SWAP_RETRY: Duration = Duration::from_secs(2);
/// The longest rest after a file.
const LONGEST_REST: Duration = Duration::from_secs(60);
/// Between two progress lines in the log.
const PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(60);
/// The start of the name of a file being converted, beside the one it replaces.
const CONVERTING_START: &str = ".redseat-converting-";

/// What became of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Upgrade {
    Converted,
    /// In the second version already.
    Current,
    /// Replaced, moved or removed meanwhile: what took its place is in the second version.
    Gone,
    /// The library can't be converted now: it is being changed or removed, or the server
    /// stops.
    Stopped,
}

/// Counts of a pass on a library.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UpgradeTotals {
    pub converted: u64,
    pub current: u64,
    pub gone: u64,
    /// Kept as they are, still read as they were.
    pub failed: u64,
    /// The pass left the library before its end.
    pub stopped: bool,
}

impl UpgradeTotals {
    /// Whether no file is left in the first version.
    pub fn complete(&self) -> bool {
        self.failed == 0 && !self.stopped
    }

    /// Whether to go on.
    fn count(&mut self, name: &str, outcome: RsResult<Upgrade>) -> bool {
        match outcome {
            Ok(Upgrade::Converted) => self.converted += 1,
            Ok(Upgrade::Current) => self.current += 1,
            Ok(Upgrade::Gone) => self.gone += 1,
            Ok(Upgrade::Stopped) => self.stopped = true,
            Err(error) => {
                self.failed += 1;
                log_error(
                    LogServiceType::Scheduler,
                    format!("Unable to encrypt {name} again, kept as it is: {error:#}"),
                );
            }
        }
        !self.stopped
    }
}

/// A file converted beside the one it replaces, removed unless it takes its place.
struct StagedFile(Option<PathBuf>);

impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl ModelController {
    /// Converts the files of a library that are in the first version. `None` when it has
    /// none. In the `background`, it rests after each file as long as the file took, and
    /// stops with the scheduler.
    ///
    /// It can be stopped at any moment: a file is replaced once its conversion is whole and
    /// was checked, and a pass started again finds those that are left.
    pub async fn upgrade_library_encryption(
        &self,
        library_id: &str,
        background: bool,
    ) -> RsResult<Option<UpgradeTotals>> {
        // Another pass may be under way (a library restored meanwhile asks for one): both
        // would write the same files beside those they replace.
        let _pass = self.encryption_upgrade_lock.lock().await;
        let Some(secret) = (self.cache_get_library(library_id).await)
            .and_then(|library| library.password)
            .filter(|secret| FileKeys::parse(secret).is_ok_and(|keys| keys.to_convert()))
        else {
            return Ok(None);
        };
        let pass = Pass {
            mc: self,
            library_id,
            keys: FileKeys::parse(&secret)?,
            secret,
            background,
        };
        let mut totals = UpgradeTotals::default();
        if pass.stopped().await {
            totals.stopped = true;
            return Ok(Some(totals));
        }
        // A library without images has no folder for them yet. When what it goes in isn't
        // there either, nothing says that the library has no image left.
        let images = pass.images_root().await?;
        let there = match images.parent() {
            Some(parent) => fs::try_exists(&images).await? || fs::try_exists(parent).await?,
            None => true,
        };
        // An empty folder, or none, where thumbnails were written: its disk is away.
        let store = self.store.get_library_store(library_id)?;
        if !there || (!library_root_reachable(&images).await && store.has_thumbnails().await?) {
            return Err(RsError::Error(
                "The folder of the library can't be read".to_string(),
            ));
        }

        let mut last_log = Instant::now();
        let mut medias = self.get_all_media_id_sources(library_id).await?.into_iter();
        let mut images = pass.images(&images).await?.into_iter();
        let count = medias.len() + images.len();
        log_info(
            LogServiceType::Scheduler,
            format!("Encryption of library {library_id}: checking its {count} files"),
        );
        loop {
            let started = Instant::now();
            let (name, outcome) = if let Some((id, source)) = medias.next() {
                let outcome = pass.media(&id, &source).await;
                (format!("the file of media {id}"), outcome)
            } else if let Some(path) = images.next() {
                let outcome = pass.image(&path).await;
                (format!("image {}", path.display()), outcome)
            } else {
                break;
            };
            let rest = background && matches!(outcome, Ok(Upgrade::Converted) | Err(_));
            if !totals.count(&name, outcome) {
                break;
            }
            if last_log.elapsed() >= PROGRESS_LOG_INTERVAL {
                last_log = Instant::now();
                log_info(
                    LogServiceType::Scheduler,
                    format!("Encryption of library {library_id}: {totals:?} of {count} files"),
                );
            }
            if rest {
                tokio::time::sleep(started.elapsed().min(LONGEST_REST)).await;
            }
        }
        if totals.complete() {
            pass.end().await?;
        }
        log_info(
            LogServiceType::Scheduler,
            format!(
                "Encryption of library {library_id} {}: {totals:?}",
                if totals.complete() {
                    "done"
                } else {
                    "to be continued"
                },
            ),
        );
        Ok(Some(totals))
    }
}

/// A pass on a library.
struct Pass<'a> {
    mc: &'a ModelController,
    library_id: &'a str,
    /// What the library has in `password`: another one stops the pass.
    secret: String,
    keys: FileKeys,
    background: bool,
}

impl Pass<'_> {
    /// Whether the library is being changed or removed, or the server stops.
    async fn stopped(&self) -> bool {
        let (mc, id) = (self.mc, self.library_id);
        let library = mc.cache_get_library(id).await;
        library.and_then(|library| library.password).as_ref() != Some(&self.secret)
            || mc.deleting_libraries.read().await.contains(id)
            || mc.ensure_library_encryption_writable(id).await.is_err()
            || (self.background && mc.scheduler.is_cancelled().await)
    }

    async fn images_root(&self) -> RsResult<PathBuf> {
        let images = self
            .mc
            .library_source_for_library_unchecked(self.library_id)
            .await?;
        Ok(images.root().to_path_buf())
    }

    async fn images(&self, root: &Path) -> RsResult<Vec<PathBuf>> {
        let mut images = Vec::new();
        for folder in IMAGE_FOLDERS {
            images.extend(files_below(root.join(folder)).await?);
        }
        // What a pass stopped in the middle of an image left: nothing else writes them.
        for path in &images {
            if path.to_string_lossy().ends_with(ENCRYPTING_SUFFIX) {
                fs::remove_file(path).await?;
            }
        }
        images.retain(|path| {
            let path = path.to_string_lossy();
            !path.ends_with(CONVERTING_SUFFIX) && !path.ends_with(ENCRYPTING_SUFFIX)
        });
        images.sort();
        Ok(images)
    }

    /// The library, held alone once nothing reads or writes it: its files are read in
    /// several steps. Never waited for in line: new readers would wait behind it, and a
    /// video may be read for hours. `None` when the pass must stop.
    async fn hold(&self) -> Option<OwnedRwLockWriteGuard<()>> {
        let gate = self.mc.library_encryption_gate(self.library_id).await;
        loop {
            if self.stopped().await {
                return None;
            }
            if let Ok(held) = gate.clone().try_write_owned() {
                // Nothing changes the library once it is held, but before it was.
                return (!self.stopped().await).then_some(held);
            }
            tokio::time::sleep(SWAP_RETRY).await;
        }
    }

    async fn media(&self, media_id: &str, source: &str) -> RsResult<Upgrade> {
        if self.stopped().await {
            return Ok(Upgrade::Stopped);
        }
        let (mc, library_id, user) = (self.mc, self.library_id, &ConnectedUser::ServerAdmin);
        let store = mc.store.get_library_store(library_id)?;
        let is_same = async || -> RsResult<bool> {
            let media = store.get_media_source(media_id).await?;
            Ok(media.is_some_and(|media| media.source == source))
        };
        let storage = mc.source_for_library_unchecked(library_id).await?;
        let original = storage.local_path(source);
        let state = match &original {
            Some(path) => file_state(path).await?,
            None => None,
        };
        let read = match storage.get_file(source, None).await {
            Ok(read) => read,
            // A file that is missing keeps the library from being done: its disk may only
            // be away.
            Err(error) if is_missing_file_error(&error) && !is_same().await? => {
                return Ok(Upgrade::Gone);
            }
            Err(error) => return Err(error),
        };
        let read = read
            .into_reader(Some(library_id), None, None, Some((mc.clone(), user)), None)
            .await?;
        let (mime, stored_size) = (read.mime.clone(), read.size);
        let stored = StoredStream::open(read.stream).await?;
        if stored.is_current() {
            return Ok(Upgrade::Current);
        }
        let (mut plain, size) = stored.decrypt(&self.keys, &[], stored_size)?;

        let subject = Subject::media(media_id);
        let new_size = match size {
            Some(size) => Some(self.keys.stored_size(&subject, size)?),
            None => None,
        };
        // Beside the file on this machine, which keeps its name; a new one on a plugin's
        // storage, never under a name that may be taken.
        let staged_name = format!("{CONVERTING_START}{media_id}");
        let (mut staged, mut uploaded, file) = match &original {
            Some(path) => {
                let staged = path.with_file_name(&staged_name);
                let file = fs::File::create(&staged).await?;
                let file: Pin<Box<dyn AsyncWrite + Send>> = Box::pin(BufWriter::new(file));
                (StagedFile(Some(staged)), None, file)
            }
            None => {
                let (written, file) = storage.writer(&nanoid!(), new_size, mime).await?;
                let storage = mc.source_for_library_unchecked(library_id).await?;
                let uploaded = UnsavedFile::pending(storage, written);
                (StagedFile(None), Some(uploaded), file)
            }
        };
        let mut file = HashingWriter::new(self.keys.writer(&subject, file)?);
        copy(&mut plain, &mut file).await?;
        if size.is_some_and(|size| size != file.size()) {
            return Err(RsError::Error("The file was cut while read".to_string()));
        }
        file.flush().await?;
        file.shutdown().await?;
        drop(plain);
        let (size, hash) = file.written().into_parts();
        let new_source = match &mut uploaded {
            Some(uploaded) => uploaded.source().await?,
            None => source.to_string(),
        };
        if uploaded.is_some() && new_source == source {
            // Written over: nothing to remove, and nothing to say it can be read.
            if let Some(uploaded) = uploaded {
                drop(uploaded.saved());
            }
            return Err(RsError::Error(
                "The storage gave the file the name of the former one".to_string(),
            ));
        }

        // Checked before the library is held: nothing waits for a disk or a storage.
        let written = match &staged.0 {
            Some(path) => {
                fs::File::options()
                    .write(true)
                    .open(path)
                    .await?
                    .sync_all()
                    .await?;
                let beside = Path::new(source).with_file_name(&staged_name);
                beside.to_string_lossy().to_string()
            }
            None => new_source.clone(),
        };
        self.check(&*storage, &written, &subject, size).await?;

        let Some(held) = self.hold().await else {
            return Ok(Upgrade::Stopped);
        };
        if !is_same().await? {
            return Ok(Upgrade::Gone);
        }
        if let (Some(original), Some(path)) = (&original, staged.0.clone()) {
            if file_state(original).await? != state {
                return Ok(Upgrade::Gone);
            }
        }
        // Before the file is replaced: they are those of the plain file, right for both
        // versions, and nothing would correct them once the file is in the second one.
        self.correct_infos(media_id, size, hash).await?;
        if let (Some(original), Some(path)) = (&original, staged.0.clone()) {
            fs::rename(&path, original).await?;
            staged.0 = None;
        }
        if let Some(uploaded) = uploaded {
            let (library, former, new) = (store.clone(), source.to_string(), new_source.clone());
            uploaded
                .save(async move {
                    library.replace_source(&former, &new).await?;
                    Ok(())
                })
                .await?;
            drop(held);
            self.replaced(&*storage, media_id, source, &new_source, size)
                .await?;
        }
        Ok(Upgrade::Converted)
    }

    /// Removes the `former` file of a media that has its `new` one. Cleaning the library
    /// removes the files that are of no media, which the new one was until now: if it is
    /// gone, the media gets the former one back.
    async fn replaced(
        &self,
        storage: &dyn Source,
        media_id: &str,
        former: &str,
        new: &str,
        size: u64,
    ) -> RsResult<()> {
        let checked = self
            .check(storage, new, &Subject::media(media_id), size)
            .await;
        let store = self.mc.store.get_library_store(self.library_id)?;
        let (unused, result) = match checked {
            Err(error) if store.replace_source(new, former).await? > 0 => (new, Err(error)),
            // The media was removed or got another file meanwhile.
            _ => (former, Ok(())),
        };
        if let Err(error) = storage.remove(unused).await {
            if !is_missing_file_error(&error) {
                log_error(
                    LogServiceType::Source,
                    format!("Unable to remove {unused}, a file of media {media_id}: {error:#}"),
                );
            }
        }
        result
    }

    /// Checks that a converted file is there, whole.
    async fn check(
        &self,
        storage: &dyn Source,
        source: &str,
        subject: &Subject,
        size: u64,
    ) -> RsResult<()> {
        let file = self
            .mc
            .read_stored_file(
                storage,
                self.library_id,
                source,
                &self.keys,
                std::slice::from_ref(subject),
                &ConnectedUser::ServerAdmin,
            )
            .await?;
        // A storage without ranges: its answer to the upload is all there is.
        if file.is_some_and(|file| file.size() != size) {
            return Err(RsError::Error(
                "The converted file doesn't have the size of the former one".to_string(),
            ));
        }
        Ok(())
    }

    /// Medias stored long ago have the size and the hash of their encrypted file.
    async fn correct_infos(&self, media_id: &str, size: u64, hash: String) -> RsResult<()> {
        let (mc, library_id) = (self.mc, self.library_id);
        if mc.cache_get_library_crypt(library_id).await {
            // Those its clients gave.
            return Ok(());
        }
        let store = mc.store.get_library_store(library_id)?;
        let Some(media) = store.get_media(media_id, None).await? else {
            return Ok(());
        };
        if media.item.size == Some(size) && media.item.md5.as_ref() == Some(&hash) {
            return Ok(());
        }
        let infos = MediaForUpdate {
            size: Some(size),
            md5: Some(hash),
            ..Default::default()
        };
        mc.write_media_update(
            library_id,
            media_id.to_string(),
            infos,
            true,
            &ConnectedUser::ServerAdmin,
        )
        .await?;
        Ok(())
    }

    async fn image(&self, path: &Path) -> RsResult<Upgrade> {
        // What an image write holds: the protection doesn't change meanwhile.
        let gate = self.mc.library_encryption_gate(self.library_id).await;
        let _guard = gate.read().await;
        if self.stopped().await {
            return Ok(Upgrade::Stopped);
        }
        let Some(state) = file_state(path).await? else {
            return Ok(Upgrade::Gone);
        };
        let stored = match fs::read(path).await {
            Ok(stored) => stored,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Upgrade::Gone);
            }
            Err(error) => return Err(error.into()),
        };
        // Empty: read as no image, and replaced when it is next asked for.
        if stored.is_empty() || redseat_crypto::v2::is_object(&stored) {
            return Ok(Upgrade::Current);
        }
        let subject = image_file_subject(&self.images_root().await?, path);
        let mut plain = (self.keys)
            .decrypt(stored.clone(), std::slice::from_ref(&subject))
            .await?;
        // One stored as it came, which the protection made unreadable.
        if image_mime(&plain).is_none() && image_mime(&stored).is_some() {
            plain = stored;
        }
        let converted = self.keys.encrypt(&subject, &plain)?;
        let staged = PathBuf::from(format!("{}{ENCRYPTING_SUFFIX}", path.display()));
        let mut file = fs::File::create(&staged).await?;
        let mut staged = StagedFile(Some(staged));
        file.write_all(&converted).await?;
        file.sync_all().await?;
        drop(file);

        let _lock = IMAGE_FILES_LOCK.lock().await;
        if file_state(path).await? != Some(state) {
            return Ok(Upgrade::Gone);
        }
        if let Some(written) = &staged.0 {
            fs::rename(written, path).await?;
        }
        staged.0 = None;
        Ok(Upgrade::Converted)
    }

    /// Nothing is left in the first version: the library says so.
    async fn end(&self) -> RsResult<()> {
        let Some(_held) = self.hold().await else {
            return Ok(());
        };
        let secret = self.keys.clone().converted().stored()?;
        (self.mc.store)
            .set_library_password(self.library_id, Some(secret))
            .await?;
        if let Some(library) = self.mc.store.get_library(self.library_id).await? {
            self.mc.cache_update_library(library).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
