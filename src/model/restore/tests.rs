use std::{
    io::Cursor,
    path::{Path, PathBuf},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use redseat_crypto::v2::{Subject, is_object};
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tower::ServiceExt;

use super::*;
use crate::{
    domain::library::{LibraryRole, LibraryType, ServerLibrary},
    model::{
        library_crypt::{FileKeys, RestoredKeys, RestoredStream, tests::first_version},
        store::{SqliteStore, sql::DATABASE_VERSION},
        users::ServerUser,
    },
    plugins::sources::test_remote::TestRemote,
    routes,
    server::get_server_file_path_array,
    tools::scheduler::{RsSchedulerTask, backup::BackupTask},
};

const ADMIN: ConnectedUser = ConnectedUser::ServerAdmin;
const MAIN: &str = "main-backup";
const PASSWORD: &str = "the one password";
const LIBRARY_PASSWORD: &str = "made by the server";

/// A server with a library, its folder, and the places of their backups.
struct Saved {
    mc: ModelController,
    /// Of this test only: its database is a file once restored.
    library: String,
    files: TempDir,
    main: TempDir,
    backup: TempDir,
}

fn backup(id: &str, library: Option<&str>, password: &str, folder: &Path) -> Backup {
    Backup {
        id: id.into(),
        source: "PathProvider".into(),
        library: library.map(str::to_string),
        path: folder.to_string_lossy().to_string(),
        password: Some(password.into()),
        schedule: Some("0 3 * * *".into()),
        ..serde_json::from_value(serde_json::json!({
            "id": "", "name": "", "source": "", "path": "", "size": 0,
            "maxVersions": 2, "maxDatabaseVersions": 3
        }))
        .unwrap()
    }
}

async fn run_backup(mc: &ModelController, id: &str) {
    let task = BackupTask {
        specific_backup: Some(id.to_string()),
    };
    task.execute(mc.clone()).await.unwrap();
    assert!((mc.store.get_backup(id).await.unwrap()).is_some());
}

async fn database_file(library: &str) -> PathBuf {
    (get_server_file_path_array(vec!["dbs", &format!("db-{library}.db")]).await).unwrap()
}

impl Saved {
    async fn new(library: &str, source: &str) -> Self {
        let _ = std::fs::remove_file(database_file(library).await);
        let mc = ModelController::for_tests(library).await;
        let [files, main, place] = std::array::from_fn(|_| tempfile::tempdir().unwrap());
        let keys = FileKeys::generate(None).unwrap();
        let item = ServerLibrary {
            id: library.into(),
            name: "Photos".into(),
            source: source.into(),
            root: Some(files.path().to_string_lossy().to_string()),
            kind: LibraryType::Photos,
            password: Some(keys.stored().unwrap()),
            ..Default::default()
        };
        mc.store.add_library(item.clone()).await.unwrap();
        mc.cache_update_library(item).await;
        for backup in [
            backup(MAIN, None, PASSWORD, main.path()),
            backup(
                &format!("backup-{library}"),
                Some(library),
                LIBRARY_PASSWORD,
                place.path(),
            ),
        ] {
            mc.store.add_backup(backup).await.unwrap();
        }
        Self {
            mc,
            library: library.into(),
            files,
            main,
            backup: place,
        }
    }

    async fn add(&self, name: &str, plain: &[u8]) -> String {
        let content = Cursor::new(plain.to_vec());
        (self.mc)
            .add_library_file(&self.library, name, None, content, &ADMIN)
            .await
            .unwrap()
            .id
    }

    /// Gives the library these keys, or none. The files it has stay as they are.
    async fn protect(&self, keys: Option<&FileKeys>) {
        let (store, id) = (&self.mc.store, &self.library);
        (store.set_library_password(id, stored_keys(keys)).await).unwrap();
        let library = store.get_library(id).await.unwrap().unwrap();
        self.mc.cache_update_library(library).await;
    }

    async fn keys(&self, mc: &ModelController) -> Option<String> {
        let library = mc.store.get_library(&self.library).await.unwrap();
        library.unwrap().password
    }

    async fn back_up_library(&self) {
        run_backup(&self.mc, &format!("backup-{}", self.library)).await;
    }

    /// The backup of the server, whose identity isn't the one of the tests.
    async fn back_up_server(&self) {
        let snapshot = self.mc.create_database_snapshot(None).await.unwrap();
        let config = self.main.path().with_extension("config");
        std::fs::write(
            &config,
            r#"{"id":"saved-id","token":"saved-token","port":1}"#,
        )
        .unwrap();
        for (file, path) in [("db", snapshot.path()), ("config", &config)] {
            (self.mc)
                .upload_backup_path(MAIN, file, path.to_path_buf(), file.to_string(), None)
                .await
                .unwrap();
        }
        std::fs::remove_file(config).unwrap();
    }

    async fn source(&self, mc: &ModelController, media: &str) -> String {
        let store = mc.store.get_library_store(&self.library).unwrap();
        (store.get_media_source(media).await.unwrap())
            .unwrap()
            .source
    }

    async fn path(&self, mc: &ModelController, media: &str) -> PathBuf {
        self.files.path().join(self.source(mc, media).await)
    }

    fn request(&self) -> BackupRestoreRequest {
        request(self.main.path(), PASSWORD)
    }

    /// Where the library's backup stored a file of a media.
    async fn stored(&self, mc: &ModelController, media: &str) -> PathBuf {
        let files = (mc.store.get_library_backup_files(&self.library).await).unwrap();
        let file = files.into_iter().find(|file| file.file == media).unwrap();
        self.backup.path().join(file.path)
    }
}

fn stored_keys(keys: Option<&FileKeys>) -> Option<String> {
    keys.map(|keys| keys.stored().unwrap())
}

fn request(place: &Path, password: &str) -> BackupRestoreRequest {
    BackupRestoreRequest {
        source: "PathProvider".into(),
        plugin: None,
        credentials: None,
        path: place.to_string_lossy().to_string(),
        password: password.into(),
        copy: false,
    }
}

fn config() -> ServerConfig {
    serde_json::from_str(r#"{"id":"new-id","token":"new-token","port":2}"#).unwrap()
}

/// A server just installed.
async fn new_server() -> ModelController {
    ModelController::for_tests("unused").await
}

async fn restore_place(
    mc: &ModelController,
    request: BackupRestoreRequest,
    folder: &Path,
) -> RsResult<RestorePhase> {
    mc.restores.start(&None).unwrap();
    let result = mc.restore_place(request, &ADMIN, folder, config()).await;
    let phase = result.as_ref().ok().copied();
    mc.restores.change(&None, |status| {
        status.phase = phase.unwrap_or(RestorePhase::Failed);
    });
    result
}

fn failure(result: RsResult<RestorePhase>) -> RestoreFailure {
    match result {
        Err(RsError::Model(Error::RestoreFailed(failure, _))) => failure,
        other => panic!("{other:?}"),
    }
}

/// The server as it starts again in `folder`.
async fn restarted(folder: &Path) -> ModelController {
    assert!(apply_staged_server(folder).unwrap());
    assert!(!apply_staged_server(folder).unwrap());
    let store = SqliteStore::open_server(&folder.join("dbs").join("database.db")).await;
    let mc = ModelController::for_tests_on(store).await;
    mc.cache_update_all_libraries().await.unwrap();
    mc.start_restores().await.unwrap();
    mc
}

/// Restores a library, and says how it ended.
async fn restore(mc: &ModelController, library: &str) -> RestoreStatus {
    mc.restore_library(library, &ADMIN).await.unwrap();
    ended(mc, library).await
}

async fn ended(mc: &ModelController, library: &str) -> RestoreStatus {
    for _ in 0..600 {
        let statuses = mc.restore_statuses(&ADMIN).unwrap();
        let status = (statuses.into_iter())
            .find(|status| status.library.as_deref() == Some(library))
            .unwrap();
        if !status.phase.is_running() {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the restore doesn't end");
}

async fn read(mc: &ModelController, library: &str, media: &str) -> Vec<u8> {
    let mut read = mc
        .library_file(library, media, None, Default::default(), &ADMIN)
        .await
        .unwrap()
        .into_reader(Some(library), None, None, Some((mc.clone(), &ADMIN)), None)
        .await
        .unwrap();
    let mut bytes = Vec::new();
    read.stream.read_to_end(&mut bytes).await.unwrap();
    bytes
}

fn counts(status: &RestoreStatus) -> (RestorePhase, u64, u64, u64) {
    (status.phase, status.restored, status.missing, status.failed)
}

#[tokio::test]
async fn a_lost_server_is_restored_from_the_password_of_its_backup() {
    let saved = Saved::new("restored-server", "PathProvider").await;
    let (library, mc) = (&saved.library, &saved.mc);
    let large: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let (kept, lost) = (
        saved.add("kept", b"kept").await,
        saved.add("lost", &large).await,
    );
    saved.back_up_library().await;
    saved.back_up_server().await;
    // The list of files the server saved doesn't have it.
    let newer = saved.add("newer", b"newer").await;
    saved.back_up_library().await;
    let here = saved.path(mc, &kept).await;
    std::fs::write(&here, b"as it is").unwrap();
    for media in [&lost, &newer] {
        std::fs::remove_file(saved.path(mc, media).await).unwrap();
    }

    let server = tempfile::tempdir().unwrap();
    std::fs::create_dir(server.path().join("dbs")).unwrap();
    std::fs::write(server.path().join("dbs").join("database.db"), b"former").unwrap();
    std::fs::write(server.path().join("config.json"), b"former").unwrap();
    std::fs::write(server.path().join("direct_https.json"), b"former").unwrap();
    let result = restore_place(&new_server().await, saved.request(), server.path()).await;
    assert_eq!(result.unwrap(), RestorePhase::Restarting);
    // Nothing of the server changed before it starts again.
    let read_file = |name: &str| std::fs::read(server.path().join(name)).unwrap();
    assert_eq!(read_file("config.json"), b"former");
    assert_eq!(read_file("dbs/database.db"), b"former");

    let mc = restarted(server.path()).await;
    assert_eq!(read_file("before-restore-config.json"), b"former");
    assert_eq!(read_file("dbs/before-restore-database.db"), b"former");
    assert!(!server.path().join("direct_https.json").exists());
    let config: ServerConfig = serde_json::from_slice(&read_file("config.json")).unwrap();
    assert_eq!(config.id.as_deref(), Some("saved-id"));
    assert_eq!(config.token.as_deref(), Some("saved-token"));
    assert_eq!(config.port, Some(2));
    // The sign-ins and passwords of the other backups are there, as they were.
    let backups = mc.store.get_backups().await.unwrap();
    assert_eq!(backups.len(), 2);
    assert!(backups.iter().all(|backup| backup.schedule.is_some()));

    assert!(mc.restores.is_waiting(library));
    assert!(mc.store.get_library_store_optional(library).is_none());
    // Its backup never takes the files it is to give back for deleted ones.
    run_backup(&mc, &format!("backup-{library}")).await;

    let status = restore(&mc, library).await;
    assert_eq!(counts(&status), (RestorePhase::Done, 2, 0, 0), "{status:?}");
    assert!(!mc.restores.is_waiting(library));
    assert!(mc.store.get_library_restores().await.unwrap().is_empty());
    assert_eq!(read(&mc, library, &lost).await, large);
    assert_eq!(read(&mc, library, &newer).await, b"newer");
    assert_eq!(std::fs::read(&here).unwrap(), b"as it is");
    // Stored with the key of the library.
    let stored = std::fs::read(saved.path(&mc, &lost).await).unwrap();
    assert!(is_object(&stored));

    // Its backup goes on: nothing is sent again.
    let files = async || (mc.store.get_library_backup_files(library).await.unwrap()).len();
    let before = files().await;
    run_backup(&mc, &format!("backup-{library}")).await;
    let medias = (mc.store.get_library_backup_files(library).await.unwrap())
        .into_iter()
        .filter(|file| [&kept, &lost, &newer].contains(&&file.file))
        .count();
    assert_eq!(medias, 3);
    assert!(files().await <= before + 1);
}

#[tokio::test]
async fn a_server_is_only_restored_with_its_password_on_a_new_server() {
    let saved = Saved::new("restored-refused", "PathProvider").await;
    let server = tempfile::tempdir().unwrap();
    let mc = new_server().await;
    let try_with = async |mc: &ModelController, request| {
        failure(restore_place(mc, request, server.path()).await)
    };
    let nothing = RestoreFailure::NothingFound;
    assert_eq!(try_with(&mc, saved.request()).await, nothing);
    let gone = saved.main.path().join("gone");
    assert_eq!(try_with(&mc, request(&gone, PASSWORD)).await, nothing);
    std::fs::write(saved.main.path().join("other"), b"another file").unwrap();
    assert_eq!(try_with(&mc, saved.request()).await, nothing);

    saved.back_up_server().await;
    let wrong = request(saved.main.path(), "another password");
    assert_eq!(try_with(&mc, wrong).await, RestoreFailure::WrongPassword);
    // The server itself has a library.
    assert_eq!(
        try_with(&saved.mc, saved.request()).await,
        RestoreFailure::AlreadyThere
    );
    assert!(!apply_staged_server(server.path()).unwrap());

    let result = mc
        .restore_backup(request(saved.main.path(), ""), &ADMIN)
        .await;
    assert!(matches!(
        result,
        Err(RsError::Model(Error::RestoreRefused(_)))
    ));
    let anyone = ConnectedUser::Anonymous;
    assert!(mc.restore_backup(saved.request(), &anyone).await.is_err());
    assert!(mc.restore_library("library", &anyone).await.is_err());
    assert!(mc.restore_statuses(&anyone).is_err());
}

#[tokio::test]
async fn a_server_of_a_newer_version_is_not_restored() {
    let saved = Saved::new("restored-newer", "PathProvider").await;
    (saved.mc.store.server_connection())
        .call(|conn| {
            conn.pragma_update(None, "user_version", DATABASE_VERSION + 1)?;
            Ok(())
        })
        .await
        .unwrap();
    saved.back_up_server().await;
    let server = tempfile::tempdir().unwrap();
    let result = restore_place(&new_server().await, saved.request(), server.path()).await;
    assert_eq!(failure(result), RestoreFailure::NewerServer);
    assert!(!apply_staged_server(server.path()).unwrap());
}

/// The newest database is the one restored, and a file cut short is passed.
#[tokio::test]
async fn a_server_comes_back_as_its_last_backup_has_it() {
    let saved = Saved::new("restored-last", "PathProvider").await;
    saved.back_up_server().await;
    let former = std::fs::read_dir(saved.main.path()).unwrap().next();
    let former = former.unwrap().unwrap().path();
    saved.add("added", b"added").await;
    let update = crate::domain::backup::BackupForUpdate {
        name: Some("renamed".into()),
        ..Default::default()
    };
    saved.mc.store.update_backup(MAIN, update).await.unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    saved.back_up_server().await;
    let bytes = std::fs::read(former).unwrap();
    std::fs::write(saved.main.path().join("cut"), &bytes[..bytes.len() / 2]).unwrap();
    std::fs::write(saved.main.path().join("start"), &bytes[..40]).unwrap();

    let server = tempfile::tempdir().unwrap();
    let user = ServerUser {
        id: "new-admin".into(),
        name: "Admin".into(),
        role: UserRole::Admin,
        preferences: Default::default(),
        libraries: vec![],
    };
    let mc = new_server().await;
    mc.restores.start(&None).unwrap();
    let request = BackupRestoreRequest {
        copy: true,
        ..saved.request()
    };
    let user = ConnectedUser::Server(user);
    mc.restore_place(request, &user, server.path(), config())
        .await
        .unwrap();
    std::fs::write(server.path().join("config.json"), b"its own").unwrap();
    let mc = restarted(server.path()).await;
    let config = std::fs::read(server.path().join("config.json")).unwrap();
    assert_eq!(config, b"its own");
    let backups = mc.store.get_backups().await.unwrap();
    assert!(backups.iter().any(|backup| backup.name == "renamed"));
    // The server saved still makes them.
    assert!(backups.iter().all(|backup| backup.schedule.is_none()));
    let admin = mc.store.get_user("new-admin").await.unwrap();
    assert_eq!(admin.role, UserRole::Admin);
}

#[test]
fn a_restored_server_takes_its_place_though_it_was_stopped_midway() {
    let server = tempfile::tempdir().unwrap();
    let path = |name: &str| server.path().join(name);
    for folder in ["dbs", "restored"] {
        std::fs::create_dir(path(folder)).unwrap();
    }
    // Stopped once the database was in its place.
    std::fs::write(path("dbs/database.db"), b"restored").unwrap();
    std::fs::write(path("dbs/before-restore-database.db"), b"former").unwrap();
    std::fs::write(path("config.json"), b"former").unwrap();
    std::fs::write(path("restored/config.json"), b"restored").unwrap();
    assert!(apply_staged_server(server.path()).unwrap());
    for (name, content) in [
        ("dbs/database.db", "restored"),
        ("dbs/before-restore-database.db", "former"),
        ("config.json", "restored"),
        ("before-restore-config.json", "former"),
    ] {
        assert_eq!(std::fs::read_to_string(path(name)).unwrap(), content);
    }
    // One that can't take the place of the former leaves it.
    std::fs::create_dir_all(path("restored/database.db")).unwrap();
    std::fs::write(path("dbs/database.db-journal"), b"journal").unwrap();
    std::fs::remove_file(path("dbs/before-restore-database.db")).unwrap();
    std::fs::create_dir_all(path("dbs/before-restore-database.db/full")).unwrap();
    assert!(apply_staged_server(server.path()).is_err());
    assert_eq!(std::fs::read(path("dbs/database.db")).unwrap(), b"restored");
    assert!(path("dbs/database.db-journal").exists());
    std::fs::remove_dir_all(path("restored")).unwrap();
    // One that wasn't ready is nothing.
    std::fs::create_dir(path("restored.partial")).unwrap();
    std::fs::write(path("restored.partial/database.db"), b"partial").unwrap();
    assert!(!apply_staged_server(server.path()).unwrap());
}

#[tokio::test]
async fn a_library_is_restored_alone_from_its_backup() {
    let saved = Saved::new("restored-alone", "PathProvider").await;
    let library = &saved.library;
    let media = saved.add("photo", b"photo").await;
    saved.back_up_library().await;
    std::fs::remove_file(saved.path(&saved.mc, &media).await).unwrap();

    let mc = new_server().await;
    let server = tempfile::tempdir().unwrap();
    let place = request(saved.backup.path(), LIBRARY_PASSWORD);
    let result = restore_place(&mc, place.clone(), server.path()).await;
    assert_eq!(result.unwrap(), RestorePhase::Done);
    assert!(mc.restores.is_waiting(library));
    let restored = mc.store.get_library(library).await.unwrap().unwrap();
    assert_eq!(restored.name, "Photos");
    let backup = (mc.store.get_backups().await.unwrap()).remove(0);
    assert_eq!(backup.id, format!("backup-{library}"));
    assert_eq!(backup.library.as_deref(), Some(library.as_str()));
    assert_eq!(backup.password.as_deref(), Some(LIBRARY_PASSWORD));
    // Never taken as it is: it has no database.
    assert!(mc.stop_library_restore(library, &ADMIN).await.is_err());
    assert!(mc.restores.is_waiting(library));

    let status = restore(&mc, library).await;
    assert_eq!(counts(&status), (RestorePhase::Done, 1, 0, 0), "{status:?}");
    assert_eq!(read(&mc, library, &media).await, b"photo");
    let result = restore_place(&mc, place, server.path()).await;
    assert_eq!(failure(result), RestoreFailure::AlreadyThere);
}

#[tokio::test]
async fn a_restore_goes_on_with_what_it_could_not_do() {
    let saved = Saved::new("restored-again", "PathProvider").await;
    let (library, mc) = (&saved.library, &saved.mc);
    let mut medias = Vec::new();
    for name in ["first", "nowhere", "damaged"] {
        medias.push(saved.add(name, name.as_bytes()).await);
    }
    saved.back_up_library().await;
    for media in &medias {
        std::fs::remove_file(saved.path(mc, media).await).unwrap();
    }
    std::fs::remove_file(saved.stored(mc, &medias[1]).await).unwrap();
    let damaged = saved.stored(mc, &medias[2]).await;
    let whole = std::fs::read(&damaged).unwrap();
    std::fs::write(&damaged, &whole[..whole.len() - 1]).unwrap();

    // Also a library in use.
    let status = restore(mc, library).await;
    assert_eq!(
        counts(&status),
        (RestorePhase::Failed, 1, 1, 1),
        "{status:?}"
    );
    assert_eq!(status.failure, Some(RestoreFailure::Files));
    assert!(mc.restores.is_waiting(library));
    // Its keys may still be those of the backup.
    let change = mc.request_library_encryption_change(library, false, &ADMIN);
    assert!(matches!(change.await, Err(Error::RestoreInProgress)));
    let left = std::fs::read_dir(saved.path(mc, &medias[2]).await.parent().unwrap());
    assert!(!(left.unwrap()).any(|file| {
        let name = file.unwrap().file_name();
        name.to_string_lossy().ends_with(".restoring")
    }));

    std::fs::write(&damaged, &whole).unwrap();
    let status = restore(mc, library).await;
    assert_eq!(counts(&status), (RestorePhase::Done, 1, 1, 0), "{status:?}");
    assert_eq!(read(mc, library, &medias[2]).await, b"damaged");
    assert!(!mc.restores.is_waiting(library));
}

#[tokio::test]
async fn a_restore_stopped_goes_on_when_it_is_asked() {
    let saved = Saved::new("restored-stopped", "PathProvider").await;
    let (library, mc) = (&saved.library, &saved.mc);
    let media = saved.add("photo", b"photo").await;
    saved.back_up_library().await;
    std::fs::remove_file(saved.path(mc, &media).await).unwrap();

    mc.restore_library(library, &ADMIN).await.unwrap();
    let again = mc.restore_library(library, &ADMIN).await;
    assert!(matches!(
        again,
        Err(RsError::Model(Error::RestoreInProgress))
    ));
    mc.stop_library_restore(library, &ADMIN).await.unwrap();
    let status = ended(mc, library).await;
    assert_eq!(counts(&status), (RestorePhase::Stopped, 0, 0, 0));
    let restores = mc.store.get_library_restores().await.unwrap();
    assert!(!restores[0].started);
    assert!(mc.restores.is_waiting(library));

    let status = restore(mc, library).await;
    assert_eq!(counts(&status), (RestorePhase::Done, 1, 0, 0));
    assert_eq!(read(mc, library, &media).await, b"photo");

    // Stopped, then taken as it is.
    std::fs::remove_file(saved.path(mc, &media).await).unwrap();
    let stop = async || {
        mc.restore_library(library, &ADMIN).await.unwrap();
        mc.stop_library_restore(library, &ADMIN).await.unwrap();
        assert_eq!(ended(mc, library).await.phase, RestorePhase::Stopped);
    };
    stop().await;
    mc.stop_library_restore(library, &ADMIN).await.unwrap();
    assert!(!mc.restores.is_waiting(library));
    assert!(mc.store.get_library_restores().await.unwrap().is_empty());

    // Removed while it waits.
    stop().await;
    mc.remove_library(library, &ADMIN).await.unwrap();
    assert!(!mc.restores.is_waiting(library));
    assert!(mc.store.get_library_restores().await.unwrap().is_empty());
}

/// A storage that names its files itself.
#[tokio::test]
async fn the_files_of_another_storage_come_back_to_it() {
    let saved = Saved::new("restored-remote", TestRemote::NAME).await;
    let (library, mc) = (&saved.library, &saved.mc);
    let media = saved.add("photo", b"photo").await;
    saved.back_up_library().await;
    let former = saved.path(mc, &media).await;
    std::fs::remove_file(&former).unwrap();
    let status = restore(mc, library).await;
    assert_eq!(counts(&status), (RestorePhase::Done, 1, 0, 0), "{status:?}");
    assert_eq!(read(mc, library, &media).await, b"photo");
    assert!(is_object(
        &std::fs::read(saved.path(mc, &media).await).unwrap()
    ));
}

#[tokio::test]
async fn a_restore_is_asked_and_followed_by_its_routes() {
    let saved = Saved::new("restored-routes", "PathProvider").await;
    let (library, mc) = (&saved.library, &saved.mc);
    saved.back_up_library().await;
    let call = async |user: &ConnectedUser, method: &str, path: &str, body: Body| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(body)
            .unwrap();
        let response = Router::new()
            .nest("/libraries", routes::libraries::routes(mc.clone()))
            .nest("/backups", routes::backups::routes(mc.clone()))
            .layer(axum::Extension(user.clone()))
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
        (status, body)
    };
    let path = format!("/libraries/{library}");
    let restore = format!("{path}/restore");
    for (method, path) in [("POST", &restore), ("DELETE", &restore)] {
        let (status, _) = call(&ConnectedUser::Anonymous, method, path, Body::empty()).await;
        assert!(status.is_client_error(), "{method} {path}");
    }
    let (status, answer) = call(&ADMIN, "POST", &restore, Body::empty()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(answer["library"], **library);
    let (_, read) = call(&ADMIN, "GET", &path, Body::empty()).await;
    assert_eq!(read["toRestore"], true);
    ended(mc, library).await;
    let (_, read) = call(&ADMIN, "GET", &path, Body::empty()).await;
    assert_eq!(read["toRestore"], Value::Null);
    let (status, _) = call(&ADMIN, "DELETE", &restore, Body::empty()).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // The place of the backup of a library this server has.
    let request = request(saved.backup.path(), LIBRARY_PASSWORD);
    let request = Body::from(serde_json::to_vec(&request).unwrap());
    let (status, _) = call(&ADMIN, "POST", "/backups/restore", request).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    for _ in 0..200 {
        let (_, statuses) = call(&ADMIN, "GET", "/backups/restore", Body::empty()).await;
        let status = &statuses[0];
        if status["phase"] == "failed" {
            assert_eq!(status["failure"], "alreadyThere");
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the restore doesn't end");
}

#[tokio::test]
async fn a_library_needs_a_folder_of_this_server() {
    let saved = Saved::new("restored-folder", "PathProvider").await;
    let mc = &saved.mc;
    let update = ServerLibrary {
        id: "elsewhere".into(),
        source: "PathProvider".into(),
        root: Some("photos".into()),
        ..Default::default()
    };
    mc.store.add_library(update).await.unwrap();
    let result = mc.restore_library("elsewhere", &ADMIN).await;
    assert!(matches!(
        result,
        Err(RsError::Model(Error::RestoreRefused(_)))
    ));
    assert!(!mc.restores.is_waiting("elsewhere"));
}

/// The admin who adds a library has it.
#[tokio::test]
async fn a_library_added_from_its_backup_is_its_admins() {
    let saved = Saved::new("restored-rights", "PathProvider").await;
    saved.back_up_library().await;
    let mc = new_server().await;
    let user = ServerUser {
        id: "someone".into(),
        name: "Someone".into(),
        role: UserRole::Admin,
        preferences: Default::default(),
        libraries: vec![],
    };
    mc.store.add_user(user.clone()).await.unwrap();
    mc.restores.start(&None).unwrap();
    let place = request(saved.backup.path(), LIBRARY_PASSWORD);
    let server = tempfile::tempdir().unwrap();
    mc.restore_place(place, &ConnectedUser::Server(user), server.path(), config())
        .await
        .unwrap();
    let user = mc.store.get_user("someone").await.unwrap();
    assert_eq!(user.libraries.len(), 1);
    assert_eq!(user.libraries[0].roles, [LibraryRole::Admin]);
}

/// The protection of the library changed since its backup was made, or has another key.
#[tokio::test]
async fn a_file_comes_back_as_the_library_stores_it_now() {
    let keys = || FileKeys::generate(None).unwrap();
    for (name, then, now) in [
        ("restored-turned-off", Some(keys()), None),
        ("restored-turned-on", None, Some(keys())),
        ("restored-other-key", Some(keys()), Some(keys())),
    ] {
        let saved = Saved::new(name, "PathProvider").await;
        let (library, mc) = (&saved.library, &saved.mc);
        saved.protect(then.as_ref()).await;
        let media = saved.add("photo", b"photo").await;
        saved.back_up_library().await;
        saved.protect(now.as_ref()).await;
        let path = saved.path(mc, &media).await;
        std::fs::remove_file(&path).unwrap();

        let status = restore(mc, library).await;
        assert_eq!(counts(&status), (RestorePhase::Done, 1, 0, 0), "{status:?}");
        assert_eq!(read(mc, library, &media).await, b"photo", "{name}");
        let stored = std::fs::read(&path).unwrap();
        assert_eq!(is_object(&stored), now.is_some(), "{name}");
        assert_eq!(saved.keys(mc).await, stored_keys(now.as_ref()));
    }
}

/// Only an older version is left: the media is known by what its file has now.
#[tokio::test]
async fn an_older_version_is_known_as_such() {
    let saved = Saved::new("restored-older", "PathProvider").await;
    let (library, mc) = (&saved.library, &saved.mc);
    let media = saved.add("photo", b"older").await;
    saved.back_up_library().await;
    let store = mc.store.get_library_store(library).unwrap();
    let content = async || {
        let medias = store.get_media_files().await.unwrap();
        let size = mc.get_media(library, media.clone(), &ADMIN).await.unwrap();
        (medias[0].md5.clone().unwrap(), size.unwrap().item.size)
    };
    let older = content().await;
    assert_eq!(older.1, Some(5));
    store
        .set_media_content(&media, "newer", Some(99))
        .await
        .unwrap();
    std::fs::remove_file(saved.path(mc, &media).await).unwrap();
    let status = restore(mc, library).await;
    assert_eq!(counts(&status), (RestorePhase::Done, 1, 0, 0), "{status:?}");
    assert_eq!(read(mc, library, &media).await, b"older");
    assert_eq!(content().await, older);
}

/// The library got another key after the last backup of its server.
#[tokio::test]
async fn the_key_a_library_had_last_comes_back_and_the_former_opens_its_files() {
    let saved = Saved::new("restored-newer-key", "PathProvider").await;
    let (library, mc) = (&saved.library, &saved.mc);
    let first = saved.add("first", b"first").await;
    saved.back_up_library().await;
    saved.back_up_server().await;
    let newer = FileKeys::generate(None).unwrap();
    saved.protect(Some(&newer)).await;
    let second = saved.add("second", b"second").await;
    saved.back_up_library().await;
    for media in [&first, &second] {
        std::fs::remove_file(saved.path(mc, media).await).unwrap();
    }

    let server = tempfile::tempdir().unwrap();
    std::fs::create_dir(server.path().join("dbs")).unwrap();
    restore_place(&new_server().await, saved.request(), server.path())
        .await
        .unwrap();
    let mc = restarted(server.path()).await;
    let status = restore(&mc, library).await;
    assert_eq!(counts(&status), (RestorePhase::Done, 2, 0, 0), "{status:?}");
    assert_eq!(saved.keys(&mc).await, stored_keys(Some(&newer)));
    assert_eq!(read(&mc, library, &first).await, b"first");
    assert_eq!(read(&mc, library, &second).await, b"second");
}

#[tokio::test]
async fn what_opens_a_file_of_a_backup() {
    let keys = || FileKeys::generate(None).unwrap();
    let (library, package, former, other) = (keys(), keys(), keys(), keys());
    let turned_on = FileKeys::turned_on().unwrap();
    let converting = FileKeys::generate(Some("password".into())).unwrap();
    let converted = converting.clone().done().unwrap();
    let clear = b"a file in clear".to_vec();
    let by = |keys: &FileKeys| keys.encrypt(&Subject::media("media"), &clear).unwrap();
    let first = first_version("password", &clear).await;
    let (stored, plain, none) = (Some(true), Some(false), None);
    for (case, now, then, before, file, expected) in [
        (
            "as it is",
            Some(&library),
            Some(&library),
            None,
            by(&library),
            stored,
        ),
        ("in clear", None, None, None, clear.clone(), stored),
        (
            "turned on",
            Some(&library),
            None,
            None,
            clear.clone(),
            plain,
        ),
        (
            "being turned on",
            Some(&turned_on),
            None,
            None,
            clear.clone(),
            stored,
        ),
        (
            "turned off",
            None,
            Some(&package),
            None,
            by(&package),
            plain,
        ),
        (
            "the backup's",
            Some(&library),
            Some(&package),
            None,
            by(&package),
            plain,
        ),
        (
            "the former",
            Some(&library),
            Some(&library),
            Some(&former),
            by(&former),
            plain,
        ),
        (
            "unknown",
            Some(&library),
            Some(&library),
            Some(&former),
            by(&other),
            none,
        ),
        (
            "converted",
            Some(&converted),
            Some(&converting),
            None,
            first.clone(),
            plain,
        ),
        (
            "converting",
            Some(&converting),
            Some(&converting),
            None,
            first.clone(),
            stored,
        ),
        (
            "first, then off",
            None,
            Some(&converting),
            None,
            first.clone(),
            plain,
        ),
    ] {
        let keys = RestoredKeys {
            library: now,
            package: then,
            former: before,
        };
        let opened = keys
            .open(Box::pin(Cursor::new(file.clone())), "media")
            .await;
        let (found, mut stream) = match opened.unwrap() {
            Some(RestoredStream::Stored(stream)) => (Some(true), stream),
            Some(RestoredStream::Plain(stream)) => (Some(false), stream),
            None => {
                assert_eq!(expected, None, "{case}");
                continue;
            }
        };
        assert_eq!(found, expected, "{case}");
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(
            bytes,
            if found == Some(true) {
                file
            } else {
                clear.clone()
            }
        );
    }
}

/// What would change the files to restore, or take their names.
#[tokio::test]
async fn a_library_being_restored_takes_nothing_else() {
    let saved = Saved::new("restored-closed", "PathProvider").await;
    let (library, mc) = (&saved.library, &saved.mc);
    let backup = mc.store.get_backup(&format!("backup-{library}")).await;
    assert!(mc.try_start_backup(&backup.unwrap().unwrap()).await);
    let refused = mc.restore_library(library, &ADMIN).await;
    assert!(matches!(
        refused,
        Err(RsError::Model(Error::RestoreRefused(_)))
    ));
    assert!(!mc.restores.is_waiting(library));
    mc.backup_processes.write().await.clear();
    (mc.deleting_libraries.write().await).insert(library.clone());
    assert!(mc.restore_library(library, &ADMIN).await.is_err());
    assert!(!mc.restores.is_waiting(library));
    mc.deleting_libraries.write().await.clear();

    mc.restores.start(&Some(library.clone())).unwrap();
    mc.restores.wait(library);
    let content = Cursor::new(b"photo".to_vec());
    let added = (mc.add_library_file(library, "photo", None, content, &ADMIN)).await;
    assert!(added.is_err());
    let change = mc.request_library_encryption_change(library, false, &ADMIN);
    assert!(matches!(change.await, Err(Error::RestoreInProgress)));
    assert!(mc.remove_library(library, &ADMIN).await.is_err());
    assert!(mc.store.get_library(library).await.unwrap().is_some());
}

/// Two servers may have made a key for the same password.
#[tokio::test]
async fn every_key_found_in_a_backup_is_kept() {
    let saved = Saved::new("restored-keys", "PathProvider").await;
    let store = &saved.mc.store;
    let key = |id: &str| crate::model::backup_crypt::StoredBackupKey {
        id: id.into(),
        key: [1; 32],
        slot: "slot".into(),
    };
    store
        .add_backup_key(MAIN, PASSWORD, key("made"))
        .await
        .unwrap();
    for id in ["found", "last", "last"] {
        store
            .add_found_backup_key(MAIN, PASSWORD, key(id))
            .await
            .unwrap();
    }
    assert_eq!(store.get_backup_keys(MAIN).await.unwrap().len(), 3);
    for id in ["made", "found"] {
        let named = store.get_backup_key_named(MAIN, id).await.unwrap();
        assert_eq!(named.unwrap().id, id);
    }
    let next = store.get_backup_key(MAIN, PASSWORD).await.unwrap();
    assert_eq!(next.unwrap().id, "last");
}

#[tokio::test]
async fn an_empty_database_is_not_one() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("library.db");
    for content in [b"".to_vec(), b"not a database, whatever it is".to_vec()] {
        let mut stream: AsyncReadPinBox = Box::pin(Cursor::new(content));
        let written = library::write_database(&mut stream, &path).await;
        assert!(written.is_err());
    }
}

#[test]
fn a_restored_file_stays_in_its_folder() {
    for source in ["2026/a..b.jpg", "photo.jpg", "./photo.jpg"] {
        assert!(files::is_below(source), "{source}");
    }
    for source in ["../photo.jpg", "a/../../photo.jpg", "/photo.jpg"] {
        assert!(!files::is_below(source), "{source}");
    }
    assert!(library::is_one_name("V1StGXR8_Z5jdHi6B-myT"));
    for name in ["", ".", "..", "a/b", "/a", "../a", "a/"] {
        assert!(!library::is_one_name(name), "{name}");
    }
}
