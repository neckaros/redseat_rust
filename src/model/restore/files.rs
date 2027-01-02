//! The files of a library that aren't there, from its backups. They are written as the backup
//! has them: as the library stored them, with its key.

use std::{collections::HashMap, path::Path};

use futures::StreamExt;
use nanoid::nanoid;
use tokio::io::AsyncWriteExt;

use super::{RestoreFailure, RestorePhase, failed};
use crate::{
    domain::backup::BackupFile,
    error::{RsError, RsResult},
    model::{
        ModelController, backups::backup_source_matches, error::Error,
        store::sql::library::medias::MediaFile,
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
    pub(super) async fn restore_media_files(&self, library_id: &str) -> RsResult<RestorePhase> {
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
        let protected = library.password.is_some();
        let failures = futures::stream::iter(medias)
            .take_while(|_| std::future::ready(!self.restores.is_stopping(&status)))
            .map(|media| {
                let versions = versions.remove(&media.id).unwrap_or_default();
                let status = &status;
                async move {
                    let restored = (self)
                        .restore_media_file(library_id, &media, &versions, protected)
                        .await;
                    if let Err(error) = &restored {
                        log_error(
                            LogServiceType::Scheduler,
                            format!(
                                "Unable to restore the file of media {}: {error:#}",
                                media.id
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
        protected: bool,
    ) -> RsResult<Restored> {
        let storage = self.source_for_library(library_id).await?;
        if storage.has(&media.source).await? {
            return Ok(Restored::There);
        }
        let Some((version, mut stream)) = (self.open_newest(versions_of(media, versions)).await)?
        else {
            return Ok(Restored::Missing);
        };
        // Whole for sure when encrypted: a part of it ends with an error.
        let size = (version.key.is_none() && version.iv.is_none()).then_some(version.size);
        if let Some(path) = storage.local_path(&media.source) {
            write_local(&mut stream, &path, &media.id, size).await?;
            return Ok(Restored::Written);
        }
        // Another storage names its files itself: the media then has another one.
        let name = match protected {
            true => nanoid!(),
            false => media.name.clone(),
        };
        let stored_size = (version.iv.is_none() && version.size > 0).then_some(version.size);
        let (source, mut writer) = storage
            .writer(&name, stored_size, media.mimetype.clone())
            .await?;
        let mut file = UnsavedFile::pending(storage, source);
        copy_whole(&mut stream, &mut writer, size).await?;
        writer.shutdown().await?;
        drop(writer);
        let source = file.source().await?;
        if source == media.source {
            drop(file.saved());
            return Ok(Restored::Written);
        }
        let store = self.store.get_library_store(library_id)?;
        let former = media.source.clone();
        file.save(async move {
            match store.replace_source(&former, &source).await? {
                0 => Err(RsError::Error("The media has another file".to_string())),
                _ => Ok(()),
            }
        })
        .await?;
        Ok(Restored::Written)
    }
}

async fn copy_whole(
    stream: &mut AsyncReadPinBox,
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    size: Option<u64>,
) -> RsResult<()> {
    let copied = tokio::io::copy(stream, writer).await?;
    if size.is_some_and(|size| size != copied) {
        return Err(RsError::Error(
            "The file of the backup isn't whole".to_string(),
        ));
    }
    Ok(())
}

/// Writes a file in the folder of a library under another name first: a file that is there is
/// whole. The name is the same when it is tried again, so nothing is left of a server stopped
/// meanwhile.
async fn write_local(
    stream: &mut AsyncReadPinBox,
    path: &Path,
    media_id: &str,
    size: Option<u64>,
) -> RsResult<()> {
    let folder = path.parent().unwrap_or(Path::new("."));
    tokio::fs::create_dir_all(folder).await?;
    let partial = folder.join(format!(".{media_id}.restoring"));
    let write = async {
        let mut file = tokio::fs::File::create(&partial).await?;
        copy_whole(stream, &mut file, size).await?;
        file.shutdown().await?;
        file.sync_all().await?;
        drop(file);
        // A file sent to the library meanwhile may have taken the name.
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
