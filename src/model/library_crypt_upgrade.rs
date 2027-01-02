//! Converts the files of a library the server protects: those of the first version of the
//! format, and all of them when an admin turns the protection on or off. One at a time, in
//! the background, the library staying usable: both kinds are read. See
//! `docs/MEDIA_FILES.md`, "Conversion of the files".

use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, PoisonError},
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
    library_crypt::{FileKeys, Form, StoredStream, image_file_subject, library_writer},
    plain_infos::{HashingWriter, fill_written_infos},
    users::ConnectedUser,
};
use crate::{
    domain::{
        ElementAction,
        library::{LibraryMessage, LibraryStatusMessage},
    },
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
/// How long a storage has to show an upload while the library is held.
const LONGEST_CHECK: Duration = Duration::from_secs(20);
/// Between two progress lines in the log.
const PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(60);
/// The start of the name of a file being converted, beside the one it replaces.
const CONVERTING_START: &str = ".redseat-converting-";

/// What became of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Upgrade {
    Converted,
    /// As it must be already.
    Current,
    /// Replaced, moved or removed meanwhile: what took its place is as it must be.
    Gone,
    /// The library can't be converted now: its protection was turned on or off, it is being
    /// removed, or the server stops.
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
    pub last_error: Option<String>,
    /// The pass left the library before its end.
    pub stopped: bool,
}

impl UpgradeTotals {
    /// Whether no file is left to convert.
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
                let error = format!("Unable to convert {name}, kept as it is: {error:#}");
                log_error(LogServiceType::Scheduler, error.clone());
                self.last_error = Some(error);
            }
        }
        !self.stopped
    }
}

