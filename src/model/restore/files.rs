//! The files of a library that aren't there, from its backups. They are written as the backup
//! has them: as the library stored them, with its key. Those the library couldn't read, as its
//! protection changed since, are written as it stores its files now.

use std::{
    collections::HashMap,
    path::{Component, Path},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use futures::StreamExt;
use nanoid::nanoid;
use redseat_crypto::v2::Subject;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio_util::io::InspectReader;

use super::{RestoreFailure, RestorePhase, failed, library::is_one_name, reason};
use crate::{
    domain::backup::BackupFile,
    error::{RsError, RsResult},
    model::{
        ModelController,
        backups::{backup_content_hash, backup_source_matches},
        error::Error,
        library_crypt::{FileKeys, RestoredKeys, RestoredStream, library_writer},
        store::sql::library::medias::MediaFile,
        users::ConnectedUser,
    },
    plugins::sources::{AsyncReadPinBox, Source, UnsavedFile},
    tools::log::{LogServiceType, log_error},
};

/// Medias looked at, or written, at once.
const MEDIAS_AT_ONCE: usize = 4;

enum Restored {
    /// Its file was there.
    There,
    Written,
    /// Its file is nowhere.
    Missing,
}

/// The versions of a media's file to bring back, the best first: those the database knows, the
/// newest before the others. Another one is better than none, unless only the key kept with the
/// media opens its file.
fn versions_of<'a>(media: &MediaFile, versions: &'a [BackupFile]) -> Vec<&'a BackupFile> {
    let hash = media.md5.as_deref().filter(|hash| !hash.is_empty());
    let (mut known, others): (Vec<_>, Vec<_>) = (versions.iter()).partition(|version| {
        hash.is_some_and(|hash| backup_source_matches(&version.sourcehash, hash))
    });
    if !media.has_record {
        known.extend(others);
    }
    known
}

impl ModelController {
    /// `backups` has the keys of the library at the last run of each of its backups.
    pub(super) async fn restore_media_files(
        &self,
        library_id: &str,
        backups: HashMap<String, Option<FileKeys>>,
    ) -> RsResult<RestorePhase> {
        let status = Some(library_id.to_string());
        let library = (self.store.get_library(library_id).await?)
            .ok_or_else(|| Error::LibraryNotFound(library_id.to_string()))?;
        let storage = self.source_for_library(library_id).await?;
        storage.init().await?;
        drop(storage);
        if library.source == "virtual" {
            return Ok(RestorePhase::Done);
        }
        let store = self.store.get_library_store(library_id)?;
        let medias = store.get_media_files().await?;
        // The newest first, whatever the backup.
        let mut versions: HashMap<String, Vec<BackupFile>> = HashMap::new();
        for file in self.store.get_library_backup_files(library_id).await? {
            versions.entry(file.file.clone()).or_default().push(file);
        }
        self.restore_phase(&status, RestorePhase::Files, medias.len());
        let former = self.store.library_restore_former(library_id).await?;
        let keys = LibraryKeys {
            library: self.library_file_keys(library_id).await?,
            former: former.as_deref().map(FileKeys::parse).transpose()?,
            backups,
        };
        let failures = futures::stream::iter(medias)
            .take_while(|_| std::future::ready(!self.restores.is_stopping(&status)))
            .map(|media| {
                let versions = versions.remove(&media.id).unwrap_or_default();
                let (status, keys) = (&status, &keys);
                async move {
                    let restored = (self)
                        .restore_media_file(library_id, &media, &versions, keys)
                        .await;
                    if let Err(error) = &restored {
                        log_error(
                            LogServiceType::Scheduler,
                            format!(
                                "Unable to restore the file of media {}: {}",
                                media.id,
                                reason(error)
                            ),
                        );
                    }
                    self.change_restore(status, |status| {
                        status.current += 1;
                        match &restored {
                            Ok(Restored::There) => {}
                            Ok(Restored::Written) => status.restored += 1,
                            Ok(Restored::Missing) => status.missing += 1,
                            Err(_) => status.failed += 1,
                        }
                    });
                    usize::from(restored.is_err())
                }
            })
            .buffer_unordered(MEDIAS_AT_ONCE)
            .fold(0, |failures, failed| std::future::ready(failures + failed))
            .await;
        if self.restores.is_stopping(&status) {
            return Ok(RestorePhase::Stopped);
        }
        if failures > 0 {
            return Err(failed(
                RestoreFailure::Files,
                format!("{failures} files couldn't be brought back"),
            ));
        }
        Ok(RestorePhase::Done)
    }

    async fn restore_media_file(
        &self,
        library_id: &str,
        media: &MediaFile,
        versions: &[BackupFile],
        keys: &LibraryKeys,
    ) -> RsResult<Restored> {
        let storage = self.source_for_library(library_id).await?;
        if storage.has(&media.source).await? {
            return Ok(Restored::There);
        }
        let Some(mut file) = self.open_version(media, versions, keys).await? else {
            return Ok(Restored::Missing);
        };
        let content = file.content.take();
        self.write_media_file(library_id, media, storage, file, keys)
            .await?;
        if let Some(hash) = content {
            // The newest content may be sent again: it isn't the one of this media any more.
            let user = &ConnectedUser::ServerAdmin;
            let size = (self.library_file(library_id, &media.id, None, Default::default(), user))
                .await?
                .size();
            let store = self.store.get_library_store(library_id)?;
            store.set_media_content(&media.id, &hash, size).await?;
        }
        Ok(Restored::Written)
    }

