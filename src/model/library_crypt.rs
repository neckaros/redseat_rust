//! Encryption of the files of the libraries the server protects: it holds their key and
//! reads and writes them alone. It hides the files from the storage they are on, and nobody
//! is ever asked for anything. See `docs/MEDIA_FILES.md`, "Libraries protected by the server".
//!
//! Files are written in the second version of the format (`redseat_crypto::v2`), with a
//! random key of the library. Those of the first version, whose key came from a password,
//! are still read, until they are converted ([`super::library_crypt_upgrade`]).

use std::{
    io::Cursor,
    path::Path,
    pin::Pin,
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use redseat_crypto::v2::{
    self, Layout, MasterKey, OBJECT_START_SIZE, ObjectDecryptor, ObjectEncryptor, ObjectHeader,
    Subject,
    async_io::{ObjectReader, ObjectWriter, read_header},
    is_object,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWrite};

use super::{ModelController, users::ConnectedUser};
use crate::{
    domain::library::ServerLibrary,
    error::{RsError, RsResult},
    plugins::sources::{AsyncReadPinBox, FileStreamResult, RangeResponse, Source},
    routes::mw_range::RangeDefinition,
    tools::{
        encryption::{CTR_NONCE_SIZE, CtrDecryptReader, derive_key},
        log::{LogServiceType, log_error},
    },
};

/// What a library keeps in `password`: its key, and the password its files of the first
/// version were encrypted with. A library that wasn't started since has the password alone.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Secret {
    /// As [`MasterKey::recovery_key`] writes it.
    master_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    password: Option<String>,
    /// No file of the library is in the first version anymore. The password stays: backups
    /// made before hold files it opens.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    converted: bool,
}

/// The start of a [`Secret`], which no password has.
const SECRET_START: &str = "{\"masterKey\":";

/// The keys of a library the server protects.
#[derive(Clone)]
pub struct FileKeys {
    /// `None` until the library gets its key: nothing is written for it meanwhile.
    master: Option<MasterKey>,
    password: Option<String>,
    converted: bool,
}

impl std::fmt::Debug for FileKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileKeys(..)")
    }
}

fn crypto_error(error: v2::Error) -> RsError {
    RsError::Error(format!("Encryption error: {error}"))
}

impl FileKeys {
    /// The keys of a new protection, or those a library whose files have a password needs.
    pub fn generate(password: Option<String>) -> RsResult<Self> {
        Ok(Self {
            master: Some(MasterKey::generate().map_err(crypto_error)?),
            password,
            converted: false,
        })
    }

    /// The keys in the `password` of a library.
    pub fn parse(stored: &str) -> RsResult<Self> {
        if !stored.starts_with(SECRET_START) {
            return Ok(Self {
                master: None,
                password: Some(stored.to_string()),
                converted: false,
            });
        }
        // Never the content in the error.
        let damaged = || RsError::Error("The key of the library can't be read".to_string());
        let secret: Secret = serde_json::from_str(stored).map_err(|_| damaged())?;
        let master = MasterKey::from_recovery_key(&secret.master_key).map_err(|_| damaged())?;
        Ok(Self {
            master: Some(master),
            password: secret.password,
            converted: secret.converted,
        })
    }

    /// As a library stores them.
    pub fn stored(&self) -> RsResult<String> {
        Ok(serde_json::to_string(&Secret {
            master_key: self.master()?.recovery_key().to_string(),
            password: self.password.clone(),
            converted: self.converted,
        })?)
    }

    /// The keys a library must have, from what it has: with a key of its own, to write with.
    /// `None` when it has one.
    pub fn with_master_key(stored: &str) -> RsResult<Option<Self>> {
        let keys = Self::parse(stored)?;
        if keys.master.is_some() {
            return Ok(None);
        }
        Self::generate(keys.password).map(Some)
    }

    fn master(&self) -> RsResult<&MasterKey> {
        self.master
            .as_ref()
            .ok_or_else(|| RsError::Error("The library has no key to write with".to_string()))
    }

    /// The key as its admin keeps it, to open the files without the server.
    pub fn recovery_key(&self) -> RsResult<String> {
        Ok(self.master()?.recovery_key().to_string())
    }