/// How far a change of protection is.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EncryptionProgress {
    /// The files that are as they must be.
    pub done: u64,
    pub total: u64,
    /// Why some are left, once the pass ended: another one is made later.
    pub last_error: Option<String>,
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
    /// Converts the files of a library: those of the first version, then all of them when its
    /// protection was turned on or off. `None` when there is nothing to convert. In the
    /// `background`, it rests after each file as long as the file took, and stops with the
    /// scheduler.
    ///
    /// It can be stopped at any moment: a file is replaced once its conversion is whole and
    /// was checked, and a pass started again finds those that are left.
    pub async fn upgrade_library_encryption(
        &self,
        library_id: &str,
        background: bool,
    ) -> RsResult<Option<UpgradeTotals>> {
        // Once all its files are back (`convert_restored_library`): those to come are as its
        // backup has them.
        if self.restores.is_waiting(library_id) {
            return Ok(None);
        }
        // Another pass may be under way: both would write the same files beside those they
        // replace.
        let pass = self.encryption_pass(library_id).await;
        let _pass = pass.lock().await;
        let mut last = None;
        while let Some(secret) = self.secret_to_convert(library_id).await {
            let result = self
                .convert_library_files(library_id, &secret, background)
                .await;
            // Done, or turned the other way meanwhile: on with what is to do now.
            let goes_on = self.secret_to_convert(library_id).await.as_ref() != Some(&secret);
            if !goes_on && FileKeys::parse(&secret)?.change().is_some() {
                self.tell_files_left(library_id, &result);
            }
            last = Some(result);
            if !goes_on {
                break;
            }
        }
        last.transpose()
    }

    /// A change of protection left files: another pass is made later.
    fn tell_files_left(&self, library_id: &str, result: &RsResult<UpgradeTotals>) {
        let (error, left) = match result {
            Ok(totals) if totals.failed > 0 => (totals.last_error.clone(), totals.failed),
            // The server stops, or the library is removed.
            Ok(_) => return,
            Err(error) => (Some(format!("{error:#}")), 0),
        };
        self.set_encryption_progress(library_id, |progress| progress.last_error = error);
        // Every reader of the library gets it: never the name of a file.
        let message = match left {
            0 => "encryption-retry: the library can't be read".to_string(),
            left => format!("encryption-retry: {left} files left"),
        };
        self.send_library_status(LibraryStatusMessage {
            library: library_id.to_string(),
            message,
        });
    }

    fn set_encryption_progress(&self, library_id: &str, set: impl FnOnce(&mut EncryptionProgress)) {
        let mut all = (self.encryption_progress.lock()).unwrap_or_else(PoisonError::into_inner);
        set(all.entry(library_id.to_string()).or_default());
    }

    pub(super) async fn encryption_pass(&self, library_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut passes = self.encryption_passes.write().await;
        Arc::clone(passes.entry(library_id.to_string()).or_default())
    }

    /// What a library with files to convert has in `password`.
    async fn secret_to_convert(&self, library_id: &str) -> Option<String> {
        (self.cache_get_library(library_id).await)
            .and_then(|library| library.password)
            .filter(|secret| FileKeys::parse(secret).is_ok_and(|keys| keys.unfinished()))
    }

    /// One pass on the files of a library that has `secret` in `password`.
    async fn convert_library_files(
        &self,
        library_id: &str,
        secret: &str,
        background: bool,
    ) -> RsResult<UpgradeTotals> {
        let pass = Pass {
            mc: self,
            library_id,
            keys: FileKeys::parse(secret)?,
            secret: secret.to_string(),
            background,
        };
        let changing = pass.keys.change().is_some();
        let mut totals = UpgradeTotals::default();
        // Who was writing when the protection was turned on or off did it as before: once
        // the library was held, all their files are there to be listed.
        if pass.stopped().await || (changing && pass.hold().await.is_none()) {
            totals.stopped = true;
            return Ok(totals);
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
            format!(
                "{} of library {library_id}: checking its {count} files",
                pass.name()
            ),
        );
        if changing {
            self.set_encryption_progress(library_id, |progress| {
                *progress = EncryptionProgress {
                    total: count as u64,
                    ..Default::default()
                }
            });
            self.send_library_status(LibraryStatusMessage {
                library: library_id.to_string(),
                message: "encryption-running".to_string(),
            });
        }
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
            if changing {
                self.set_encryption_progress(library_id, |progress| {
                    *progress = EncryptionProgress {
                        done: totals.converted + totals.current + totals.gone,
                        total: count as u64,
                        last_error: None,
                    }
                });
            }
            if last_log.elapsed() >= PROGRESS_LOG_INTERVAL {
                last_log = Instant::now();
                log_info(
                    LogServiceType::Scheduler,
                    format!(
                        "{} of library {library_id}: {totals:?} of {count} files",
                        pass.name()
                    ),
                );
            }
            if rest {
                tokio::time::sleep(started.elapsed().min(LONGEST_REST)).await;
            }
        }
        if totals.complete() {
            totals.stopped = !pass.end().await?;
        }
        log_info(
            LogServiceType::Scheduler,
            format!(
                "{} of library {library_id} {}: {totals:?}",
                pass.name(),
                if totals.complete() {
                    "done"
                } else {
                    "to be continued"
                },
            ),
        );
        Ok(totals)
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
    /// For the log.
    fn name(&self) -> &'static str {
        match self.keys.encrypts() {
            true => "Encryption",
            false => "Decryption",
        }
    }

    /// Whether the protection was turned on or off since, the library is being removed or
    /// restored, or the server stops.
    async fn stopped(&self) -> bool {
        let (mc, id) = (self.mc, self.library_id);
        let library = mc.cache_get_library(id).await;
        library.and_then(|library| library.password).as_ref() != Some(&self.secret)
            || mc.deleting_libraries.read().await.contains(id)
            || mc.restores.is_waiting(id)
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
        match self.convert_media(media_id, source).await {
            // A file that is missing keeps the library from being done, as its disk may only
            // be away: not the one of a media removed or replaced meanwhile.
            Err(_) if !self.has_file(media_id, source).await? => Ok(Upgrade::Gone),
            outcome => outcome,
        }
    }

    /// Whether a media still has this file.
    async fn has_file(&self, media_id: &str, source: &str) -> RsResult<bool> {
        let store = self.mc.store.get_library_store(self.library_id)?;
        let media = store.get_media_source(media_id).await?;
        Ok(media.is_some_and(|media| media.source == source))
    }

    async fn convert_media(&self, media_id: &str, source: &str) -> RsResult<Upgrade> {
        if self.stopped().await {
            return Ok(Upgrade::Stopped);
        }
        let (mc, library_id, user) = (self.mc, self.library_id, &ConnectedUser::ServerAdmin);
        let store = mc.store.get_library_store(library_id)?;
        let storage = mc.source_for_library_unchecked(library_id).await?;
        let original = storage.local_path(source);
        let state = match &original {
            Some(path) => file_state(path).await?,
            None => None,
        };
        let read = (storage.get_file(source, None).await?)
            .into_reader(Some(library_id), None, None, Some((mc.clone(), user)), None)
            .await?;
        let (mime, stored_size) = (read.mime.clone(), read.size);
        let encrypts = self.keys.encrypts();
        let stored = StoredStream::open(read.stream, &self.keys).await?;
        if stored.form().is_final(encrypts) {
            return Ok(Upgrade::Current);
        }
        let subject = Subject::media(media_id);
        let (mut plain, size) =
            stored.decrypt(&self.keys, std::slice::from_ref(&subject), stored_size)?;
        let new_size = match size {
            Some(size) if encrypts => Some(self.keys.stored_size(&subject, size)?),
            size => size,
        };
        // Beside the file on this machine, which keeps its name; a new one on a plugin's
        // storage.
        let staged_name = format!("{CONVERTING_START}{media_id}");
        let (mut staged, mut uploaded, file) = match &original {
            Some(path) => {
                let staged = path.with_file_name(&staged_name);
                let file = fs::File::create(&staged).await?;
                let file: Pin<Box<dyn AsyncWrite + Send>> = Box::pin(BufWriter::new(file));
                (StagedFile(Some(staged)), None, file)
            }
            None => {
                // In clear, named as an upload to the library: the storage gives it another
                // name when it has that one already.
                let name = match store.get_media(media_id, None).await? {
                    Some(media) if !encrypts => media.item.name,
                    _ => nanoid!(),
                };
                let (written, file) = storage.writer(&name, new_size, mime).await?;
                let storage = mc.source_for_library_unchecked(library_id).await?;
                let uploaded = UnsavedFile::pending(storage, written);
                (StagedFile(None), Some(uploaded), file)
            }
        };
        let keys = encrypts.then_some(&self.keys);
        let mut file = HashingWriter::new(library_writer(keys, &subject, file)?);
        copy(&mut plain, &mut file).await?;
        if size.is_some_and(|size| size != file.size()) {
            return Err(RsError::Error("The file was cut while read".to_string()));
        }
        file.flush().await?;
        file.shutdown().await?;
        drop(plain);
        let written = file.written();
        let size = written.size();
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

        let mut infos = MediaForUpdate::default();
        match encrypts {
            true => written.fill(true, &mut infos),
            // A plugin's storage has its own hash of a file in clear, kept as for an upload.
            false => fill_written_infos(&*storage, &new_source, false, written, &mut infos).await?,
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
        if !self.has_file(media_id, source).await? {
            return Ok(Upgrade::Gone);
        }
        if uploaded.is_some() {
            // Cleaning the library removes the files that are of no media, as this one was
            // until now: it holds the library too, so what is there now stays.
            let check = self.check(&*storage, &written, &subject, size);
            (tokio::time::timeout(LONGEST_CHECK, check).await)
                .map_err(|_| RsError::Error("The storage doesn't answer".to_string()))??;
        }
        if let (Some(original), Some(path)) = (&original, staged.0.clone()) {
            if file_state(original).await? != state {
                return Ok(Upgrade::Gone);
            }
        }
        // Before the file is replaced: they are those of the plain file, right however it is
        // stored, and nothing would correct them once it is converted.
        self.correct_infos(media_id, infos).await?;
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
            if let Err(error) = storage.remove(source).await {
                if !is_missing_file_error(&error) {
                    log_error(
                        LogServiceType::Source,
                        format!(
                            "Unable to remove {source}, the former file of media {media_id}: {error:#}"
                        ),
                    );
                }
            }
        }
        Ok(Upgrade::Converted)
    }

    /// Checks that a converted file is there, whole.
    async fn check(
        &self,
        storage: &dyn Source,
        source: &str,
        subject: &Subject,
        size: u64,
    ) -> RsResult<()> {
        let encrypted = self.keys.encrypts();
        // An empty file in clear has no range to read.
        if size == 0 && !encrypted {
            let user = Some((self.mc.clone(), &ConnectedUser::ServerAdmin));
            (storage.get_file(source, None).await?)
                .into_reader(Some(self.library_id), None, None, user, None)
                .await?;
            return Ok(());
        }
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
        if file.is_some_and(|file| file.size() != size || !file.is_final(encrypted)) {
            return Err(RsError::Error(
                "The converted file isn't the former one".to_string(),
            ));
        }
        Ok(())
    }

    /// Medias stored long ago have the size and the hash of their encrypted file, and a
    /// plugin's storage hashes those in clear its own way.
    async fn correct_infos(&self, media_id: &str, infos: MediaForUpdate) -> RsResult<()> {
        let (mc, library_id) = (self.mc, self.library_id);
        if mc.cache_get_library_crypt(library_id).await {
            // Those its clients gave.
            return Ok(());
        }
        let store = mc.store.get_library_store(library_id)?;
        let Some(media) = store.get_media(media_id, None).await? else {
            return Ok(());
        };
        if media.item.size == infos.size && media.item.md5 == infos.md5 {
            return Ok(());
        }
        let infos = MediaForUpdate {
            size: infos.size,
            md5: infos.md5,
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
        let encrypts = self.keys.encrypts();
        let form = self.keys.form(&stored)?;
        // Empty: read as no image, and replaced when it is next asked for.
        if stored.is_empty() || form.is_final(encrypts) {
            return Ok(Upgrade::Current);
        }
        let subject = image_file_subject(&self.images_root().await?, path);
        let mut plain = (self.keys)
            .decrypt(stored.clone(), std::slice::from_ref(&subject))
            .await?;
        // One stored as it came, which the protection made unreadable.
        let first = matches!(form, Form::First);
        if first && image_mime(&plain).is_none() && image_mime(&stored).is_some() {
            plain = stored;
        }
        let converted = match encrypts {
            true => self.keys.encrypt(&subject, &plain)?,
            false => plain,
        };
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

    /// Nothing is left to convert: the library says so, or isn't protected anymore. Whether
    /// that was written.
    async fn end(&self) -> RsResult<bool> {
        let Some(_held) = self.hold().await else {
            return Ok(false);
        };
        let _update_guard = self.mc.library_update_lock.lock().await;
        if self.stopped().await {
            return Ok(false);
        }
        let keys = self.keys.clone().done();
        // The files of the first version were converted first: the change starts now.
        let goes_on = keys.as_ref().is_some_and(|keys| keys.unfinished());
        let changed = self.keys.change().is_some() && !goes_on;
        if changed {
            // What the backups have of its files isn't read with what the library has now.
            // Before the library says it is done: a server stopped in between does it again.
            (self.mc.store.forget_backup_versions(self.library_id)).await?;
        }
        let library = (self.mc.set_library_keys(self.library_id, keys.as_ref())).await?;
        if changed {
            self.mc.send_library(LibraryMessage {
                action: ElementAction::Updated,
                library,
            });
            self.mc.send_library_status(LibraryStatusMessage {
                library: self.library_id.to_string(),
                message: "encryption-completed".to_string(),
            });
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
