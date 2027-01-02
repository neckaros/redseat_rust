//! The files of the encrypted backups, in the second version of the format: one key for each
//! password a backup had, kept with the backup, and what each file says it is.

use std::collections::HashMap;

use rand::distributions::{Alphanumeric, DistString};
use redseat_crypto::v2::{
    self, BackupKey, MasterKey, ObjectDecryptor, ObjectEncryptor, PasswordSlot, Subject,
    async_io::{ObjectReader, ObjectWriter, read_backup_infos, read_header},
};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use super::{
    ModelController,
    error::{Error, Result},
};
use crate::{
    domain::backup::{Backup, BackupFileInfos},
    error::{RsError, RsResult},
    plugins::sources::AsyncReadPinBox,
};

/// Characters of a password the server makes: 190 bits.
const MADE_PASSWORD_SIZE: usize = 32;

fn crypto_error(error: v2::Error) -> RsError {
    RsError::Error(format!("Backup encryption error: {error}"))
}

/// The password of a backup, `None` when its files are in clear.
fn password_of(backup: &Backup) -> Option<&str> {
    backup.password.as_deref().filter(|p| !p.is_empty())
}

/// The new password of a backup: the one given, or one made by the server for the backup of a
/// library that has none. `None` changes nothing. The one of a server backup is never made
/// here: with the server lost, nobody would have it.
pub(super) fn chosen_password(
    given: Option<String>,
    current: Option<&str>,
    encrypt: bool,
    library: bool,
) -> Result<Option<String>> {
    let given = given.filter(|password| !password.is_empty());
    if given.is_some() || !encrypt || current.is_some_and(|password| !password.is_empty()) {
        return Ok(given);
    }
    if !library {
        return Err(Error::InvalidBackupPassword(
            "the one of a server backup has to be given".to_string(),
        ));
    }
    let made = Alphanumeric.sample_string(&mut rand::rngs::OsRng, MADE_PASSWORD_SIZE);
    Ok(Some(made))
}

/// A file of a backup to write. It starts with what it is.
pub(super) struct BackupObject {
    start: Vec<u8>,
    encryptor: ObjectEncryptor,
}

impl BackupObject {
    pub(super) fn new(id: &str, key: &BackupKey, infos: &BackupFileInfos) -> RsResult<Self> {
        Ok(Self {
            start: v2::backup_start(&serde_json::to_string(infos)?).map_err(crypto_error)?,
            encryptor: ObjectEncryptor::for_backup(id, key).map_err(crypto_error)?,
        })
    }

    /// The size it has stored.
    pub(super) fn stored_size(&self, file_size: u64) -> RsResult<u64> {
        (self.encryptor.header())
            .stored_size(self.start.len() as u64 + file_size)
            .map_err(crypto_error)
    }

    /// Takes the file. It is whole once shut down.
    pub(super) async fn writer<W>(self, storage: W) -> RsResult<ObjectWriter<W>>
    where
        W: AsyncWrite + Unpin,
    {
        let mut writer = ObjectWriter::new(storage, self.encryptor);
        writer.write_all(&self.start).await?;
        Ok(writer)
    }
}

/// The file `id` of a backup, decrypted as it is read: what it says it is
/// ([`BackupFileInfos`], left as it was written: a file is read whatever it says), then the
/// file. One that is another file, changed or cut short ends with an error.
pub(super) async fn read_backup_object(
    mut stored: AsyncReadPinBox,
    id: &str,
    key: &BackupKey,
) -> RsResult<(String, AsyncReadPinBox)> {
    let header = read_header(&mut stored).await.map_err(crypto_error)?;
    let cipher = header
        .cipher(&[Subject::backup(id)], key)
        .map_err(crypto_error)?;
    let mut plain = ObjectReader::new(stored, ObjectDecryptor::new(cipher));
    let infos = read_backup_infos(&mut plain).await.map_err(crypto_error)?;
    Ok((infos, Box::pin(plain)))
}

/// A file of an encrypted backup, found in its storage.
pub(super) struct FoundFile {
    /// Its id, from its header: proved by its content, which doesn't open otherwise.
    pub id: String,
    pub key: BackupKey,
    pub infos: BackupFileInfos,
    /// The file itself.
    pub plain: AsyncReadPinBox,
}

