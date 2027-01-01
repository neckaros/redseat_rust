use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

use axum::{Router, body::Body, http::Request, middleware};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::BodyExt;
use hyper::StatusCode;
use redseat_crypto::v2::{
    Keyring, MasterKey, OpenKeyring, Subject, decrypt_object, encrypt_object, encrypt_record,
    keyed_hash,
};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::{
    domain::{
        library::{LibraryType, ServerLibrary, ServerLibraryForAdd},
        media::MediaForUpdate,
    },
    model::{
        ModelController,
        library_crypt::FileKeys,
        users::{ConnectedUser, UploadKey},
    },
    routes::{libraries, medias, mw_range::mw_range},
    tools::scheduler::{RsSchedulerTask, encrypt_library::EncryptLibraryTask},
};

const LIBRARY: &str = "library";
const ID: &str = "first-media-0000001";
const OTHER: &str = "other-media-0000002";

/// One for all the tests: making one takes the time and memory of a passphrase.
static KEYRING: LazyLock<OpenKeyring> =
    LazyLock::new(|| OpenKeyring::create(LIBRARY, "passphrase", None).unwrap());

fn key() -> &'static MasterKey {
    KEYRING.writing_key(LIBRARY).unwrap()
}

fn text(keyring: &Keyring) -> String {
    URL_SAFE_NO_PAD.encode(keyring.as_bytes())
}

fn file(id: &str, plain: &[u8]) -> Vec<u8> {
    encrypt_object(&Subject::media(id), key(), plain).unwrap()
}

fn thumb(id: &str) -> Vec<u8> {
    encrypt_object(&Subject::image(".thumbs", id, None), key(), b"thumb").unwrap()
}

fn record(id: &str, name: &str) -> String {
    sealed(key(), id, json!({ "name": name }))
}

fn sealed(key: &MasterKey, id: &str, infos: Value) -> String {
    encrypt_record(key, id, infos.as_object().unwrap()).unwrap()
}

fn hash(seed: u8) -> String {
    keyed_hash(key(), &[seed; 32])
}

fn infos(id: &str, seed: u8) -> Value {
    json!({ "id": id, "record": record(id, "photo.jpg"), "md5": hash(seed), "kind": "photo" })
}

async fn add_library(mc: &ModelController, library: ServerLibrary) {
    mc.store.add_library(library.clone()).await.unwrap();
    mc.cache_update_library(library).await;
}

fn path_library(id: &str, root: &Path) -> ServerLibrary {
    ServerLibrary {
        id: id.into(),
        name: "Library".into(),
        source: "PathProvider".into(),
        root: Some(root.to_string_lossy().to_string()),
        kind: LibraryType::Photos,
        ..Default::default()
    }
}

/// A library its clients encrypt, still without keyring.
async fn crypt_library(root: &Path) -> ModelController {
    let mc = ModelController::for_tests(LIBRARY).await;
    let library = ServerLibrary {
        crypt: Some(true),
        ..path_library(LIBRARY, root)
    };
    add_library(&mc, library).await;
    mc
}

async fn library_with_keyring(root: &Path) -> ModelController {
    let mc = crypt_library(root).await;
    let (status, _) = put_keyring(&mc, LIBRARY, KEYRING.keyring()).await;
    assert_eq!(status, StatusCode::OK);
    mc
}

async fn call(mc: &ModelController, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    call_as(mc, ConnectedUser::ServerAdmin, request).await
}

async fn call_as(
    mc: &ModelController,
    user: ConnectedUser,
    request: Request<Body>,
) -> (StatusCode, Vec<u8>) {
    let response = Router::new()
        .nest("/libraries", libraries::routes(mc.clone()))
        .nest("/libraries/:libraryid/medias", medias::routes(mc.clone()))
        .layer(axum::Extension(user))
        .layer(middleware::from_fn(mw_range))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body.to_vec())
}

