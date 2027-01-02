//! Libraries encrypted by their clients (`crypt`) in the second version of the format: their
//! keyring, and the medias encrypted with it. The server has no key: it keeps what clients
//! send and checks the little it can read. See `docs/MEDIA_FILES.md`, "Libraries with a
//! keyring".

use std::{future::Future, io::Cursor, path::PathBuf};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use nanoid::nanoid;
use redseat_crypto::v2::{
    self, KeyId, Keyring, OBJECT_START_SIZE, ObjectHeader, Subject, keyed_hash_key_id, text_key_id,
};
use rs_plugin_common_interfaces::domain::media::MediaFileReplacement;
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
};

use crate::{
    domain::{
        ElementAction, MediaElement,
        library::{LibraryMessage, LibraryRole, LibraryType, ServerLibrary, ServerLibraryForRead},
        media::{
            DEFAULT_MIME, Media, MediaForAdd, MediaForInsert, MediaForUpdate, MediaWithAction,
            MediasMessage,
        },
        progress::{RsProgress, RsProgressType},
    },
    error::RsResult,
    plugins::sources::{
        UnsavedFile, async_reader_progress::ProgressReader, local_provider_for_library,
    },
    tools::log::{LogServiceType, log_error},
};

use super::{
    ModelController,
    error::{Error, Result},
    image_files::{IMAGE_FILES_LOCK, image_read_paths},
    libraries::map_library_for_user,
    store::sql::library::medias::ReplacedFile,
    users::ConnectedUser,
};

/// Longest record accepted: the format's 1 MiB of JSON, encrypted and in base64url.
const MAX_RECORD_SIZE: usize = (1024 * 1024 + 64) * 4 / 3 + 8;

/// Something encrypted that isn't as the format, or the library's keyring, says.
fn invalid(error: v2::Error) -> Error {
    Error::InvalidEncryption(error.name().to_string())
}

fn parse_keyring(text: &str) -> Result<Keyring> {
    let bytes = URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|_| invalid(v2::Error::InvalidFormat("base64url")))?;
    Keyring::parse(&bytes).map_err(invalid)
}

/// Where a copy of the keyring of a library is kept: with its files, whose keys it holds, so
/// that they can still be opened once the server is gone. A library on a plugin's storage has
/// it with its images, on the server.
async fn keyring_copy_path(library: &ServerLibrary) -> RsResult<PathBuf> {
    let name = format!(".keyring-{}.rsk", library.id);
    Ok(match &library.root {
        // A cleaning leaves the files whose name starts with a dot.
        Some(root) if library.source == "PathProvider" => PathBuf::from(root).join(name),
        _ => local_provider_for_library(library)
            .await?
            .get_full_path(&name),
    })
}

async fn write_keyring_copy(library: &ServerLibrary, keyring: &Keyring) -> RsResult<()> {
    let path = keyring_copy_path(library).await?;
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder).await?;
    }
    let written = path.with_extension("rsk-new");
    let mut file = fs::File::create(&written).await?;
    file.write_all(keyring.as_bytes()).await?;
    file.sync_all().await?;
    drop(file);
    fs::rename(&written, &path).await?;
    Ok(())
}

/// Checks the record of a media: one of the library's current key.
fn check_record(record: &str, key: &KeyId) -> Result<()> {
    if record.len() > MAX_RECORD_SIZE {
        return Err(invalid(v2::Error::InvalidFormat("record too long")));
    }
    check_key(text_key_id(record), key)
}

/// Checks what stands for the hash of a file: made with the library's current key.
fn check_hash(hash: &str, key: &KeyId) -> Result<()> {
    check_key(keyed_hash_key_id(hash), key)
}

fn check_key(written_with: v2::Result<KeyId>, key: &KeyId) -> Result<()> {
    if written_with.map_err(invalid)? == *key {
        Ok(())
    } else {
        Err(invalid(v2::Error::WrongKey))
    }
}