/// What a file of the place of a backup is.
pub(super) enum Found {
    File(Box<FoundFile>),
    /// A file of an encrypted backup no password known opens.
    OtherPassword,
    /// Not a file this version can say anything of.
    Other,
}

/// The keys a password opens, found in the files themselves. Each is opened once, as it takes
/// time.
pub(super) struct FoundKeys {
    password: String,
    keys: tokio::sync::Mutex<HashMap<String, Option<BackupKey>>>,
}

impl FoundKeys {
    pub(super) fn new(password: &str) -> Self {
        Self {
            password: password.to_string(),
            keys: Default::default(),
        }
    }

    /// Those of a backup, also of its former passwords.
    pub(super) async fn of(mc: &ModelController, backup: &Backup) -> RsResult<Self> {
        let keys = Self::new(password_of(backup).unwrap_or_default());
        for key in mc.store.get_backup_keys(&backup.id).await? {
            (keys.keys.lock().await).insert(key.id.clone(), Some(key.open()?));
        }
        Ok(keys)
    }

    pub(super) async fn is_empty(&self) -> bool {
        self.keys.lock().await.is_empty()
    }

    async fn open(&self, id: String, slot: &PasswordSlot) -> RsResult<Option<BackupKey>> {
        let mut keys = self.keys.lock().await;
        if let Some(key) = keys.get(&id) {
            return Ok(key.clone());
        }
        let (password, slot) = (self.password.clone(), slot.clone());
        let opened = tokio::task::spawn_blocking(move || BackupKey::open(&password, &slot)).await?;
        let key = match opened {
            Ok(key) => Some(key),
            // No password opens what its writer damaged, or a slot no reader accepts.
            Err(v2::Error::OutOfMemory) => return Err(crypto_error(v2::Error::OutOfMemory)),
            Err(_) => None,
        };
        keys.insert(id, key.clone());
        Ok(key)
    }

    /// What a stored file is. An error is the one of its storage: the file may be one of the
    /// backup.
    pub(super) async fn read(&self, mut stored: AsyncReadPinBox) -> RsResult<Found> {
        let header = match read_header(&mut stored).await {
            Ok(header) => header,
            Err(error @ v2::Error::Io(_)) => return Err(crypto_error(error)),
            Err(_) => return Ok(Found::Other),
        };
        let subject = header.subject().clone();
        let (Some(id), Some(slot)) = (
            subject.name().strip_prefix("backup/").map(str::to_string),
            header.password(),
        ) else {
            return Ok(Found::Other);
        };
        let Some(key) = self.open(header.key_id().to_string(), slot).await? else {
            return Ok(Found::OtherPassword);
        };
        let Ok(cipher) = header.cipher(&[subject], &key) else {
            return Ok(Found::Other);
        };
        let mut plain = ObjectReader::new(stored, ObjectDecryptor::new(cipher));
        let infos = match read_backup_infos(&mut plain).await {
            Ok(infos) => infos,
            Err(error @ v2::Error::Io(_)) => return Err(crypto_error(error)),
            Err(_) => return Ok(Found::Other),
        };
        let Ok(infos) = serde_json::from_str(&infos) else {
            return Ok(Found::Other);
        };
        Ok(Found::File(Box::new(FoundFile {
            id,
            key,
            infos,
            plain: Box::pin(plain),
        })))
    }
}

/// A key as the database keeps it.
#[derive(Clone)]
pub struct StoredBackupKey {
    /// The id its files name.
    pub id: String,
    pub key: [u8; 32],
    pub slot: Vec<u8>,
}

impl StoredBackupKey {
    fn of(key: &BackupKey) -> Self {
        Self {
            id: backup_key_id(key),
            key: *key.master().as_bytes(),
            slot: key.slot().as_bytes().to_vec(),
        }
    }

    fn open(self) -> RsResult<BackupKey> {
        let slot = PasswordSlot::from_slice(&self.slot).map_err(crypto_error)?;
        Ok(BackupKey::from_parts(
            MasterKey::from_bytes(&self.key),
            slot,
        ))
    }
}