    /// Whether the library may have files of the first version.
    pub fn to_convert(&self) -> bool {
        self.password.is_some() && !self.converted
    }

    /// The same, once no file is in the first version.
    pub fn converted(mut self) -> Self {
        self.converted = true;
        self
    }

    fn encryptor(&self, subject: &Subject) -> RsResult<ObjectEncryptor> {
        ObjectEncryptor::new(subject, self.master()?).map_err(crypto_error)
    }

    /// The size a file of `plain_size` bytes has once stored.
    pub fn stored_size(&self, subject: &Subject, plain_size: u64) -> RsResult<u64> {
        (self.encryptor(subject)?.header())
            .stored_size(plain_size)
            .map_err(crypto_error)
    }

    /// Encrypts what is written to `file`, which is whole only once shut down.
    pub fn writer<W>(&self, subject: &Subject, file: W) -> RsResult<ObjectWriter<W>>
    where
        W: AsyncWrite + Unpin,
    {
        Ok(ObjectWriter::new(file, self.encryptor(subject)?))
    }

    /// A small file, as it is stored.
    pub fn encrypt(&self, subject: &Subject, plain: &[u8]) -> RsResult<Vec<u8>> {
        v2::encrypt_object(subject, self.master()?, plain).map_err(crypto_error)
    }

    /// A small file, from how it is stored.
    pub async fn decrypt(&self, stored: Vec<u8>, expected: &[Subject]) -> RsResult<Vec<u8>> {
        let (mut stream, _) = StoredStream::open(Box::pin(Cursor::new(stored)))
            .await?
            .decrypt(self, expected, None)?;
        let mut plain = Vec::new();
        stream.read_to_end(&mut plain).await?;
        Ok(plain)
    }
}

/// `file`, encrypted in a library with `keys`, as it is in another.
pub fn library_writer<W>(
    keys: Option<&FileKeys>,
    subject: &Subject,
    file: W,
) -> RsResult<Pin<Box<dyn AsyncWrite + Send>>>
where
    W: AsyncWrite + Send + Unpin + 'static,
{
    Ok(match keys {
        Some(keys) => Box::pin(keys.writer(subject, file)?),
        None => Box::pin(file),
    })
}

/// What an image is encrypted as, from its path in the library's folder of images
/// (`.series/<id>.Poster.webp`): the one of its slot, whatever its size and format.
pub fn image_subject(path: &str) -> Subject {
    let path = path.replace('\\', "/");
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", &path));
    let slot = name.rsplit_once('.').map_or(name, |(slot, _)| slot);
    let slot = [".thumb", ".small", ".large"]
        .iter()
        .find_map(|size| slot.strip_suffix(size))
        .unwrap_or(slot);
    const TYPES: [&str; 7] = [
        "poster",
        "background",
        "still",
        "card",
        "clearlogo",
        "clearart",
        "custom",
    ];
    match slot.rsplit_once('.') {
        Some((id, kind)) if TYPES.contains(&kind.to_ascii_lowercase().as_str()) => {
            Subject::image(folder, id, Some(kind))
        }
        _ => Subject::image(folder, slot, None),
    }
}

/// [`image_subject`] of a file under `root`, the library's folder of images.
pub fn image_file_subject(root: &Path, file: &Path) -> Subject {
    image_subject(&file.strip_prefix(root).unwrap_or(file).to_string_lossy())
}

/// A stored file read from its start, its version known.
pub struct StoredStream {
    /// `None` for the first version.
    header: Option<ObjectHeader>,
    /// What follows the header, or a file of the first version whole.
    rest: AsyncReadPinBox,
}

impl StoredStream {
    pub async fn open(mut stream: AsyncReadPinBox) -> RsResult<Self> {
        let mut start = Vec::with_capacity(OBJECT_START_SIZE);
        (&mut stream)
            .take(v2::OBJECT_MAGIC.len() as u64)
            .read_to_end(&mut start)
            .await?;
        let object = is_object(&start);
        let mut whole: AsyncReadPinBox = Box::pin(Cursor::new(start).chain(stream));
        let header = match object {
            true => Some(read_header(&mut whole).await.map_err(crypto_error)?),
            false => None,
        };
        Ok(Self {
            header,
            rest: whole,
        })
    }