/// Checks the thumbnail of a media, whole.
fn check_thumb(media_id: &str, thumb: &[u8], key: &KeyId) -> Result<()> {
    ObjectHeader::parse(thumb)
        .and_then(|header| {
            header.check_upload(
                &Subject::image(".thumbs", media_id, None),
                key,
                thumb.len() as u64,
            )
        })
        .map_err(invalid)
}

/// The names of `infos` that are only in the record of a media that has one: the server
/// must not learn them. Every field is named here, so a new one has to be put on a side.
pub(super) fn names_in_clear(infos: &MediaForUpdate) -> Vec<&'static str> {
    let MediaForUpdate {
        // Said in clear.
        id: _,
        record: _,
        record_revision: _,
        kind: _,
        created: _,
        width: _,
        height: _,
        duration: _,
        progress: _,
        rating: _,
        add_tags: _,
        remove_tags: _,
        add_series: _,
        remove_series: _,
        add_people: _,
        remove_people: _,
        movie: _,
        remove_movie: _,
        book: _,
        remove_book: _,
        upload_id: _,
        ignore_origin_duplicate: _,
        // Checked apart: only with a file.
        md5,
        original_hash,
        // In the record.
        name,
        description,
        mimetype,
        size,
        modified,
        orientation,
        color_space,
        icc,
        mp,
        vcodecs,
        acodecs,
        fps,
        bitrate,
        focal,
        iso,
        model,
        sspeed,
        f_number,
        pages,
        tags_lookup,
        series_lookup,
        season,
        episode,
        people_lookup,
        long,
        lat,
        gps,
        origin,
        origin_url,
        lang,
        thumbsize,
        iv,
        original_id,
        // The server's to say.
        uploader,
        uploadkey,
    } = infos;
    [
        (md5.is_some(), "md5"),
        (original_hash.is_some(), "originalHash"),
        (name.is_some(), "name"),
        (description.is_some(), "description"),
        (mimetype.is_some(), "mimetype"),
        (size.is_some(), "size"),
        (modified.is_some(), "modified"),
        (orientation.is_some(), "orientation"),
        (color_space.is_some(), "colorSpace"),
        (icc.is_some(), "icc"),
        (mp.is_some(), "mp"),
        (vcodecs.is_some(), "vcodecs"),
        (acodecs.is_some(), "acodecs"),
        (fps.is_some(), "fps"),
        (bitrate.is_some(), "bitrate"),
        (focal.is_some(), "focal"),
        (iso.is_some(), "iso"),
        (model.is_some(), "model"),
        (sspeed.is_some(), "sspeed"),
        (f_number.is_some(), "fNumber"),
        (pages.is_some(), "pages"),
        (tags_lookup.is_some(), "tagsLookup"),
        (series_lookup.is_some(), "seriesLookup"),
        (season.is_some(), "season"),
        (episode.is_some(), "episode"),
        (people_lookup.is_some(), "peopleLookup"),
        (long.is_some(), "long"),
        (lat.is_some(), "lat"),
        (gps.is_some(), "gps"),
        (origin.is_some(), "origin"),
        (origin_url.is_some(), "originUrl"),
        (lang.is_some(), "lang"),
        (thumbsize.is_some(), "thumbsize"),
        (iv.is_some(), "iv"),
        (original_id.is_some(), "originalId"),
        (uploader.is_some(), "uploader"),
        (uploadkey.is_some(), "uploadkey"),
    ]
    .into_iter()
    .filter_map(|(given, name)| given.then_some(name))
    .collect()
}

fn check_no_clear_infos(infos: &MediaForUpdate) -> Result<()> {
    let names = names_in_clear(infos);
    if names.is_empty() {
        Ok(())
    } else {
        Err(Error::InvalidEncryption(format!(
            "in clear: {}",
            names.join(", ")
        )))
    }
}

/// A media id a client may choose: what the server's own are made of, long enough that two
/// never meet.
fn check_media_id(id: &str) -> Result<()> {
    let valid = (16..=64).contains(&id.len())
        && (id.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte));
    if valid {
        Ok(())
    } else {
        Err(Error::InvalidIdForAction(
            "add_encrypted_media".to_string(),
            id.to_string(),
        ))
    }
}