/// How the files of a key name it (`BackupFile::key`).
pub(crate) fn backup_key_id(key: &BackupKey) -> String {
    key.master().id().to_string()
}

impl ModelController {
    /// The key the files of a backup are encrypted with, `None` for a backup in clear. Made
    /// the first time for each password, then the same one for all its files.
    pub(crate) async fn backup_key(&self, backup: &Backup) -> RsResult<Option<BackupKey>> {
        let Some(password) = password_of(backup).map(str::to_string) else {
            return Ok(None);
        };
        if let Some(key) = self.store.get_backup_key(&backup.id, &password).await? {
            return key.open().map(Some);
        }
        let made = {
            let password = password.clone();
            tokio::task::spawn_blocking(move || BackupKey::create(&password)).await?
        };
        let made = made.map_err(|error| match error {
            v2::Error::InvalidFormat(reason) => {
                RsError::from(Error::InvalidBackupPassword(reason.to_string()))
            }
            error => crypto_error(error),
        })?;
        self.store
            .add_backup_key(&backup.id, &password, StoredBackupKey::of(&made))
            .await?
            .open()
            .map(Some)
    }

    /// Keeps the key found in the files of a backup, to read them and add others.
    pub(super) async fn keep_backup_key(
        &self,
        backup_id: &str,
        password: &str,
        key: &BackupKey,
    ) -> RsResult<()> {
        Ok((self.store)
            .add_found_backup_key(backup_id, password, StoredBackupKey::of(key))
            .await?)
    }

    /// The key a file of a backup names, also the one of a former password.
    pub(super) async fn backup_key_named(&self, backup_id: &str, id: &str) -> RsResult<BackupKey> {
        self.store
            .get_backup_key_named(backup_id, id)
            .await?
            .ok_or_else(|| RsError::Error("The key of this backup file is unknown".to_string()))?
            .open()
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, path::Path};

    use redseat_crypto::v2::is_object;
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt;

    use super::*;
    use crate::{
        domain::{
            backup::{BackupFile, BackupFileKind, BackupForAdd, BackupForUpdate},
            library::{LibraryType, ServerLibrary},
            media::{MediaForAdd, MediaForAddExt},
        },
        model::{backups::backup_media_version_key, users::ConnectedUser},
        tools::{
            encryption::{AesTokioEncryptStream, derive_key, random_iv},
            scheduler::{RsSchedulerTask, backup::BackupTask},
        },
    };

    const LIBRARY: &str = "library";
    const ADMIN: ConnectedUser = ConnectedUser::ServerAdmin;

    async fn with_library(root: &Path) -> ModelController {
        let library = ServerLibrary {
            id: LIBRARY.into(),
            name: "Library".into(),
            source: "PathProvider".into(),
            root: Some(root.to_string_lossy().to_string()),
            kind: LibraryType::Photos,
            ..Default::default()
        };
        let mc = ModelController::for_tests(LIBRARY).await;
        mc.store.add_library(library.clone()).await.unwrap();
        mc.cache_update_library(library).await;
        mc
    }

    fn request(path: &Path, library: bool, password: Option<&str>, encrypt: bool) -> BackupForAdd {
        serde_json::from_value(serde_json::json!({
            "name": "Backup", "source": "PathProvider", "path": path, "password": password,
            "library": library.then_some(LIBRARY), "encrypt": encrypt,
        }))
        .unwrap()
    }

    /// A media nothing is done of after it is added: the database stays the same.
    async fn add_media(mc: &ModelController, root: &Path, name: &str, plain: &[u8]) -> String {
        std::fs::write(root.join(name), plain).unwrap();
        let media = MediaForAdd {
            name: name.to_string(),
            source: Some(name.to_string()),
            mimetype: "application/octet-stream".to_string(),
            size: Some(plain.len() as u64),
            md5: Some(format!("{:x}", Sha256::digest(plain))),
            ..Default::default()
        };
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        store
            .add_media(media.into_insert_with_id("media".to_string()))
            .await
            .unwrap();
        "media".to_string()
    }