    /// Whether the file is in the second version of the format.
    pub fn is_current(&self) -> bool {
        self.header.is_some()
    }

    /// The plain file when it is one of those expected, and its size from the one it has
    /// stored.
    pub fn decrypt(
        self,
        keys: &FileKeys,
        expected: &[Subject],
        stored_size: Option<u64>,
    ) -> RsResult<(AsyncReadPinBox, Option<u64>)> {
        let Some(header) = self.header else {
            let size = stored_size.map(|size| size.saturating_sub(CTR_NONCE_SIZE));
            let plain = CtrDecryptReader::new(self.rest, &v1_key(keys)?);
            return Ok((Box::pin(plain), size));
        };
        let cipher = header
            .cipher(expected, keys.master()?)
            .map_err(crypto_error)?;
        let size = match stored_size {
            Some(size) => Some(
                header
                    .layout(size)
                    .map_err(crypto_error)?
                    .unchecked_plain_size(),
            ),
            None => None,
        };
        let plain = ObjectReader::new(self.rest, ObjectDecryptor::new(cipher));
        Ok((Box::pin(plain), size))
    }
}

fn v1_key(keys: &FileKeys) -> RsResult<[u8; 32]> {
    keys.password
        .as_ref()
        .map(derive_key)
        .ok_or_else(|| RsError::Error("The file isn't encrypted with the library's key".into()))
}

/// The plain file, whole, when it is one of those expected.
pub async fn decrypt_stream(
    mut read: FileStreamResult<AsyncReadPinBox>,
    keys: &FileKeys,
    expected: &[Subject],
) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
    let (stream, size) = StoredStream::open(read.stream)
        .await?
        .decrypt(keys, expected, read.size)?;
    read.stream = stream;
    read.size = size;
    read.range = None;
    Ok(read)
}

/// A stored file to read by ranges: what was read of it to decrypt any part.
#[derive(Clone)]
pub struct StoredFile {
    version: StoredVersion,
    /// Of the plain file.
    size: u64,
}

#[derive(Clone)]
enum StoredVersion {
    First {
        key: [u8; 32],
        nonce: [u8; 16],
    },
    Second {
        header: Box<ObjectHeader>,
        layout: Layout,
        key: MasterKey,
    },
}

/// Read at once at the start of a file: more than any header the server writes.
const START_SIZE: u64 = 1024;

impl StoredFile {
    /// From the start of a file of `stored_size` bytes, at least its header.
    fn new(
        start: &[u8],
        stored_size: u64,
        keys: &FileKeys,
        expected: &[Subject],
    ) -> RsResult<Self> {
        if !is_object(start) {
            let nonce = (start.first_chunk::<16>())
                .ok_or_else(|| RsError::Error("The stored file is too short".to_string()))?;
            return Ok(Self {
                version: StoredVersion::First {
                    key: v1_key(keys)?,
                    nonce: *nonce,
                },
                size: stored_size.saturating_sub(CTR_NONCE_SIZE),
            });
        }
        let header = ObjectHeader::parse(start).map_err(crypto_error)?;
        header.expect(expected).map_err(crypto_error)?;
        let layout = header.layout(stored_size).map_err(crypto_error)?;
        Ok(Self {
            version: StoredVersion::Second {
                header: Box::new(header),
                layout,
                key: keys.master()?.clone(),
            },
            size: layout.unchecked_plain_size(),
        })
    }

    /// Where the end that proves the size is (the last byte included), for
    /// [`Self::check_size`]. The first version has none.
    fn proof(&self) -> Option<(u64, u64)> {
        match &self.version {
            StoredVersion::First { .. } => None,
            StoredVersion::Second { layout, .. } => {
                let last = layout.last_chunk();
                Some((last.start, last.end - 1))
            }
        }
    }