/// What a client sends is refused once it has sent it all: an answer given while it still
/// sends is often lost, and a client that got none tries again.
async fn refuse<R: AsyncRead + Unpin>(mut reader: R, error: Error) -> crate::Error {
    let _ = tokio::io::copy(&mut reader, &mut tokio::io::sink()).await;
    error.into()
}

/// Does this work to its end, also when the client that asked for it is gone.
async fn to_the_end<T: Send + 'static>(
    work: impl Future<Output = RsResult<T>> + Send + 'static,
) -> RsResult<T> {
    tokio::spawn(work)
        .await
        .map_err(|error| crate::Error::Error(format!("Saving the media stopped: {error}")))?
}

/// A file written to the storage of a library, that no media has yet.
struct WrittenObject {
    file: UnsavedFile,
    source: String,
    size: u64,
}

impl ModelController {
    /// The keyring of a library its clients encrypt: none while it is in the first version
    /// of the format.
    pub async fn library_keyring(&self, library_id: &str) -> Result<Option<Keyring>> {
        self.cache_get_library(library_id)
            .await
            .and_then(|library| library.keyring)
            .map(|keyring| parse_keyring(&keyring))
            .transpose()
    }

    /// The id of the key everything new in a library is encrypted with. A restored library
    /// has the keyring of its former id until an admin gives it its own: it takes nothing.
    async fn writing_key_id(&self, library_id: &str) -> Result<KeyId> {
        let keyring = (self.library_keyring(library_id).await?)
            .ok_or_else(|| Error::InvalidEncryption("a library without keyring".to_string()))?;
        if keyring.library() != library_id {
            return Err(invalid(v2::Error::WrongObject));
        }
        Ok(keyring.key_id())
    }

