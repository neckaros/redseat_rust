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
use redseat_crypto::v2::is_object;
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tower::ServiceExt;

use super::*;
use crate::{
    domain::library::{LibraryRole, LibraryType, ServerLibrary},
    model::{
        library_crypt::FileKeys,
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

    // Removed while it waits.
    std::fs::remove_file(saved.path(mc, &media).await).unwrap();
    mc.restore_library(library, &ADMIN).await.unwrap();
    mc.remove_library(library, &ADMIN).await.unwrap();
    assert_ne!(ended(mc, library).await.phase, RestorePhase::Done);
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

/// The keys of a library and of its package: none of them is lost, and files written before or
/// after a change of protection are both read.
#[test]
fn a_restored_library_has_the_keys_of_all_its_files() {
    let stored = |keys: &FileKeys| keys.stored().unwrap();
    let of = |server: Option<&str>, package: Option<&str>| {
        FileKeys::of_restored(server, package).unwrap()
    };
    let converting = FileKeys::generate(Some("former".into())).unwrap();
    let converted = stored(&converting.clone().done().unwrap());
    let converting = stored(&converting);
    assert_eq!(of(None, None), None);
    assert_eq!(
        of(Some(&converted), Some(&converted)),
        Some(converted.clone())
    );
    // The backup has files of the first version.
    let both = of(Some(&converted), Some(&converting)).unwrap();
    assert!(FileKeys::parse(&both).unwrap().unfinished());
    // Of the first version only, on one side.
    for (server, package) in [("former", &converting), (&*converting, &"former".into())] {
        let keys = FileKeys::parse(&of(Some(server), Some(package)).unwrap()).unwrap();
        assert!(keys.unfinished());
    }
    assert_eq!(of(Some("former"), Some("former")), Some("former".into()));
    // Turned on or off since the package.
    for (server, package) in [
        (Some(converted.as_str()), None),
        (None, Some(converted.as_str())),
    ] {
        let keys = FileKeys::parse(&of(server, package).unwrap()).unwrap();
        assert!(keys.unfinished());
        assert!(keys.change().is_some());
    }
    // Another key: the one of the server stays.
    let other = stored(&FileKeys::generate(None).unwrap());
    let kept = of(Some(&other), Some(&converted)).unwrap();
    assert_eq!(kept, other);
}