    async fn write_media_file(
        &self,
        library_id: &str,
        media: &MediaFile,
        storage: Box<dyn Source>,
        file: RestoredFile,
        keys: &LibraryKeys,
    ) -> RsResult<()> {
        let writing = (keys.library.as_ref()).filter(|keys| file.plain && keys.encrypts());
        let subject = Subject::media(&media.id);
        if let Some(path) = storage.local_path(&media.source) {
            // Never out of the folder of the library, whatever its database says.
            if !is_below(&media.source) || !is_one_name(&media.id) {
                return Err(RsError::Error("It has no name of a file".to_string()));
            }
            return write_local(file, writing, &subject, &path, &media.id).await;
        }
        // Another storage names its files itself: the media then has another one.
        let name = match keys.library.as_ref().is_some_and(FileKeys::encrypts) {
            true => nanoid!(),
            false => media.name.clone(),
        };
        let stored_size = file.stored_size;
        let (source, writer) = storage
            .writer(&name, stored_size, media.mimetype.clone())
            .await?;
        let mut unsaved = UnsavedFile::pending(storage, source);
        let mut writer = library_writer(writing, &subject, writer)?;
        file.copy(&mut writer).await?;
        writer.shutdown().await?;
        drop(writer);
        let source = unsaved.source().await?;
        if source == media.source {
            drop(unsaved.saved());
            return Ok(());
        }
        let store = self.store.get_library_store(library_id)?;
        let former = media.source.clone();
        unsaved
            .save(async move {
                match store.replace_source(&former, &source).await? {
                    0 => Err(RsError::Error("The media has another file".to_string())),
                    _ => Ok(()),
                }
            })
            .await?;
        Ok(())
    }

    /// The best version of a media's file that is still there and can be read.
    async fn open_version(
        &self,
        media: &MediaFile,
        versions: &[BackupFile],
        keys: &LibraryKeys,
    ) -> RsResult<Option<RestoredFile>> {
        for version in versions_of(media, versions) {
            let Some((_, stream)) = self.open_newest([version]).await? else {
                continue;
            };
            let read = Arc::new(AtomicU64::new(0));
            let count = read.clone();
            let stream = InspectReader::new(stream, move |bytes: &[u8]| {
                count.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            });
            let keys = RestoredKeys {
                library: keys.library.as_ref(),
                package: match keys.backups.get(&version.backup) {
                    Some(package) => package.as_ref(),
                    None => keys.library.as_ref(),
                },
                former: keys.former.as_ref(),
            };
            let (stream, plain) = match keys.open(Box::pin(stream), &media.id).await? {
                Some(RestoredStream::Stored(stream)) => (stream, false),
                Some(RestoredStream::Plain(stream)) => (stream, true),
                None => {
                    log_error(
                        LogServiceType::Scheduler,
                        format!(
                            "A file of media {} in backup {} has a key nothing knows",
                            media.id, version.backup
                        ),
                    );
                    continue;
                }
            };
            // Whole for sure when encrypted: a part of it ends with an error.
            let clear = version.key.is_none() && version.iv.is_none();
            let content = backup_content_hash(version)
                .filter(|hash| media.md5.as_deref().is_some_and(|md5| md5 != *hash));
            return Ok(Some(RestoredFile {
                stream,
                plain,
                read,
                size: clear.then_some(version.size),
                content: content.map(str::to_string),
                stored_size: (!plain && version.iv.is_none() && version.size > 0)
                    .then_some(version.size),
            }));
        }
        Ok(None)
    }
}

/// The keys the files of a library may have been written with.
struct LibraryKeys {
    library: Option<FileKeys>,
    former: Option<FileKeys>,
    /// Those of the library when each of its backups was made.
    backups: HashMap<String, Option<FileKeys>>,
}

/// A file of a backup, being read.
struct RestoredFile {
    stream: AsyncReadPinBox,
    /// In clear, to write as the library writes its files.
    plain: bool,
    /// Bytes read from the backup, and how many it has when it is known.
    read: Arc<AtomicU64>,
    size: Option<u64>,
    /// The hash of what it has, when it isn't the content the media had last.
    content: Option<String>,
    /// The size it will have in the library, when it is known.
    stored_size: Option<u64>,
}

impl RestoredFile {
    async fn copy(mut self, writer: &mut (impl AsyncWrite + Unpin)) -> RsResult<()> {
        tokio::io::copy(&mut self.stream, writer).await?;
        if (self.size).is_some_and(|size| size != self.read.load(Ordering::Relaxed)) {
            return Err(RsError::Error(
                "The file of the backup isn't whole".to_string(),
            ));
        }
        Ok(())
    }
}

/// Whether a path stays in the folder it is for.
pub(super) fn is_below(path: &str) -> bool {
    (Path::new(path).components())
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

/// Writes a file in the folder of a library under another name first: a file that is there is
/// whole. The name is the same when it is tried again, so nothing is left of a server stopped
/// meanwhile.
async fn write_local(
    file: RestoredFile,
    writing: Option<&FileKeys>,
    subject: &Subject,
    path: &Path,
    media_id: &str,
) -> RsResult<()> {
    let folder = path.parent().unwrap_or(Path::new("."));
    tokio::fs::create_dir_all(folder).await?;
    let partial = folder.join(format!(".{media_id}.restoring"));
    let write = async {
        let written = tokio::fs::File::create(&partial).await?;
        let mut writer = library_writer(writing, subject, written)?;
        file.copy(&mut writer).await?;
        writer.shutdown().await?;
        drop(writer);
        let written = (tokio::fs::File::options().write(true).open(&partial)).await?;
        written.sync_all().await?;
        // A file sent to the library before may have taken the name.
        if tokio::fs::try_exists(path).await? {
            return Err(RsError::Error("Another file has its name".to_string()));
        }
        tokio::fs::rename(&partial, path).await?;
        Ok(())
    };
    let written = write.await;
    if written.is_err() {
        let _ = tokio::fs::remove_file(&partial).await;
    }
    written
}