    /// Sets the keyring of a library: its first one, or one that follows the one it has.
    pub async fn set_library_keyring(
        &self,
        library_id: &str,
        keyring: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<ServerLibraryForRead> {
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let keyring = parse_keyring(keyring)?;
        if keyring.library() != library_id {
            return Err(invalid(v2::Error::WrongObject));
        }
        // The one of its backup may be newer than the one the server has.
        self.ensure_library_restored(library_id)?;

        // Held from the read of the one it replaces: of two devices, one is refused.
        let _update_guard = self.library_update_lock.lock().await;
        let library = (self.store.get_library(library_id).await?)
            .ok_or_else(|| Error::LibraryNotFound(library_id.to_string()))?;
        if library.crypt != Some(true) || library.is_virtual() || library.password.is_some() {
            return Err(Error::InvalidLibraryEncryptionRequest(
                "Only a library encrypted by its clients has a keyring".to_string(),
            ));
        }
        let stored = library.keyring.as_deref().map(parse_keyring).transpose()?;
        if !keyring.can_replace(library_id, stored.as_ref()) {
            return Err(Error::ChangedSinceRead(library_id.to_string()));
        }
        let text = URL_SAFE_NO_PAD.encode(keyring.as_bytes());
        self.store
            .set_library_keyring(library_id, text.clone())
            .await?;
        let library = ServerLibrary {
            keyring: Some(text),
            ..library
        };
        self.cache_update_library(library.clone()).await;
        // The database has it: the copy is one more chance, for the day it is lost.
        if let Err(error) = write_keyring_copy(&library, &keyring).await {
            log_error(
                LogServiceType::Source,
                format!("Unable to copy the keyring of the library {library_id}: {error:#}"),
            );
        }
        self.send_library(LibraryMessage {
            action: ElementAction::Updated,
            library: library.clone(),
        });
        map_library_for_user(library, requesting_user)
            .map(|library| self.with_sign_in(library))
            .ok_or_else(|| Error::LibraryNotFound(library_id.to_string()))
    }

    /// Removes the copy of the keyring kept with the files of a library, when they go too.
    pub(super) async fn remove_keyring_copy(library: &ServerLibrary) -> RsResult<()> {
        match fs::remove_file(keyring_copy_path(library).await?).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Checks a change to a media of a library its clients encrypt, before anything of it
    /// is written: what it says is in its record, encrypted with the current key.
    pub(super) async fn check_encrypted_update(
        &self,
        library_id: &str,
        media: &Media,
        update: &MediaForUpdate,
    ) -> Result<()> {
        if media.record.is_some() {
            check_no_clear_infos(update)?;
        }
        let Some(record) = &update.record else {
            return Ok(());
        };
        // A media without one gets it with its file ([`Self::replace_media_file`]).
        if media.record.is_none() {
            return Err(Error::InvalidEncryption(
                "a record without an encrypted file".to_string(),
            ));
        }
        check_record(record, &self.writing_key_id(library_id).await?)?;
        if update.record_revision != media.record_revision {
            return Err(Error::ChangedSinceRead(media.id.clone()));
        }
        Ok(())
    }

    /// Writes an encrypted file to the storage of a library, as it comes, once its header
    /// says it is the one of this media, with the current key.
    async fn write_object<R: AsyncRead + Unpin + Send>(
        &self,
        library_id: &str,
        media_id: &str,
        key: &KeyId,
        mut reader: R,
        size: Option<u64>,
    ) -> RsResult<WrittenObject> {
        let subject = Subject::media(media_id);
        let header = match read_header(&mut reader).await? {
            Ok(header) => header,
            Err(error) => return Err(refuse(reader, invalid(error)).await),
        };
        let header_size = header.as_bytes().len() as u64;
        // The size isn't known yet: the one of an empty file is always possible.
        if let Err(error) = header.check_upload(&subject, key, header_size + 16) {
            return Err(refuse(reader, invalid(error)).await);
        }

        let storage = self.source_for_library(library_id).await?;
        // A name of its own: never the one of the file it replaces, whatever the storage
        // does with a name it already has.
        let name = format!("{media_id}-{}", nanoid!(8));
        let (source, writer) = storage
            .writer(&name, size, Some(DEFAULT_MIME.to_string()))
            .await?;
        // Until it is a media's, a write that fails or stops leaves no file behind. The
        // writer, bound after, is closed first.
        let mut file = UnsavedFile::pending(storage, source);
        let mut writer = writer;
        let mut whole = Cursor::new(header.as_bytes()).chain(reader);
        let written = tokio::io::copy(&mut whole, &mut writer).await?;
        writer.flush().await?;
        writer.shutdown().await?;
        drop(writer);
        let source = file.source().await?;
        if let Err(error) = header.check_upload(&subject, key, written) {
            file.discard().await?;
            return Err(invalid(error).into());
        }
        Ok(WrittenObject {
            file,
            source,
            size: written,
        })
    }

    /// Adds a media sent encrypted to a library with a keyring: `infos` has the id the client
    /// chose, its record and its keyed hash. A file already there (the same hash) answers
    /// its media, as [`Self::upload_library_file`] does.
    pub async fn add_encrypted_media<R: AsyncRead + Unpin + Send>(
        &self,
        library_id: &str,
        mut infos: MediaForUpdate,
        thumb: Option<Vec<u8>>,
        reader: R,
        size: Option<u64>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Media> {
        // An upload key has it too.
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let upload_key = requesting_user.check_upload_key(library_id).ok();
        let upload_key = upload_key.map(|key| key.id.clone());
        if let Err(error) = self.ensure_no_restore_runs(library_id) {
            return Err(refuse(reader, error).await);
        }
        let checked = match self.writing_key_id(library_id).await {
            Ok(key) => NewMedia::take(&mut infos, thumb.as_deref(), &key).map(|new| (key, new)),
            Err(error) => Err(error),
        }
        .and_then(|checked| {
            // A user's own, which an upload key isn't.
            if infos.rating.is_some() || infos.progress.is_some() {
                requesting_user.user_id()?;
            }
            Ok(checked)
        });
        let (key, new) = match checked {
            Ok(checked) => checked,
            Err(error) => return Err(refuse(reader, error).await),
        };
        let upload_id = infos.upload_id.clone().unwrap_or_else(|| nanoid!());
        let store = self.store.get_library_store(library_id)?;
        let tx_progress =
            self.create_progress_sender(library_id.to_string(), Some(upload_id.clone()), None);
        let name = format!("{}.bin", new.id);
        let progress = |kind: RsProgressType, current: u64, total: Option<u64>| RsProgress {
            media: None,
            id: upload_id.clone(),
            total,
            current: Some(current),
            kind,
            filename: Some(name.clone()),
        };

        // By its hash first: a client that had no answer sends the same file again, with the
        // same id or another.
        let existing = store.get_media_by_hash(new.md5.clone(), true).await;
        if let Some(existing) = existing.map(|media| media.item) {
            let size = existing.size.unwrap_or_default();
            let kind = RsProgressType::Duplicate(existing.id.clone());
            let _ = tx_progress.send(progress(kind, size, Some(size))).await;
            let duplicate =
                Error::Duplicate(existing.id.clone(), MediaElement::Media(existing.clone()));
            let error = refuse(reader, duplicate).await;
            return self
                .already_added(library_id, error, &[], requesting_user)
                .await;
        }
        if store.get_media(&new.id, None).await?.is_some() {
            return Err(refuse(reader, Error::MediaIdTaken(new.id)).await);
        }

        let reader = ProgressReader::new(
            reader,
            progress(RsProgressType::Transfert, 0, size),
            tx_progress.clone(),
        );
        let written = self
            .write_object(library_id, &new.id, &key, reader, size)
            .await?;
        let insert = MediaForInsert {
            id: new.id.clone(),
            media: MediaForAdd {
                source: Some(written.source),
                name: name.clone(),
                kind: infos.kind.clone().unwrap_or_default(),
                mimetype: DEFAULT_MIME.to_string(),
                size: Some(written.size),
                md5: Some(new.md5),
                original_hash: new.original_hash,
                record: Some(new.record),
                uploader: requesting_user.user_id().ok(),
                uploadkey: upload_key,
                ..Default::default()
            },
        };
        let written_size = written.size;
        let (mc, library) = (self.clone(), library_id.to_string());
        let (id, user) = (new.id, requesting_user.clone());
        let media = to_the_end(async move {
            let (saving, in_library, saved) = (mc.clone(), library.clone(), id.clone());
            (written.file)
                .save(async move {
                    if let Err(error) = store.add_media(insert).await {
                        // Another upload may have taken the id meanwhile.
                        return Err(match store.get_media(&saved, None).await? {
                            Some(_) => Error::MediaIdTaken(saved).into(),
                            None => error.into(),
                        });
                    }
                    // Once the id is this media's.
                    if thumb.is_some() {
                        saving.replaced_thumb(&in_library, &saved, thumb).await;
                    }
                    Ok(())
                })
                .await?;
            mc.write_media_update(&library, id.clone(), infos, false, &user)
                .await?;
            mc.encrypted_media_changed(&library, &id, ElementAction::Added, &user)
                .await
        })
        .await?;
        // The transfer's last event, once nothing can fail it.
        let _ = tx_progress
            .send(progress(
                RsProgressType::Finished,
                written_size,
                Some(written_size),
            ))
            .await;
        Ok(media)
    }

    /// Replaces the file of a media, its thumbnail and all that is known about it at once,
    /// in a library with a keyring: see [`MediaFileReplacement`].
    pub async fn replace_media_file<R: AsyncRead + Unpin + Send>(
        &self,
        library_id: &str,
        media_id: &str,
        replacement: MediaFileReplacement,
        thumb: Option<Vec<u8>>,
        reader: R,
        size: Option<u64>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Media> {
        requesting_user.check_file_replacement(library_id)?;
        if let Err(error) = self.ensure_no_restore_runs(library_id) {
            return Err(refuse(reader, error).await);
        }
        let key = match self.writing_key_id(library_id).await {
            Ok(key) => key,
            Err(error) => return Err(refuse(reader, error).await),
        };
        let checked = check_record(&replacement.record, &key)
            .and_then(|()| check_hash(&replacement.md5, &key))
            .and_then(|()| match &replacement.original_hash {
                Some(hash) => check_hash(hash, &key),
                None => Ok(()),
            })
            .and_then(|()| match &thumb {
                Some(thumb) => check_thumb(media_id, thumb, &key),
                None => Ok(()),
            });
        if let Err(error) = checked {
            return Err(refuse(reader, error).await);
        }
        let store = self.store.get_library_store(library_id)?;
        let Some(media) = store.get_media(media_id, None).await? else {
            return Err(refuse(reader, Error::MediaNotFound(media_id.to_string())).await);
        };
        let changed = || Error::ChangedSinceRead(media_id.to_string());
        // Looked at again as it is replaced.
        if media.item.modified.unwrap_or_default() != replacement.modified {
            return Err(refuse(reader, changed()).await);
        }

        let written = self
            .write_object(library_id, media_id, &key, reader, size)
            .await?;
        let file = ReplacedFile {
            modified: replacement.modified,
            source: written.source,
            size: written.size,
            name: format!("{media_id}.bin"),
            mimetype: DEFAULT_MIME.to_string(),
            md5: replacement.md5,
            original_hash: replacement.original_hash,
            record: replacement.record,
        };
        let (mc, library, id) = (self.clone(), library_id.to_string(), media_id.to_string());
        let (replaced, user) = (changed(), requesting_user.clone());
        // To the removal of the former file: a client gone meanwhile leaves neither half a
        // replacement nor a file too many.
        to_the_end(async move {
            let (saving, in_library, media_id) = (mc.clone(), library.clone(), id.clone());
            (written.file)
                .save(async move {
                    let source = file.source.replace('\\', "/");
                    let Some(former) = store.replace_media_file(media_id.clone(), file).await?
                    else {
                        return Err(replaced.into());
                    };
                    saving.replaced_thumb(&in_library, &media_id, thumb).await;
                    // Never the file just written, should the storage give it the same name.
                    let former = former.filter(|former| former.replace('\\', "/") != source);
                    if let Some(former) = former {
                        saving
                            .remove_former_file(&in_library, &media_id, &former)
                            .await;
                    }
                    Ok(())
                })
                .await?;
            mc.encrypted_media_changed(&library, &id, ElementAction::Updated, &user)
                .await
        })
        .await
    }

    /// The thumbnail of a media whose file was just written: the new one, or none. A former
    /// one stays only if it can still be read, in the second version: the first needs what was
    /// known of the file. The media is saved already: a failure is only logged. Nothing waits
    /// for the library's access: the caller's file holds it.
    async fn replaced_thumb(&self, library_id: &str, media_id: &str, thumb: Option<Vec<u8>>) {
        let result: RsResult<()> = async {
            match thumb {
                Some(thumb) => {
                    self.update_library_image_files(
                        library_id,
                        ".thumbs",
                        media_id,
                        &None,
                        &None,
                        thumb.as_slice(),
                    )
                    .await?
                }
                None if self.remove_former_thumb(library_id, media_id).await? => {}
                None => return Ok(()),
            }
            // After the file: who asks for this version is told to keep what it gets.
            (self.store.get_library_store(library_id)?)
                .update_media_thumb(media_id.to_string())
                .await?;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            log_error(
                LogServiceType::Source,
                format!("Unable to replace the thumbnail of {media_id}: {error:#}"),
            );
        }
    }

    /// Removes the thumbnail of a media, unless it is one of the second version.
    async fn remove_former_thumb(&self, library_id: &str, media_id: &str) -> Result<bool> {
        let storage = self
            .library_source_for_library_unchecked(library_id)
            .await?;
        let _lock = IMAGE_FILES_LOCK.lock().await;
        let [_, path] = image_read_paths(".thumbs", media_id, &None, &None);
        let mut start = [0; 8];
        if let Ok(mut file) = fs::File::open(storage.get_full_path(&path)).await
            && file.read_exact(&mut start).await.is_ok()
            && v2::is_object(&start)
        {
            return Ok(false);
        }
        Self::remove_image_slot_files(&storage, ".thumbs", media_id, &None, &None).await;
        Ok(true)
    }

    /// Removes the file a media had before its replacement.
    async fn remove_former_file(&self, library_id: &str, media_id: &str, former: &str) {
        let removed = async {
            let storage = self.source_for_library_unchecked(library_id).await?;
            // Tried for a few seconds: someone may be reading it.
            UnsavedFile::written(storage, former.to_string())
                .discard()
                .await
        };
        if let Err(error) = removed.await {
            log_error(
                LogServiceType::Source,
                format!("Unable to remove {former}, the former file of {media_id}: {error:#}"),
            );
        }
    }

    async fn encrypted_media_changed(
        &self,
        library_id: &str,
        media_id: &str,
        action: ElementAction,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Media> {
        let media = (self.store.get_library_store(library_id)?)
            .get_media(media_id, requesting_user.user_id().ok())
            .await?
            .ok_or_else(|| Error::MediaNotFound(media_id.to_string()))?;
        self.send_media(MediasMessage {
            library: library_id.to_string(),
            medias: vec![MediaWithAction {
                media: media.clone(),
                action,
            }],
        });
        Ok(media.item)
    }

    /// Checks the thumbnail sent for a media of a library with a keyring.
    pub(super) async fn check_encrypted_thumb(
        &self,
        library_id: &str,
        media_id: &str,
        thumb: &[u8],
    ) -> Result<()> {
        if self.library_keyring(library_id).await?.is_none() {
            return Ok(());
        }
        check_thumb(media_id, thumb, &self.writing_key_id(library_id).await?)
    }
}

/// What a client must say of a media it sends, taken from its infos.
struct NewMedia {
    id: String,
    record: String,
    md5: String,
    original_hash: Option<String>,
}

impl NewMedia {
    fn take(infos: &mut MediaForUpdate, thumb: Option<&[u8]>, key: &KeyId) -> Result<Self> {
        let missing = |name: &str| Error::InvalidEncryption(format!("no {name}"));
        let new = NewMedia {
            id: infos.id.take().ok_or_else(|| missing("id"))?,
            record: infos.record.take().ok_or_else(|| missing("record"))?,
            md5: infos.md5.take().ok_or_else(|| missing("md5"))?,
            original_hash: infos.original_hash.take(),
        };
        infos.record_revision = None;
        check_media_id(&new.id)?;
        check_record(&new.record, key)?;
        check_hash(&new.md5, key)?;
        if let Some(hash) = &new.original_hash {
            check_hash(hash, key)?;
        }
        check_no_clear_infos(infos)?;
        if let Some(thumb) = thumb {
            check_thumb(&new.id, thumb, key)?;
        }
        Ok(new)
    }
}

/// Reads the header an object starts with, leaving the reader after it. The outer error is
/// the reader's; the inner one says that what comes isn't an object.
async fn read_header<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<v2::Result<ObjectHeader>> {
    let mut header = Vec::with_capacity(OBJECT_START_SIZE);
    (&mut *reader)
        .take(OBJECT_START_SIZE as u64)
        .read_to_end(&mut header)
        .await?;
    // The limits are checked before the rest is read.
    let length = match ObjectHeader::length(&header) {
        Ok(length) => length,
        Err(error) => return Ok(Err(error)),
    };
    (&mut *reader)
        .take((length - header.len()) as u64)
        .read_to_end(&mut header)
        .await?;
    Ok(ObjectHeader::parse(&header))
}

#[cfg(test)]
mod tests;