    fn check_size(&self, proof: &[u8]) -> RsResult<()> {
        if let StoredVersion::Second {
            header,
            layout,
            key,
        } = &self.version
        {
            (header.cipher(&[header.subject().clone()], key))
                .and_then(|cipher| cipher.check_size(layout, proof))
                .map_err(crypto_error)?;
        }
        Ok(())
    }

    /// Whether it is one of those expected. The first version doesn't say.
    fn is_one_of(&self, expected: &[Subject]) -> bool {
        match &self.version {
            StoredVersion::First { .. } => true,
            StoredVersion::Second { header, .. } => header.expect(expected).is_ok(),
        }
    }

    /// The size of the plain file.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The stored bytes to read for the plain ones from `start` to `end`, which is
    /// included, as in what is given.
    pub fn stored_range(&self, start: u64, end: u64) -> RsResult<(u64, u64)> {
        if start > end || end >= self.size {
            return Err(crate::Error::RangeNotSatisfiable(self.size));
        }
        match &self.version {
            StoredVersion::First { .. } => Ok((start + CTR_NONCE_SIZE, end + CTR_NONCE_SIZE)),
            StoredVersion::Second { layout, .. } => {
                let stored = layout.stored_range(start..end + 1).map_err(crypto_error)?;
                Ok((stored.start, stored.end - 1))
            }
        }
    }

    /// The plain bytes from `start` to `end`, from the stored ones at
    /// [`Self::stored_range`].
    pub fn decrypt_range(
        &self,
        stored: AsyncReadPinBox,
        start: u64,
        end: u64,
    ) -> RsResult<AsyncReadPinBox> {
        Ok(match &self.version {
            StoredVersion::First { key, nonce } => {
                let plain = CtrDecryptReader::new_at_offset(stored, key, nonce, start)?;
                Box::pin(plain.take(end - start + 1))
            }
            StoredVersion::Second {
                header,
                layout,
                key,
            } => {
                let decryptor = (header.cipher(&[header.subject().clone()], key))
                    .and_then(|cipher| ObjectDecryptor::range(cipher, layout, start..end + 1))
                    .map_err(crypto_error)?;
                Box::pin(ObjectReader::new(stored, decryptor))
            }
        })
    }

    /// A file held whole. For tests only.
    #[cfg(test)]
    pub fn of_bytes(stored: &[u8], keys: &FileKeys, expected: &[Subject]) -> RsResult<Self> {
        let file = Self::new(stored, stored.len() as u64, keys, expected)?;
        if let Some((start, end)) = file.proof() {
            file.check_size(&stored[start as usize..=end as usize])?;
        }
        Ok(file)
    }
}

/// The files of a plugin's storage read by ranges, kept so that a range is one request:
/// a video or an album is read with many. Their names never serve twice, so a kept file is
/// never another.
static STORED_FILES: LazyLock<Mutex<Vec<(String, Instant, StoredFile)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));
const STORED_FILES_KEPT: usize = 64;
const STORED_FILE_TTL: Duration = Duration::from_secs(30 * 60);

fn stored_files() -> MutexGuard<'static, Vec<(String, Instant, StoredFile)>> {
    STORED_FILES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn kept_file(name: &str) -> Option<StoredFile> {
    let mut kept = stored_files();
    kept.retain(|(_, at, _)| at.elapsed() < STORED_FILE_TTL);
    let (_, _, file) = kept.iter().find(|(other, _, _)| other == name)?;
    Some(file.clone())
}

fn keep_file(name: String, file: StoredFile) {
    let mut kept = stored_files();
    kept.retain(|(other, _, _)| *other != name);
    if kept.len() >= STORED_FILES_KEPT {
        // The one opened first goes.
        kept.sort_by_key(|(_, at, _)| *at);
        kept.remove(0);
    }
    kept.push((name, Instant::now(), file));
}

impl ModelController {
    /// The keys of a library the server protects. `None` for another, whose files are
    /// stored as they come.
    pub async fn library_file_keys(&self, library_id: &str) -> RsResult<Option<FileKeys>> {
        self.cache_get_library(library_id)
            .await
            .and_then(|library| library.password)
            .map(|stored| FileKeys::parse(&stored))
            .transpose()
    }