async fn send_json(
    mc: &ModelController,
    method: &str,
    path: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(format!("/libraries/{path}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (status, body) = call(mc, request).await;
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

fn form(method: &str, path: &str, parts: &[(&str, &[u8])]) -> Request<Body> {
    let mut body = Vec::new();
    for (name, content) in parts {
        let start = format!(
            "--part\r\ncontent-disposition: form-data; name=\"{name}\"; filename=\"blob\"\r\n\r\n"
        );
        body.extend_from_slice(start.as_bytes());
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"--part--\r\n");
    Request::builder()
        .method(method)
        .uri(format!("/libraries/{LIBRARY}/medias{path}"))
        .header("content-type", "multipart/form-data; boundary=part")
        .body(Body::from(body))
        .unwrap()
}

async fn send_form(
    mc: &ModelController,
    method: &str,
    path: &str,
    parts: &[(&str, &[u8])],
) -> (StatusCode, Value) {
    let (status, body) = call(mc, form(method, path, parts)).await;
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

async fn upload(mc: &ModelController, infos: &Value, file: &[u8]) -> (StatusCode, Value) {
    let infos = infos.to_string();
    send_form(
        mc,
        "POST",
        "",
        &[("info", infos.as_bytes()), ("file", file)],
    )
    .await
}

async fn get(mc: &ModelController, path: &str, range: Option<&str>) -> (StatusCode, Vec<u8>) {
    let mut request = Request::get(format!("/libraries/{LIBRARY}/medias/{path}"));
    if let Some(range) = range {
        request = request.header("range", range);
    }
    call(mc, request.body(Body::empty()).unwrap()).await
}

async fn put_keyring(
    mc: &ModelController,
    library: &str,
    keyring: &Keyring,
) -> (StatusCode, Value) {
    let body = json!({ "keyring": text(keyring) });
    send_json(mc, "PUT", &format!("{library}/keyring"), &body).await
}

/// The reason of a refusal, when it is one of an encryption the server can't take.
fn reason(answer: &Value) -> &str {
    let value = &answer["error"]["value"];
    assert_eq!(value["type"], "INVALID_ENCRYPTION", "{answer}");
    value["reason"].as_str().unwrap()
}

/// The files of the medias of a library: not its images nor its keyring.
fn media_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if (path.file_name().unwrap().to_string_lossy()).starts_with('.') {
            continue;
        }
        if path.is_dir() {
            files.extend(media_files(&path));
        } else {
            files.push(path);
        }
    }
    files
}

/// Waits for what is done apart from a request.
async fn eventually(check: impl Fn() -> bool) -> bool {
    for _ in 0..100 {
        if check() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

#[tokio::test]
async fn a_keyring_follows_the_one_it_replaces() {
    let root = tempfile::tempdir().unwrap();
    let mc = crypt_library(root.path()).await;
    let first = KEYRING.keyring();

    let (status, library) = put_keyring(&mc, LIBRARY, first).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(library["keyring"], text(first));
    let copy = root.path().join(format!(".keyring-{LIBRARY}.rsk"));
    assert_eq!(std::fs::read(&copy).unwrap(), first.as_bytes());

    // Set by another device meanwhile.
    let (status, answer) = put_keyring(&mc, LIBRARY, first).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["error"]["value"]["type"], "CHANGED_SINCE_READ");

    let second = KEYRING.with_passphrase("another passphrase").unwrap();
    let (status, _) = put_keyring(&mc, LIBRARY, second.keyring()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(std::fs::read(&copy).unwrap(), second.keyring().as_bytes());
    // Cleaning what isn't a media's leaves it.
    let admin = ConnectedUser::ServerAdmin;
    mc.clean_library(LIBRARY, &admin).await.unwrap();
    assert!(copy.exists());
    let stored = mc.store.get_library(LIBRARY).await.unwrap().unwrap();
    assert_eq!(stored.keyring, Some(text(second.keyring())));

    // The copy goes with the files.
    for _ in 0..2 {
        ModelController::remove_keyring_copy(&stored).await.unwrap();
        assert!(!copy.exists());
    }
}

#[tokio::test]
async fn a_restored_library_takes_a_keyring_of_its_own() {
    let root = tempfile::tempdir().unwrap();
    let mc = ModelController::for_tests("restored").await;
    let library = ServerLibrary {
        crypt: Some(true),
        keyring: Some(text(KEYRING.keyring())),
        ..path_library("restored", root.path())
    };
    add_library(&mc, library).await;
    // Nothing new with the keyring of its former id.
    let request = form(
        "POST",
        "",
        &[
            ("info", infos(ID, 1).to_string().as_bytes()),
            ("file", &file(ID, b"photo")),
        ],
    );
    let (parts, body) = request.into_parts();
    let mut request = Request::from_parts(parts, body);
    *request.uri_mut() = "/libraries/restored/medias".parse().unwrap();
    let (status, body) = call(&mc, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reason(&serde_json::from_slice(&body).unwrap()),
        "WrongObject"
    );
    assert!(media_files(root.path()).is_empty());

    let own = KEYRING.with_library("restored", "passphrase").unwrap();
    let (status, library) = put_keyring(&mc, "restored", own.keyring()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(library["keyring"], text(own.keyring()));
}

#[tokio::test]
async fn only_a_library_encrypted_by_its_clients_has_a_keyring() {
    let root = tempfile::tempdir().unwrap();
    let mc = ModelController::for_tests(LIBRARY).await;
    add_library(&mc, path_library(LIBRARY, root.path())).await;
    let (status, _) = put_keyring(&mc, LIBRARY, KEYRING.keyring()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let mc = crypt_library(root.path()).await;
    let (status, answer) =
        send_json(&mc, "PUT", "library/keyring", &json!({ "keyring": "AAAA" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    reason(&answer);
    // Another library's.
    let other = ServerLibrary {
        crypt: Some(true),
        ..path_library("other", root.path())
    };
    add_library(&mc, other).await;
    let (status, answer) = put_keyring(&mc, "other", KEYRING.keyring()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reason(&answer), "WrongObject");

    // A new library has no id yet: no keyring either.
    let new = ServerLibraryForAdd {
        name: "New".into(),
        crypt: Some(true),
        keyring: Some(text(KEYRING.keyring())),
        ..Default::default()
    };
    assert!(
        mc.add_library(new, None, &ConnectedUser::ServerAdmin)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_encrypted_media_is_kept_and_read_as_sent() {
    let root = tempfile::tempdir().unwrap();
    let mc = library_with_keyring(root.path()).await;
    let plain: Vec<u8> = (0..200_000u32).map(|byte| byte as u8).collect();
    let (sent, sent_thumb) = (file(ID, &plain), thumb(ID));
    let mut info = infos(ID, 1);
    info["created"] = json!(1234);
    info["width"] = json!(40);
    let (status, media) = send_form(
        &mc,
        "POST",
        "",
        &[
            ("info", info.to_string().as_bytes()),
            ("thumb", &sent_thumb),
            ("file", &sent),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{media}");
    assert_eq!(media["id"], ID);
    assert_eq!(media["record"], info["record"]);
    assert_eq!(media["recordRevision"], 1);
    assert_eq!(media["name"], format!("{ID}.bin"));
    assert_eq!(media["mimetype"], "application/octet-stream");
    assert_eq!(media["type"], "photo");
    assert_eq!(media["size"], sent.len());
    assert_eq!(media["md5"], info["md5"]);
    assert_eq!(
        (&media["created"], &media["width"]),
        (&json!(1234), &json!(40))
    );
    let files = media_files(root.path());
    assert_eq!(files.len(), 1);
    assert_eq!(std::fs::read(&files[0]).unwrap(), sent);

    // The whole file, header included, with ranges of it.
    for path in [
        ID.to_string(),
        format!("{ID}?raw=true"),
        format!("{ID}?unsupportedMime=all"),
    ] {
        assert_eq!(get(&mc, &path, None).await, (StatusCode::OK, sent.clone()));
        let (status, body) = get(&mc, &path, Some("bytes=10-99")).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body, sent[10..100]);
        let (_, body) = get(&mc, &path, Some("bytes=-20")).await;
        assert_eq!(body, sent[sent.len() - 20..]);
    }
    let (_, body) = get(&mc, ID, None).await;
    assert_eq!(
        decrypt_object(&body, &[Subject::media(ID)], key()).unwrap(),
        plain
    );
    let (status, body) = get(&mc, &format!("{ID}/image"), None).await;
    assert_eq!((status, body), (StatusCode::OK, sent_thumb));

    // The same file again, under another id: its media answers.
    let (status, again) = upload(&mc, &infos(OTHER, 1), &file(OTHER, &plain)).await;
    assert_eq!((status, &again["id"]), (StatusCode::OK, &json!(ID)));
    // The id of another file.
    let (status, answer) = upload(&mc, &infos(ID, 2), &file(ID, b"other")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["error"]["value"]["type"], "MEDIA_ID_TAKEN");
    assert_eq!(media_files(root.path()).len(), 1);
}

#[tokio::test]
async fn what_the_keyring_does_not_open_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let mc = library_with_keyring(root.path()).await;
    let good = file(ID, b"photo");
    let other_key = MasterKey::generate().unwrap();
    let other_file = encrypt_object(&Subject::media(ID), &other_key, b"photo").unwrap();

    let with = |name: &str, value: Value| {
        let mut infos = infos(ID, 1);
        infos[name] = value;
        infos
    };
    let without = |name: &str| {
        let mut infos = infos(ID, 1);
        infos.as_object_mut().unwrap().remove(name);
        infos
    };
    for (infos, file, expected) in [
        (infos(ID, 1), other_file, "WrongKey"),
        (infos(ID, 1), file(OTHER, b"photo"), "WrongObject"),
        (infos(ID, 1), good[..good.len() - 10].to_vec(), ""),
        (infos(ID, 1), good[..20].to_vec(), ""),
        (infos(ID, 1), vec![7; 1000], "NotEncryptedV2"),
        (infos(ID, 1), vec![], ""),
        (
            with("name", json!("photo.jpg")),
            good.clone(),
            "in clear: name",
        ),
        (
            with("uploader", json!("someone")),
            good.clone(),
            "in clear: uploader",
        ),
        (with("gps", json!("1.5,2.5")), good.clone(), ""),
        (with("md5", json!("0123456789abcdef")), good.clone(), ""),
        (
            with("record", json!(sealed(&other_key, ID, json!({})))),
            good.clone(),
            "WrongKey",
        ),
        (without("id"), good.clone(), "no id"),
        (without("record"), good.clone(), "no record"),
        (without("md5"), good.clone(), "no md5"),
    ] {
        let (status, answer) = upload(&mc, &infos, &file).await;
        assert!(status.is_client_error(), "{status} {infos}");
        if !expected.is_empty() {
            assert_eq!(reason(&answer), expected, "{infos}");
        }
    }
    let (status, _) = upload(&mc, &with("id", json!("../../out-of-the-library")), &good).await;
    assert!(status.is_client_error());

    // A thumbnail of another media, then a file of the first version.
    let (status, answer) = send_form(
        &mc,
        "POST",
        "",
        &[
            ("info", infos(ID, 1).to_string().as_bytes()),
            ("thumb", &thumb(OTHER)),
            ("file", &good),
        ],
    )
    .await;
    assert_eq!(
        (status, reason(&answer)),
        (StatusCode::BAD_REQUEST, "WrongObject")
    );
    let former = mc.add_library_file(
        LIBRARY,
        "photo.jpg",
        None,
        std::io::Cursor::new(vec![1; 400]),
        &ConnectedUser::ServerAdmin,
    );
    assert!(former.await.is_err());

    assert!(eventually(|| media_files(root.path()).is_empty()).await);
    let (status, _) = upload(&mc, &infos(ID, 1), &good).await;
    assert_eq!(status, StatusCode::OK);
    // Its thumbnail alone.
    for (sent, expected) in [
        (thumb(OTHER), StatusCode::BAD_REQUEST),
        (b"a picture".to_vec(), StatusCode::BAD_REQUEST),
        (thumb(ID), StatusCode::OK),
    ] {
        let path = format!("/{ID}/image");
        let (status, _) = send_form(&mc, "POST", &path, &[("image", &sent)]).await;
        assert_eq!(status, expected);
    }
}

#[tokio::test]
async fn a_record_changes_from_the_one_that_was_read() {
    let root = tempfile::tempdir().unwrap();
    let mc = library_with_keyring(root.path()).await;
    let (_, media) = upload(&mc, &infos(ID, 1), &file(ID, b"photo")).await;
    let path = format!("{LIBRARY}/medias/{ID}");

    let change = json!({
        "record": record(ID, "renamed.jpg"), "recordRevision": 1, "created": 77
    });
    let (status, changed) = send_json(&mc, "PATCH", &path, &change).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["record"], change["record"]);
    assert_eq!(changed["recordRevision"], 2);
    assert_eq!(changed["created"], 77);
    assert!(changed["modified"].as_i64() > media["modified"].as_i64());

    // Another device read the first one: nothing of its change is written.
    let late = json!({
        "record": record(ID, "late.jpg"), "recordRevision": 1, "created": 88, "rating": 4
    });
    let (status, _) = send_json(&mc, "PATCH", &path, &late).await;
    assert_eq!(status, StatusCode::CONFLICT);
    for clear in [
        json!({ "name": "photo.jpg" }),
        json!({ "description": "A place" }),
        json!({ "md5": hash(4) }),
    ] {
        let (status, answer) = send_json(&mc, "PATCH", &path, &clear).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(reason(&answer).starts_with("in clear: "));
    }
    let media = (mc
        .get_media(LIBRARY, ID.into(), &ConnectedUser::ServerAdmin)
        .await)
        .unwrap()
        .unwrap()
        .item;
    assert_eq!(media.record.as_deref(), change["record"].as_str());
    assert_eq!((media.record_revision, media.created), (Some(2), Some(77)));
    assert_eq!(media.rating, None);

    // A change that passed the first check while another one was written: all or nothing.
    let store = mc.store.get_library_store(LIBRARY).unwrap();
    let raced = MediaForUpdate {
        record: Some(record(ID, "raced.jpg")),
        record_revision: Some(1),
        created: Some(99),
        ..Default::default()
    };
    assert!(store.update_media(ID, raced, None).await.is_err());
    let same = store.get_media(ID, None).await.unwrap().unwrap().item;
    assert_eq!((same.record_revision, same.created), (Some(2), Some(77)));

    // Nor what is in clear, from a change that began before the media had a record.
    let raced = MediaForUpdate {
        description: Some("a place".into()),
        ..Default::default()
    };
    assert!(store.update_media(ID, raced, None).await.is_err());
    let same = store.get_media(ID, None).await.unwrap().unwrap().item;
    assert_eq!(same.description, None);

    // What is in clear changes without a record, and is seen by a sync.
    let (status, dated) = send_json(&mc, "PATCH", &path, &json!({ "created": 78 })).await;
    assert_eq!((status, &dated["created"]), (StatusCode::OK, &json!(78)));
    assert!(dated["modified"].as_i64() > same.modified);
}

#[tokio::test]
async fn an_upload_key_only_changes_what_it_sent() {
    let root = tempfile::tempdir().unwrap();
    let mc = library_with_keyring(root.path()).await;
    let (_, media) = upload(&mc, &infos(ID, 1), &file(ID, b"photo")).await;
    let key = || {
        ConnectedUser::UploadKey(UploadKey {
            id: "key".into(),
            library: LIBRARY.into(),
            expiry: None,
            tags: false,
            people: false,
        })
    };
    let sent = infos(OTHER, 2).to_string();
    let added = form(
        "POST",
        "",
        &[("info", sent.as_bytes()), ("file", &file(OTHER, b"sent"))],
    );
    assert_eq!(call_as(&mc, key(), added).await.0, StatusCode::OK);

    for (id, expected) in [(OTHER, true), (ID, false)] {
        let change = json!({ "record": record(id, "new.jpg"), "recordRevision": 1 });
        let request = Request::patch(format!("/libraries/{LIBRARY}/medias/{id}"))
            .header("content-type", "application/json")
            .body(Body::from(change.to_string()))
            .unwrap();
        let (status, _) = call_as(&mc, key(), request).await;
        assert_eq!(status.is_success(), expected, "{status}");
    }
    // Nor many at once.
    let request = Request::patch(format!("/libraries/{LIBRARY}/medias"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "ids": [ID], "update": { "created": 5 } }).to_string(),
        ))
        .unwrap();
    assert!(call_as(&mc, key(), request).await.0 == StatusCode::FORBIDDEN);
    let image = form("POST", &format!("/{ID}/image"), &[("image", &thumb(ID))]);
    assert!(call_as(&mc, key(), image).await.0.is_client_error());
    assert_eq!(
        get(&mc, &format!("{ID}/image"), None).await.0,
        StatusCode::NOT_FOUND
    );
    let info = json!({
        "modified": media["modified"], "record": record(ID, "a.jpg"), "md5": hash(3)
    })
    .to_string();
    let replaced = form(
        "PUT",
        &format!("/{ID}/file"),
        &[("info", info.as_bytes()), ("file", &file(ID, b"other"))],
    );
    assert!(call_as(&mc, key(), replaced).await.0.is_client_error());
    assert_eq!(get(&mc, ID, None).await.1.len(), media["size"]);
}

#[tokio::test]
async fn the_server_makes_nothing_from_an_encrypted_media() {
    let root = tempfile::tempdir().unwrap();
    let mc = library_with_keyring(root.path()).await;
    upload(&mc, &infos(ID, 1), &file(ID, b"video")).await;
    let admin = ConnectedUser::ServerAdmin;
    let split = mc.split_media(LIBRARY, ID.into(), 0, 1, &admin).await;
    assert!(matches!(
        split,
        Err(crate::Error::UnavailableForCryptedLibraries)
    ));
    let converted = mc
        .convert(LIBRARY, ID, Default::default(), None, &admin)
        .await;
    assert!(matches!(
        converted,
        Err(crate::Error::UnavailableForCryptedLibraries)
    ));
}

/// A media of the first version, in a library whose keyring comes after it.
async fn former_media(root: &Path) -> (ModelController, crate::domain::media::Media) {
    let mc = crypt_library(root).await;
    let admin = ConnectedUser::ServerAdmin;
    let infos = MediaForUpdate {
        name: Some("v1 name".into()),
        mimetype: Some("image/jpeg".into()),
        md5: Some("0123456789abcdef".into()),
        iv: Some("iv".into()),
        thumbsize: Some(10),
        width: Some(40),
        created: Some(1234),
        description: Some("a place".into()),
        long: Some(1.5),
        lat: Some(2.5),
        model: Some("camera".into()),
        ..Default::default()
    };
    let media = mc
        .add_library_file(
            LIBRARY,
            "v1.bin",
            Some(infos),
            std::io::Cursor::new(vec![1; 400]),
            &admin,
        )
        .await
        .unwrap();
    let (status, _) = put_keyring(&mc, LIBRARY, KEYRING.keyring()).await;
    assert_eq!(status, StatusCode::OK);
    // Still read as it was.
    let (_, body) = get(&mc, &media.id, None).await;
    assert_eq!(body.len(), 400 - 312 - 10);
    (mc, media)
}

#[tokio::test]
async fn a_file_is_replaced_with_all_that_is_known_about_it() {
    let root = tempfile::tempdir().unwrap();
    let (mc, media) = former_media(root.path()).await;
    let former = media_files(root.path());
    assert_eq!(former.len(), 1);
    let id = media.id.as_str();
    let path = format!("/{id}/file");
    let sent = file(id, b"the same photo");
    let replacement = |modified: i64| {
        json!({
            "modified": modified, "record": record(id, "photo.jpg"), "md5": hash(1),
            "originalHash": hash(2),
        })
        .to_string()
    };
    let modified = media.modified.unwrap();

    // Changed since it was read.
    let late = replacement(modified - 1);
    let (status, answer) = send_form(
        &mc,
        "PUT",
        &path,
        &[("info", late.as_bytes()), ("file", &sent)],
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["error"]["value"]["type"], "CHANGED_SINCE_READ");
    // Not this media's.
    let info = replacement(modified);
    let (status, _) = send_form(
        &mc,
        "PUT",
        &path,
        &[("info", info.as_bytes()), ("file", &file(OTHER, b"other"))],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(eventually(|| media_files(root.path()) == former).await);

    let new_thumb = thumb(id);
    let (status, replaced) = send_form(
        &mc,
        "PUT",
        &path,
        &[
            ("info", info.as_bytes()),
            ("thumb", &new_thumb),
            ("file", &sent),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replaced}");
    for gone in ["iv", "thumbsize", "description", "long", "lat", "model"] {
        assert_eq!(replaced[gone], Value::Null, "{gone}");
    }
    assert_eq!(replaced["name"], format!("{id}.bin"));
    assert_eq!(replaced["mimetype"], "application/octet-stream");
    assert_eq!(replaced["size"], sent.len());
    assert_eq!(
        (&replaced["created"], &replaced["width"]),
        (&json!(1234), &json!(40))
    );
    assert_eq!(
        (&replaced["md5"], &replaced["originalHash"]),
        (&json!(hash(1)), &json!(hash(2)))
    );
    assert_eq!(replaced["recordRevision"], 1);
    assert_eq!(replaced["thumbv"], 1);
    assert!(replaced["modified"].as_i64() > Some(modified));
    assert!(!former[0].exists());
    assert_eq!(media_files(root.path()).len(), 1);
    assert_eq!(get(&mc, id, None).await.1, sent);
    assert_eq!(get(&mc, &format!("{id}/image"), None).await.1, new_thumb);

    // Once more, without thumbnail: the one of the same format stays.
    let info = replacement(replaced["modified"].as_i64().unwrap());
    let sent = file(id, b"edited");
    let (status, again) = send_form(
        &mc,
        "PUT",
        &path,
        &[("info", info.as_bytes()), ("file", &sent)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["recordRevision"], 2);
    assert_eq!(get(&mc, id, None).await.1, sent);
    assert_eq!(get(&mc, &format!("{id}/image"), None).await.1, new_thumb);
    assert_eq!(media_files(root.path()).len(), 1);
}

#[tokio::test]
async fn a_former_thumbnail_goes_with_its_file() {
    let root = tempfile::tempdir().unwrap();
    let mc = crypt_library(root.path()).await;
    let admin = ConnectedUser::ServerAdmin;
    let file_v1 = std::io::Cursor::new(vec![1; 400]);
    let media = (mc
        .add_library_file(LIBRARY, "v1.bin", None, file_v1, &admin)
        .await)
        .unwrap();
    let id = media.id.as_str();
    let image = format!("/{id}/image");
    let (status, _) = send_form(&mc, "POST", &image, &[("image", &[2; 32])]).await;
    assert_eq!(status, StatusCode::OK);
    put_keyring(&mc, LIBRARY, KEYRING.keyring()).await;
    let media = (mc.get_media(LIBRARY, id.into(), &admin).await)
        .unwrap()
        .unwrap();

    let info = json!({
        "modified": media.item.modified, "record": record(id, "photo.jpg"), "md5": hash(1)
    })
    .to_string();
    let parts: [(&str, &[u8]); 2] = [("info", info.as_bytes()), ("file", &file(id, b"photo"))];
    let (status, _) = send_form(&mc, "PUT", &format!("/{id}/file"), &parts).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = get(&mc, &format!("{id}/image"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_media_goes_to_another_library_readable() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mc = ModelController::for_tests(LIBRARY).await;
    for (id, root) in [(LIBRARY, &from), ("other", &to)] {
        let library = ServerLibrary {
            password: Some(FileKeys::generate(None).unwrap().stored().unwrap()),
            ..path_library(id, root.path())
        };
        add_library(&mc, library).await;
    }
    mc.store.add_in_memory_library("other").await;
    let admin = ConnectedUser::ServerAdmin;
    let content = std::io::Cursor::new(b"some text".to_vec());
    let media = (mc
        .add_library_file(LIBRARY, "file.txt", None, content, &admin)
        .await)
        .unwrap();

    let path = format!("{LIBRARY}/medias/transfert/other");
    let (status, answer) = send_json(&mc, "POST", &path, &json!({ "ids": [media.id] })).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let id = answer[0]["id"].as_str().unwrap();
    let request = Request::get(format!("/libraries/other/medias/{id}"));
    let (_, body) = call(&mc, request.body(Body::empty()).unwrap()).await;
    assert_eq!(body, b"some text");

    // Not to the library it is in.
    let (status, _) = send_json(
        &mc,
        "POST",
        &format!("{LIBRARY}/medias/transfert/{LIBRARY}"),
        &json!({ "ids": [media.id] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Nor from nor to a library the server can't read.
    let crypt = tempfile::tempdir().unwrap();
    let library = ServerLibrary {
        crypt: Some(true),
        ..path_library("crypt", crypt.path())
    };
    add_library(&mc, library).await;
    for path in [
        "library/medias/transfert/crypt",
        "crypt/medias/transfert/library",
    ] {
        let (status, _) = send_json(&mc, "POST", path, &json!({ "ids": [media.id] })).await;
        assert!(status.is_client_error(), "{path} {status}");
    }
}

/// A library the server protects: the server makes the key, whatever a client sends, and only
/// an admin of the library reads it.
#[tokio::test]
async fn the_server_makes_the_key_of_a_library_it_protects() {
    let root = tempfile::tempdir().unwrap();
    let mc = ModelController::for_tests(LIBRARY).await;
    add_library(&mc, path_library(LIBRARY, root.path())).await;
    let admin = ConnectedUser::ServerAdmin;
    let content = std::io::Cursor::new(b"some text".to_vec());
    let id = (mc.add_library_file(LIBRARY, "file.txt", None, content, &admin))
        .await
        .unwrap()
        .id;
    let key = format!("{LIBRARY}/encryption/key");
    let read_key = async |user| {
        let request = Request::get(format!("/libraries/{key}"));
        call_as(&mc, user, request.body(Body::empty()).unwrap()).await
    };
    let (status, _) = read_key(ConnectedUser::ServerAdmin).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let change = async |method: &str, body: Value| {
        let path = format!("{LIBRARY}/encryption");
        let (status, _) = send_json(&mc, method, &path, &body).await;
        if status == StatusCode::ACCEPTED {
            let job = mc.store.get_library_encryption_job(LIBRARY).await.unwrap();
            EncryptLibraryTask::new(job.unwrap().id, LIBRARY.into())
                .execute(mc.clone())
                .await
                .unwrap();
        }
        status
    };
    let read_file = async || {
        let request = Request::get(format!("/libraries/{LIBRARY}/medias/{id}"));
        call(&mc, request.body(Body::empty()).unwrap()).await.1
    };
    let stored = || std::fs::read(&media_files(root.path())[0]).unwrap();

    let status = change("PUT", json!({ "password": "typed in an older app" })).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(redseat_crypto::v2::is_object(&stored()));
    assert_eq!(read_file().await, b"some text");

    let (status, answer) = read_key(ConnectedUser::ServerAdmin).await;
    assert_eq!(status, StatusCode::OK);
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    let key = MasterKey::from_recovery_key(answer["recoveryKey"].as_str().unwrap()).unwrap();
    let plain = decrypt_object(&stored(), &[Subject::media(&id)], &key).unwrap();
    assert_eq!(plain, b"some text");
    let (status, _) = read_key(ConnectedUser::Anonymous).await;
    assert!(status.is_client_error());

    // Protected already; then no longer.
    assert_eq!(change("PUT", json!({})).await, StatusCode::BAD_REQUEST);
    assert_eq!(change("DELETE", json!({})).await, StatusCode::ACCEPTED);
    assert_eq!(stored(), b"some text");
    assert_eq!(read_file().await, b"some text");
}