    /// A media sent by a server of the first version.
    async fn sent_before(mc: &ModelController, backup: &Backup, media: &str, plain: &[u8]) {
        let iv = random_iv().unwrap();
        let key = derive_key(backup.password.as_ref().unwrap());
        let infos = Some("{}".to_string());
        let mut writer =
            AesTokioEncryptStream::new(Vec::new(), &key, &iv, None, None, infos).unwrap();
        writer.write_encrypted(plain).await.unwrap();
        let stored = writer.finish().await.unwrap();
        std::fs::create_dir_all(&backup.path).unwrap();
        std::fs::write(Path::new(&backup.path).join("former"), stored).unwrap();
        let md5 = format!("{:x}", Sha256::digest(plain));
        let sent = serde_json::from_value(serde_json::json!({
            "backup": backup.id, "library": LIBRARY, "file": media, "id": "former",
            "path": "former", "hash": "", "size": plain.len(), "modified": 0, "added": 0,
            "sourcehash": backup_media_version_key(Some(md5), "former"), "iv": hex::encode(iv),
        }))
        .unwrap();
        mc.store.add_backup_file(sent).await.unwrap();
    }

    async fn run(mc: &ModelController, backup: &Backup) -> Vec<BackupFile> {
        let task = BackupTask {
            specific_backup: Some(backup.id.clone()),
        };
        task.execute(mc.clone()).await.unwrap();
        mc.get_backup_backup_files(&backup.id).await.unwrap()
    }

    async fn read(mc: &ModelController, file: &BackupFile) -> RsResult<Vec<u8>> {
        let mut read = mc
            .get_backup_file_reader(&file.id, &ADMIN)
            .await?
            .into_reader(
                file.library.as_deref(),
                None,
                None,
                Some((mc.clone(), &ADMIN)),
                None,
            )
            .await?;
        let mut plain = Vec::new();
        read.stream.read_to_end(&mut plain).await?;
        Ok(plain)
    }

    /// A file as it is stored, opened with nothing but the password.
    async fn restored(path: &Path, id: &str, password: &str) -> (BackupFileInfos, Vec<u8>) {
        let stored = std::fs::read(path).unwrap();
        let header = read_header(&mut stored.as_slice()).await.unwrap();
        let key = BackupKey::open(password, header.password().unwrap()).unwrap();
        let stored: AsyncReadPinBox = Box::pin(std::io::Cursor::new(stored));
        let (infos, mut file) = read_backup_object(stored, id, &key).await.unwrap();
        let mut plain = Vec::new();
        file.read_to_end(&mut plain).await.unwrap();
        (serde_json::from_str(&infos).unwrap(), plain)
    }