    /// What the file `source` of a media is encrypted as: this media's, or another's when
    /// both have the same file.
    pub(crate) async fn media_subjects(
        &self,
        library_id: &str,
        media_id: &str,
        source: &str,
    ) -> RsResult<Vec<Subject>> {
        let store = self.store.get_library_store(library_id)?;
        let mut subjects = vec![Subject::media(media_id)];
        for id in store.get_media_ids_with_source(source).await? {
            if id != media_id {
                subjects.push(Subject::media(&id));
            }
        }
        Ok(subjects)
    }

    /// Bytes `start..=end` of a stored file, as many as it has, and the size of the file.
    /// `None` when its storage doesn't answer ranges, or doesn't say the size.
    async fn read_stored(
        &self,
        storage: &dyn Source,
        library_id: &str,
        source: &str,
        (start, end): (u64, u64),
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<(Vec<u8>, u64)>> {
        let Some((read, size)) = self
            .stored_range_reader(storage, library_id, source, (start, end), requesting_user)
            .await?
        else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        (read.stream.take(end - start + 1))
            .read_to_end(&mut bytes)
            .await?;
        Ok(Some((bytes, size)))
    }

    /// As [`Self::read_stored`], not read yet.
    pub(super) async fn stored_range_reader(
        &self,
        storage: &dyn Source,
        library_id: &str,
        source: &str,
        (start, end): (u64, u64),
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<(FileStreamResult<AsyncReadPinBox>, u64)>> {
        // The range goes to the read too: a plugin's storage gives a request, which only
        // the read sends, and it would ask for the whole file without it.
        let range = Some(RangeDefinition {
            start: Some(start),
            end: Some(end),
        });
        let read = storage
            .get_file(source, range.clone())
            .await?
            .into_reader(
                Some(library_id),
                range,
                None,
                Some((self.clone(), requesting_user)),
                None,
            )
            .await?;
        let answered = (read.range.as_ref())
            .filter(|answered| answered.start == Some(start))
            .and_then(|answered| answered.size);
        Ok(answered.map(|size| (read, size)))
    }

    /// Opens a stored file to read it by ranges. `None` when its storage can't: it is then
    /// read from its start ([`decrypt_stream`]).
    pub(super) async fn open_stored_file(
        &self,
        storage: &dyn Source,
        library_id: &str,
        source: &str,
        keys: &FileKeys,
        expected: &[Subject],
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<StoredFile>> {
        // Not for a file on this machine: it is quick to read, and may be written again
        // under the same name.
        let name = (storage.local_path(source).is_none()).then(|| format!("{library_id}/{source}"));
        let kept = name.as_deref().and_then(kept_file);
        if let Some(kept) = kept.filter(|kept| kept.is_one_of(expected)) {
            return Ok(Some(kept));
        }
        let file = self
            .read_stored_file(storage, library_id, source, keys, expected, requesting_user)
            .await?;
        if let (Some(name), Some(file)) = (name, &file) {
            keep_file(name, file.clone());
        }
        Ok(file)
    }

    /// As [`Self::open_stored_file`], always read from the storage.
    pub(super) async fn read_stored_file(
        &self,
        storage: &dyn Source,
        library_id: &str,
        source: &str,
        keys: &FileKeys,
        expected: &[Subject],
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<StoredFile>> {
        let read = async |range| {
            self.read_stored(storage, library_id, source, range, requesting_user)
                .await
        };
        let Some((mut start, size)) = read((0, START_SIZE - 1)).await? else {
            return Ok(None);
        };
        if is_object(&start) {
            let length = ObjectHeader::length(&start).map_err(crypto_error)?;
            if length > start.len() {
                let Some((longer, _)) = read((0, length as u64 - 1)).await? else {
                    return Ok(None);
                };
                start = longer;
            }
        }
        let file = StoredFile::new(&start, size, keys, expected)?;
        if let Some((from, to)) = file.proof() {
            let held = start.get(from as usize..=to as usize);
            match held {
                Some(proof) => file.check_size(proof)?,
                None => {
                    let Some((proof, _)) = read((from, to)).await? else {
                        return Ok(None);
                    };
                    file.check_size(&proof)?;
                }
            }
        }
        Ok(Some(file))
    }

    /// The plain bytes `range` asks of a stored file, in the terms of the plain file.
    /// `None` when its storage doesn't answer ranges.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn plain_range(
        &self,
        storage: &dyn Source,
        library_id: &str,
        source: &str,
        keys: &FileKeys,
        expected: &[Subject],
        range: &RangeDefinition,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<FileStreamResult<AsyncReadPinBox>>> {
        let Some(file) = self
            .open_stored_file(storage, library_id, source, keys, expected, requesting_user)
            .await?
        else {
            return Ok(None);
        };
        let (start, end) = range
            .resolve(file.size())
            .ok_or(crate::Error::RangeNotSatisfiable(file.size()))?;
        let stored = file.stored_range(start, end)?;
        let Some((mut read, _)) = self
            .stored_range_reader(storage, library_id, source, stored, requesting_user)
            .await?
        else {
            return Ok(None);
        };
        read.stream = file.decrypt_range(read.stream, start, end)?;
        read.size = Some(end - start + 1);
        read.accept_range = true;
        read.range = Some(RangeResponse {
            size: Some(file.size()),
            start: Some(start),
            end: Some(end),
        });
        Ok(Some(read))
    }

    /// The plain file of a media of a protected library, whole.
    pub(super) async fn plain_file(
        &self,
        storage: &dyn Source,
        library_id: &str,
        source: &str,
        keys: &FileKeys,
        expected: &[Subject],
        requesting_user: &ConnectedUser,
    ) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
        let read = storage
            .get_file(source, None)
            .await?
            .into_reader(
                Some(library_id),
                None,
                None,
                Some((self.clone(), requesting_user)),
                None,
            )
            .await?;
        decrypt_stream(read, keys, expected).await
    }

    /// Gives a key to the libraries protected before they had one, and to the changes of
    /// protection under way. What they wrote stays readable: the password is kept with it.
    /// A library it fails for is only read, never written, until the next start.
    pub(super) async fn give_library_keys(&self) -> RsResult<()> {
        for library in self.store.get_libraries().await? {
            if let Err(error) = self.give_library_key(&library).await {
                log_error(
                    LogServiceType::Other,
                    format!("Library {} has no key to write with: {error:#}", library.id),
                );
            }
        }
        Ok(())
    }

    async fn give_library_key(&self, library: &ServerLibrary) -> RsResult<()> {
        let job = (self.store.get_library_encryption_job(&library.id).await?)
            .filter(|job| job.blocks_io());
        // A change under way gives the library the key it ends with.
        let stored = match &job {
            Some(job) => job.target_password.as_deref(),
            None => library.password.as_deref(),
        };
        let Some(keys) = stored.map(FileKeys::with_master_key).transpose()?.flatten() else {
            return Ok(());
        };
        let keys = keys.stored()?;
        match job {
            Some(job) => {
                self.store
                    .set_library_encryption_target(&job.id, keys)
                    .await?
            }
            None => {
                self.store
                    .set_library_password(&library.id, Some(keys))
                    .await?
            }
        }
        Ok(())
    }
}

/// Reads to the end of a file, for what it must hold. For tests only.
#[cfg(test)]
async fn read_all(mut stream: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await?;
    Ok(bytes)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tools::encryption::CtrEncryptWriter;
    use tokio::io::AsyncWriteExt;

    /// A file as the first version stored it.
    pub(crate) async fn first_version(password: &str, plain: &[u8]) -> Vec<u8> {
        let mut writer = CtrEncryptWriter::new(Vec::new(), &derive_key(password)).unwrap();
        writer.write_all(plain).await.unwrap();
        writer.shutdown().await.unwrap();
        writer.into_inner()
    }

    fn keys() -> FileKeys {
        FileKeys::generate(Some("old password".to_string())).unwrap()
    }

    #[test]
    fn a_library_keeps_its_key_and_its_former_password() {
        let keys = keys();
        let stored = keys.stored().unwrap();
        let read = FileKeys::parse(&stored).unwrap();
        assert!(read.to_convert());
        assert_eq!(read.recovery_key().unwrap(), keys.recovery_key().unwrap());
        assert_eq!(read.password.as_deref(), Some("old password"));
        assert!(FileKeys::with_master_key(&stored).unwrap().is_none());

        let converted = FileKeys::parse(&read.converted().stored().unwrap()).unwrap();
        assert!(!converted.to_convert());
        assert_eq!(converted.password.as_deref(), Some("old password"));

        // A password alone: readable, never written with.
        let former = FileKeys::parse("old password").unwrap();
        assert!(former.to_convert());
        assert!(former.stored().is_err());
        assert!(former.encrypt(&Subject::media("a"), b"photo").is_err());
        let given = FileKeys::with_master_key("old password").unwrap().unwrap();
        assert_eq!(given.password.as_deref(), Some("old password"));
        // A damaged key is an error, never a password.
        assert!(FileKeys::parse("{\"masterKey\":\"AAAA\"}").is_err());
        assert!(!FileKeys::generate(None).unwrap().to_convert());
    }

    #[test]
    fn an_image_has_one_name_whatever_its_size_and_format() {
        for (path, name) in [
            (".thumbs/media1.webp", "thumbs/media1"),
            (".thumbs/media1.thumb.avif", "thumbs/media1"),
            (".movies/m.ClearLogo.webp", "movies/m.clearlogo"),
            (".movies/m.ClearLogo.small.webp", "movies/m.clearlogo"),
            (".series\\serie1\\1.2.Still.webp", "series/serie1/1.2.still"),
            (".series/serie1/1.2.webp", "series/serie1/1.2"),
            (
                "cache/person-imdb:nm1-Poster.webp",
                "cache/person-imdb:nm1-Poster",
            ),
        ] {
            assert_eq!(image_subject(path).name(), name, "{path}");
        }
    }

    #[tokio::test]
    async fn files_of_both_versions_are_read_whole_and_by_ranges() {
        let keys = keys();
        let media = [Subject::media("media")];
        for size in [0usize, 1, 65_536, 200_000] {
            let plain: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let second = keys.encrypt(&media[0], &plain).unwrap();
            assert_eq!(
                keys.stored_size(&media[0], size as u64).unwrap(),
                second.len() as u64
            );
            for stored in [first_version("old password", &plain).await, second] {
                let stream = StoredStream::open(Box::pin(Cursor::new(stored.clone())))
                    .await
                    .unwrap();
                let (stream, told) = stream
                    .decrypt(&keys, &media, Some(stored.len() as u64))
                    .unwrap();
                assert_eq!(told, Some(size as u64));
                assert_eq!(read_all(stream).await.unwrap(), plain);

                let file = StoredFile::of_bytes(&stored, &keys, &media).unwrap();
                assert_eq!(file.size(), size as u64);
                for (start, end) in [(0, 0), (10, 70_000), (65_535, 65_536), (199_999, 199_999)] {
                    if end >= size as u64 {
                        assert!(file.stored_range(start, end).is_err());
                        continue;
                    }
                    let (from, to) = file.stored_range(start, end).unwrap();
                    let part = stored[from as usize..=to as usize].to_vec();
                    let part = file
                        .decrypt_range(Box::pin(Cursor::new(part)), start, end)
                        .unwrap();
                    assert_eq!(
                        read_all(part).await.unwrap(),
                        plain[start as usize..=end as usize]
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn a_file_of_another_media_or_cut_is_refused() {
        let keys = keys();
        let stored = keys
            .encrypt(&Subject::media("media"), &vec![7; 100_000])
            .unwrap();
        let other = [Subject::media("other")];
        assert!(StoredFile::of_bytes(&stored, &keys, &other).is_err());
        assert!(keys.decrypt(stored.clone(), &other).await.is_err());

        let media = [Subject::media("media")];
        let cut = &stored[..stored.len() - 1000];
        assert!(StoredFile::of_bytes(cut, &keys, &media).is_err());
        assert!(keys.decrypt(cut.to_vec(), &media).await.is_err());
        // Nor with the keys of another library.
        let others = FileKeys::generate(None).unwrap();
        assert!(others.decrypt(stored, &media).await.is_err());
    }
}