    #[tokio::test]
    async fn a_backup_is_encrypted_with_a_password_made_here_and_says_what_its_files_are() {
        let (root, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mc = with_library(root.path()).await;
        let plain: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let media = add_media(&mc, root.path(), "photo.bin", &plain).await;
        let request = request(folder.path(), true, None, true);
        let backup = mc.add_backup(request, &ADMIN).await.unwrap();
        let password = backup.password.clone().unwrap();
        assert_eq!(password.len(), MADE_PASSWORD_SIZE);

        let files = run(&mc, &backup).await;
        assert_eq!(files.len(), 2);
        for file in &files {
            let path = folder.path().join(&file.path);
            let (infos, content) = restored(&path, &file.id, &password).await;
            assert_eq!(content, read(&mc, file).await.unwrap());
            assert_eq!(content.len() as u64, file.size);
            // All the list has of it, to make it again.
            assert_eq!(
                (
                    &infos.backup,
                    &infos.library,
                    &infos.file,
                    &infos.sourcehash
                ),
                (&file.backup, &file.library, &file.file, &file.sourcehash)
            );
            assert_eq!(
                (infos.modified, infos.size),
                (file.modified, Some(file.size))
            );
            assert!(infos.added > 0 && infos.added <= file.added);
            if file.file == "db" {
                assert_eq!(infos.kind, BackupFileKind::Library);
                assert!(infos.media.is_none());
            } else {
                assert_eq!((infos.kind, &file.file), (BackupFileKind::Media, &media));
                assert_eq!(infos.media.unwrap().name, "photo.bin");
                assert!(content == plain);
            }
        }
        // Nothing changed: nothing is sent.
        assert_eq!(run(&mc, &backup).await, files);

        // Another file under its name is refused, and one cut short.
        let (first, second) = (&files[0], &files[1]);
        let path = |file: &BackupFile| folder.path().join(&file.path);
        let stored = std::fs::read(path(first)).unwrap();
        std::fs::copy(path(second), path(first)).unwrap();
        assert!(read(&mc, first).await.is_err());
        std::fs::write(path(first), &stored[..stored.len() - 1]).unwrap();
        assert!(read(&mc, first).await.is_err());
    }

    #[tokio::test]
    async fn the_files_of_the_first_version_are_sent_again() {
        let (root, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mc = with_library(root.path()).await;
        let request = request(folder.path(), true, Some("typed"), false);
        let backup = mc.add_backup(request, &ADMIN).await.unwrap();
        let media = add_media(&mc, root.path(), "photo.bin", b"photo").await;
        sent_before(&mc, &backup, &media, b"photo").await;
        let former = (mc.get_backup_backup_files(&backup.id).await.unwrap()).remove(0);
        assert_eq!(read(&mc, &former).await.unwrap(), b"photo");

        let files = run(&mc, &backup).await;
        assert!(!folder.path().join("former").exists());
        let names: HashSet<&str> = files.iter().map(|file| file.file.as_str()).collect();
        assert_eq!(names, HashSet::from([media.as_str(), "db"]));
        for file in &files {
            let stored = std::fs::read(folder.path().join(&file.path)).unwrap();
            assert!(is_object(&stored) && file.key.is_some() && file.iv.is_none());
        }
        assert_eq!(files.len(), 2);
    }

    /// The medias sent again after the package may be stored with a key the library got since.
    #[tokio::test]
    async fn the_package_has_what_changed_while_medias_were_sent_again() {
        let (root, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mc = with_library(root.path()).await;
        let request = request(folder.path(), true, Some("typed"), false);
        let backup = mc.add_backup(request, &ADMIN).await.unwrap();
        let media = add_media(&mc, root.path(), "photo.bin", b"photo").await;
        sent_before(&mc, &backup, &media, b"photo").await;
        // Changes the library once its first package is sent.
        (mc.store.server_connection())
            .call(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER changed AFTER INSERT ON Backups_Files WHEN NEW.file = 'db'
                     BEGIN UPDATE Libraries SET name = 'Changed'; END;",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let files = run(&mc, &backup).await;
        let packages: Vec<_> = files.iter().filter(|file| file.file == "db").collect();
        assert_eq!(packages.len(), 2);
        let package = read(&mc, packages[0]).await.unwrap();
        let name = b"\"name\":\"Changed\"";
        assert!(package.windows(name.len()).any(|part| part == name));
    }

    /// The package it has opens the former files: they stay until the next one is saved.
    #[tokio::test]
    async fn a_run_that_stops_before_the_package_removes_nothing() {
        let (root, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mc = with_library(root.path()).await;
        let request = request(folder.path(), true, Some("typed"), false);
        let backup = mc.add_backup(request, &ADMIN).await.unwrap();
        let media = add_media(&mc, root.path(), "photo.bin", b"changed").await;
        sent_before(&mc, &backup, &media, b"photo").await;
        let database = mc.store.server_connection();
        let change = async |query: &'static str| {
            database
                .call(move |conn| Ok(conn.execute_batch(query)?))
                .await
                .unwrap()
        };
        change(
            "CREATE TRIGGER fails BEFORE INSERT ON Backups_Files WHEN NEW.file = 'db'
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .await;
        let task = BackupTask {
            specific_backup: Some(backup.id.clone()),
        };
        assert!(task.execute(mc.clone()).await.is_err());
        assert!(folder.path().join("former").exists());
        assert_eq!(
            mc.get_backup_backup_files(&backup.id).await.unwrap().len(),
            2
        );

        change("DROP TRIGGER fails;").await;
        assert_eq!(run(&mc, &backup).await.len(), 2);
        assert!(!folder.path().join("former").exists());
    }

    /// The files sent with a former password are read until they are sent with the new one.
    #[tokio::test]
    async fn a_new_password_has_its_own_key() {
        let (root, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mc = with_library(root.path()).await;
        let media = add_media(&mc, root.path(), "photo.bin", b"photo").await;
        // In clear, then with a password made here, then with one given.
        let in_clear = request(folder.path(), true, None, false);
        let mut backup = mc.add_backup(in_clear, &ADMIN).await.unwrap();
        assert_eq!(backup.password, None);
        let mut files = run(&mc, &backup).await;
        assert!(files.iter().all(|file| file.key.is_none()));
        for update in [
            BackupForUpdate {
                encrypt: true,
                ..Default::default()
            },
            BackupForUpdate {
                password: Some("given".to_string()),
                // The password it has, or the one given, is kept.
                encrypt: true,
                ..Default::default()
            },
        ] {
            let before = backup.password.clone();
            backup = (mc.update_backup(&backup.id, update.clone(), &ADMIN))
                .await
                .unwrap();
            assert_ne!(backup.password, before);
            for file in &files {
                let content = read(&mc, file).await.unwrap();
                assert!(file.file != media || content == b"photo");
            }
            let sent = run(&mc, &backup).await;
            let key = mc.backup_key(&backup).await.unwrap().unwrap();
            let current = sent
                .iter()
                .filter(|file| file.key == Some(backup_key_id(&key)))
                .map(|file| file.file.as_str());
            assert_eq!(current.collect::<HashSet<_>>().len(), 2);
            // Nothing is left of what was in clear or had the former password.
            assert_eq!(sent.len(), 2);
            files = sent;
        }
        let encrypt = BackupForUpdate {
            encrypt: true,
            password: Some(String::new()),
            ..Default::default()
        };
        let kept = (mc.update_backup(&backup.id, encrypt, &ADMIN))
            .await
            .unwrap();
        assert_eq!(kept.password.as_deref(), Some("given"));

        // The password it had before, with its former key: the latest files have another.
        let former = BackupForUpdate {
            password: Some("before".to_string()),
            ..Default::default()
        };
        let given = BackupForUpdate {
            password: Some("given".to_string()),
            ..Default::default()
        };
        let keys = files.iter().map(|file| file.key.clone());
        let keys: HashSet<_> = keys.collect();
        for update in [former, given] {
            backup = (mc.update_backup(&backup.id, update, &ADMIN))
                .await
                .unwrap();
            files = run(&mc, &backup).await;
            assert_eq!(files.len(), 2);
        }
        assert_eq!(
            files
                .iter()
                .map(|file| file.key.clone())
                .collect::<HashSet<_>>(),
            keys
        );

        mc.remove_backup(&backup.id, &ADMIN).await.unwrap();
        let key = mc.store.get_backup_key(&backup.id, "given").await.unwrap();
        assert!(key.is_none());
    }

    #[tokio::test]
    async fn the_password_of_a_server_backup_is_given() {
        let (root, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mc = with_library(root.path()).await;
        for password in [None, Some(""), Some(&*"a".repeat(2000))] {
            let request = request(folder.path(), false, password, true);
            assert!(mc.add_backup(request, &ADMIN).await.is_err());
        }
        assert!(mc.get_backups(&ADMIN).await.unwrap().is_empty());

        let request = request(folder.path(), false, Some("kept elsewhere"), true);
        let backup = mc.add_backup(request, &ADMIN).await.unwrap();
        let content = folder.path().join("content");
        std::fs::write(&content, b"content").unwrap();
        for (file, kind) in [
            ("db", BackupFileKind::Database),
            ("config", BackupFileKind::Config),
        ] {
            let sent = mc
                .upload_backup_path(&backup.id, file, content.clone(), file.into(), None)
                .await
                .unwrap();
            let path = folder.path().join(&sent.path);
            let (infos, plain) = restored(&path, &sent.id, "kept elsewhere").await;
            assert_eq!((infos.kind, infos.library), (kind, None));
            assert_eq!(plain, b"content");
        }
    }
}
