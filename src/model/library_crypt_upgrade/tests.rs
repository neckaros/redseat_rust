use std::{io::Cursor, path::Path};

use redseat_crypto::v2::is_object;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::*;
use crate::{
    domain::library::{LibraryType, ServerLibrary, ServerLibrarySettings},
    model::{libraries::LibraryEncryptionStatus, library_crypt::tests::first_version},
    plugins::sources::test_remote::TestRemote,
    routes::mw_range::RangeDefinition,
};

const LIBRARY: &str = "library";
const PASSWORD: &str = "old password";
const ADMIN: ConnectedUser = ConnectedUser::ServerAdmin;

fn library(root: &Path, password: Option<String>) -> ServerLibrary {
    ServerLibrary {
        id: LIBRARY.into(),
        name: "Library".into(),
        source: "PathProvider".into(),
        root: Some(root.to_string_lossy().to_string()),
        kind: LibraryType::Photos,
        password,
        ..Default::default()
    }
}

async fn with_library(library: ServerLibrary) -> ModelController {
    let mc = ModelController::for_tests(LIBRARY).await;
    mc.store.add_library(library.clone()).await.unwrap();
    mc.cache_update_library(library).await;
    mc
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The id of a media with the file `plain`, stored in the first version, and its path.
async fn former_media(
    mc: &ModelController,
    root: &Path,
    name: &str,
    plain: &[u8],
) -> (String, PathBuf) {
    let content = Cursor::new(plain.to_vec());
    let media = (mc.add_library_file(LIBRARY, name, None, content, &ADMIN))
        .await
        .unwrap();
    let store = mc.store.get_library_store(LIBRARY).unwrap();
    let source = (store.get_media_source(&media.id).await.unwrap())
        .unwrap()
        .source;
    let path = root.join(source);
    assert!(is_object(&std::fs::read(&path).unwrap()));
    std::fs::write(&path, first_version(PASSWORD, plain).await).unwrap();
    (media.id, path)
}

async fn read(mc: &ModelController, id: &str, range: Option<(u64, u64)>) -> Vec<u8> {
    let range = range.map(|(start, end)| RangeDefinition {
        start: Some(start),
        end: Some(end),
    });
    let mut read = mc
        .library_file(LIBRARY, id, range, Default::default(), &ADMIN)
        .await
        .unwrap()
        .into_reader(Some(LIBRARY), None, None, Some((mc.clone(), &ADMIN)), None)
        .await
        .unwrap();
    let mut bytes = Vec::new();
    read.stream.read_to_end(&mut bytes).await.unwrap();
    bytes
}

async fn upgrade(mc: &ModelController) -> Option<UpgradeTotals> {
    mc.upgrade_library_encryption(LIBRARY, false).await.unwrap()
}

/// What is beside the files of the library once all is done.
fn leftovers(folder: &Path) -> Vec<PathBuf> {
    let mut found = files_in(folder);
    found.retain(|path| {
        let name = path.file_name().unwrap().to_string_lossy();
        name.starts_with(CONVERTING_START) || name.ends_with(ENCRYPTING_SUFFIX)
    });
    found
}

#[tokio::test]
async fn the_files_of_a_library_are_converted_while_it_is_used() {
    let root = tempfile::tempdir().unwrap();
    let keys = FileKeys::generate(Some(PASSWORD.to_string())).unwrap();
    let mc = with_library(library(root.path(), Some(keys.stored().unwrap()))).await;
    let plain: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let (first, first_path) = former_media(&mc, root.path(), "first.bin", &plain).await;
    let (second, second_path) = former_media(&mc, root.path(), "second.bin", b"second").await;
    let (missing, missing_path) = former_media(&mc, root.path(), "missing.bin", b"away").await;
    let away = std::fs::read(&missing_path).unwrap();
    std::fs::remove_file(&missing_path).unwrap();

    // Stored long ago: the size and hash of the encrypted file.
    let store = mc.store.get_library_store(LIBRARY).unwrap();
    let encrypted = MediaForUpdate {
        size: Some(300_016),
        md5: Some("of the encrypted file".to_string()),
        ..Default::default()
    };
    mc.write_media_update(LIBRARY, first.clone(), encrypted, false, &ADMIN)
        .await
        .unwrap();

    // An image of the first version.
    let images = mc
        .library_source_for_library_unchecked(LIBRARY)
        .await
        .unwrap()
        .root()
        .join(".thumbs");
    std::fs::create_dir_all(&images).unwrap();
    let image = images.join(format!("{second}.webp"));
    let webp = b"RIFF\x04\x00\x00\x00WEBPVP8 ".to_vec();
    std::fs::write(&image, first_version(PASSWORD, &webp).await).unwrap();
    // Left by a pass stopped in the middle of an image, and the other conversion's.
    std::fs::write(images.join(format!("a.webp{ENCRYPTING_SUFFIX}")), b"half").unwrap();
    let other = images.join(format!("b.webp{CONVERTING_SUFFIX}"));
    std::fs::write(&other, b"being written").unwrap();

    assert!(read(&mc, &first, None).await == plain);
    assert_eq!(
        read(&mc, &first, Some((70_000, 70_009))).await,
        plain[70_000..70_010]
    );

    let totals = upgrade(&mc).await.unwrap();
    assert_eq!((totals.converted, totals.failed), (3, 1), "{totals:?}");
    assert!(!totals.complete());
    for path in [&first_path, &second_path, &image] {
        assert!(is_object(&std::fs::read(path).unwrap()), "{path:?}");
    }
    assert!(leftovers(root.path()).is_empty());
    assert_eq!(std::fs::read(&other).unwrap(), b"being written");
    assert!(read(&mc, &first, None).await == plain);
    assert_eq!(
        read(&mc, &first, Some((70_000, 70_009))).await,
        plain[70_000..70_010]
    );
    assert_eq!(read(&mc, &second, None).await, b"second");
    let stored = std::fs::read(&image).unwrap();
    let subject = Subject::image(".thumbs", &second, None);
    assert_eq!(keys.decrypt(stored, &[subject]).await.unwrap(), webp);
    let media = store.get_media(&first, None).await.unwrap().unwrap().item;
    assert_eq!(media.size, Some(300_000));
    assert_eq!(media.md5, Some(hash(&plain)));

    // The file that was away is back: the library is done, and says so.
    std::fs::write(&missing_path, away).unwrap();
    let totals = upgrade(&mc).await.unwrap();
    assert_eq!((totals.converted, totals.current), (1, 3), "{totals:?}");
    assert!(totals.complete());
    assert_eq!(read(&mc, &missing, None).await, b"away");
    assert_eq!(upgrade(&mc).await, None);
    let secret = mc.store.get_library(LIBRARY).await.unwrap().unwrap();
    let kept = FileKeys::parse(&secret.password.unwrap()).unwrap();
    assert!(!kept.to_convert());
    assert_eq!(kept.recovery_key().unwrap(), keys.recovery_key().unwrap());
}

/// A file read meanwhile, a video for instance, is replaced once it no longer is.
#[tokio::test]
async fn a_file_is_replaced_once_nobody_reads_the_library() {
    let root = tempfile::tempdir().unwrap();
    let keys = FileKeys::generate(Some(PASSWORD.to_string())).unwrap();
    let mc = with_library(library(root.path(), Some(keys.stored().unwrap()))).await;
    let (id, path) = former_media(&mc, root.path(), "file.bin", b"a video").await;

    let gate = mc.library_encryption_gate(LIBRARY).await;
    let reading = gate.clone().read_owned().await;
    let (pass, ()) = tokio::join!(upgrade(&mc), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!is_object(&std::fs::read(&path).unwrap()));
        // Others still read: nothing waits in line for the library.
        assert!(gate.try_read().is_ok());
        drop(reading);
    });
    assert!(pass.unwrap().complete());
    assert!(is_object(&std::fs::read(&path).unwrap()));
    assert_eq!(read(&mc, &id, None).await, b"a video");
}

#[tokio::test]
async fn a_library_gets_its_key_at_the_start_and_keeps_its_password() {
    let root = tempfile::tempdir().unwrap();
    let mc = with_library(library(root.path(), Some(PASSWORD.to_string()))).await;
    let content = Cursor::new(b"photo".to_vec());
    // Never in clear, nor in the first version.
    assert!(
        mc.add_library_file(LIBRARY, "photo.bin", None, content, &ADMIN)
            .await
            .is_err()
    );

    mc.give_library_keys().await.unwrap();
    let given = mc.store.get_library(LIBRARY).await.unwrap().unwrap();
    let secret = given.password.clone().unwrap();
    assert!(FileKeys::parse(&secret).unwrap().to_convert());
    mc.cache_update_library(given).await;
    let (id, _) = former_media(&mc, root.path(), "photo.bin", b"photo").await;
    assert_eq!(read(&mc, &id, None).await, b"photo");

    // Once only.
    mc.give_library_keys().await.unwrap();
    let again = mc.store.get_library(LIBRARY).await.unwrap().unwrap();
    assert_eq!(again.password, Some(secret));
}

/// A library whose protection an earlier server was changing stays closed, as it was: only
/// that server knows which of its files are encrypted.
#[tokio::test]
async fn a_change_an_earlier_server_left_closes_the_library() {
    for (phase, closed) in [("running", true), ("failed", true), ("completed", false)] {
        let root = tempfile::tempdir().unwrap();
        let mc = with_library(library(root.path(), None)).await;
        let id = add(&mc, "file.bin", b"photo").await;
        mc.store.add_library_encryption_job(LIBRARY, phase).await;
        mc.close_unfinished_libraries().await.unwrap();

        let file = mc
            .library_file(LIBRARY, &id, None, Default::default(), &ADMIN)
            .await;
        assert_eq!(file.is_err(), closed, "{phase}");
        let content = Cursor::new(b"other".to_vec());
        let added = mc.add_library_file(LIBRARY, "other.bin", None, content, &ADMIN);
        assert_eq!(added.await.is_err(), closed, "{phase}");
        let change = mc.request_library_encryption_change(LIBRARY, true, &ADMIN);
        assert_eq!(change.await.is_err(), closed, "{phase}");
    }
}

/// The library of the tests of a change of protection, on a plugin's storage or not.
async fn in_clear(root: &Path, data: &Path, remote: bool) -> ModelController {
    let mut library = library(root, None);
    if remote {
        library.source = TestRemote::NAME.into();
        library.settings.data_path = Some(data.to_string_lossy().to_string());
    }
    with_library(library).await
}

async fn add(mc: &ModelController, name: &str, content: &[u8]) -> String {
    let content = Cursor::new(content.to_vec());
    (mc.add_library_file(LIBRARY, name, None, content, &ADMIN)
        .await)
        .unwrap()
        .id
}

/// What is stored for a media.
async fn stored(mc: &ModelController, root: &Path, id: &str) -> Vec<u8> {
    let store = mc.store.get_library_store(LIBRARY).unwrap();
    let media = store.get_media_source(id).await.unwrap().unwrap();
    std::fs::read(root.join(media.source)).unwrap()
}

async fn turn(mc: &ModelController, protect: bool) -> LibraryEncryptionStatus {
    mc.request_library_encryption_change(LIBRARY, protect, &ADMIN)
        .await
        .unwrap()
}

async fn status(mc: &ModelController) -> LibraryEncryptionStatus {
    mc.get_library_encryption_status(LIBRARY, &ADMIN)
        .await
        .unwrap()
}

async fn keys_of(mc: &ModelController) -> Option<FileKeys> {
    let library = mc.store.get_library(LIBRARY).await.unwrap().unwrap();
    // What is read after a restart is what is used now.
    let cached = mc.cache_get_library(LIBRARY).await.unwrap();
    assert_eq!(library.password, cached.password);
    library.password.map(|keys| FileKeys::parse(&keys).unwrap())
}

async fn write_image(mc: &ModelController, id: &str, image: &[u8]) {
    let image = Cursor::new(image.to_vec());
    mc.update_library_image(LIBRARY, ".thumbs", id, &None, &None, image, &ADMIN)
        .await
        .unwrap();
}

async fn read_image(mc: &ModelController, id: &str) -> Vec<u8> {
    let image = mc.library_image(LIBRARY, ".thumbs", id, None, None, &ADMIN);
    let mut bytes = Vec::new();
    (image.await.unwrap().stream)
        .read_to_end(&mut bytes)
        .await
        .unwrap();
    bytes
}

fn webp(seed: u8) -> Vec<u8> {
    let image = image::RgbImage::from_pixel(8, 8, image::Rgb([seed, 0, 0]));
    let mut webp = Cursor::new(Vec::new());
    image.write_to(&mut webp, image::ImageFormat::WebP).unwrap();
    webp.into_inner()
}

fn album(page: &[u8]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    std::iter::once(("001.jpg", page)).for_each(|(name, page)| {
        zip.start_file(name, options).unwrap();
        std::io::Write::write_all(&mut zip, page).unwrap();
    });
    zip.finish().unwrap().into_inner()
}

/// The protection of a library is turned on, then off: everything is read and written all
/// along, and what is written is as asked from the start.
#[tokio::test]
async fn a_library_is_used_while_its_protection_changes() {
    for remote in [false, true] {
        let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (root, data) = (root.path(), data.path());
        let mc = in_clear(root, data, remote).await;
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        let plain: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        // A file of someone that is in the format too, made with a key of their own.
        let other = FileKeys::generate(None).unwrap();
        let other = other.encrypt(&Subject::media("other"), b"theirs").unwrap();
        let pages = album(b"a page");
        let mut files = vec![
            (add(&mc, "large.bin", &plain).await, plain.clone()),
            (add(&mc, "theirs.bin", &other).await, other),
            (add(&mc, "pages.zip", &pages).await, pages),
        ];
        let pages = files[2].0.clone();
        store
            .execute_batch("UPDATE medias SET type = 'album' WHERE name = 'pages.zip';")
            .await
            .unwrap();
        let removed = add(&mc, "removed.bin", b"removed").await;
        let large = files[0].0.clone();
        let mut images = vec![(large.clone(), webp(1))];
        write_image(&mc, &large, &images[0].1).await;
        let infos = store.get_media(&large, None).await.unwrap().unwrap().item;

        let check = async |files: &[(String, Vec<u8>)], images: &[(String, Vec<u8>)]| {
            for (id, content) in files {
                assert!(read(&mc, id, None).await == *content, "{remote} {id}");
            }
            for (id, image) in images {
                assert!(read_image(&mc, id).await == *image, "{remote} {id}");
            }
            assert_eq!(
                read(&mc, &large, Some((70_000, 70_009))).await,
                plain[70_000..70_010]
            );
            let query = crate::model::medias::MediaFileQuery {
                page: Some(1),
                ..Default::default()
            };
            let page = mc.library_file(LIBRARY, &pages, None, query, &ADMIN).await;
            let mut page = (page.unwrap())
                .into_reader(Some(LIBRARY), None, None, Some((mc.clone(), &ADMIN)), None)
                .await
                .unwrap();
            let mut bytes = Vec::new();
            page.stream.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"a page");
        };

        for (step, protect) in [(1u8, true), (2, false), (3, true)] {
            let before = turn(&mc, protect).await;
            assert_eq!(before.phase, "running");
            assert!(before.password_protected);
            assert_eq!(before.target_password_protected, Some(protect));
            check(&files, &images).await;

            // Written as asked at once, before anything is converted.
            let content = vec![step; 1000];
            let new = add(&mc, &format!("new{step}.bin"), &content).await;
            assert_eq!(is_object(&stored(&mc, root, &new).await), protect);
            assert_ne!(is_object(&stored(&mc, root, &large).await), protect);
            write_image(&mc, &new, &webp(step * 10)).await;
            images.push((new.clone(), webp(step * 10)));
            files.push((new, content));
            if step == 1 {
                mc.remove_library_file(LIBRARY, &removed, &ADMIN)
                    .await
                    .unwrap();
            }
            check(&files, &images).await;

            let totals = upgrade(&mc).await.unwrap();
            assert!(totals.complete(), "{totals:?}");
            // The new file and its image were as they must be.
            assert_eq!(totals.current, 2, "{totals:?}");
            assert_eq!(upgrade(&mc).await, None);
            let keys = keys_of(&mc).await;
            assert_eq!(keys.is_some(), protect);
            assert!(keys.is_none_or(|keys| !keys.unfinished()));
            let after = status(&mc).await;
            assert_eq!(after.phase, "completed");
            assert_eq!(after.password_protected, protect);
            assert_eq!(after.processed_items, after.total_items);
            check(&files, &images).await;
            for (id, content) in &files {
                let stored = stored(&mc, root, id).await;
                assert_eq!(stored == *content, !protect, "{remote} {id}");
            }
            assert!(leftovers(root).is_empty());
            let now = store.get_media(&large, None).await.unwrap().unwrap().item;
            assert_eq!((now.size, now.md5), (infos.size, infos.md5.clone()));
            // Asked for what it is already.
            let again = mc.request_library_encryption_change(LIBRARY, protect, &ADMIN);
            assert!(again.await.is_err());
        }
    }
}

/// A file that can't be converted keeps the change from ending, never the library from being
/// used: the change is tried again later, or when it is asked for again.
#[tokio::test]
async fn a_failing_file_leaves_the_library_usable() {
    for protect in [true, false] {
        let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mc = in_clear(root.path(), data.path(), false).await;
        if !protect {
            turn(&mc, true).await;
            assert!(upgrade(&mc).await.unwrap().complete());
        }
        let id = add(&mc, "file.bin", b"photo").await;
        let away = add(&mc, "away.bin", b"away").await;
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        let source = store.get_media_source(&away).await.unwrap().unwrap().source;
        let path = root.path().join(source);
        let content = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();

        turn(&mc, protect).await;
        let totals = upgrade(&mc).await.unwrap();
        assert_eq!((totals.converted, totals.failed), (1, 1), "{totals:?}");
        let failed = status(&mc).await;
        assert_eq!(failed.phase, "failed");
        assert_eq!(failed.target_password_protected, Some(protect));
        assert_eq!((failed.processed_items, failed.total_items), (1, 2));
        assert!(failed.last_error.unwrap().contains(&away));
        assert_eq!(read(&mc, &id, None).await, b"photo");
        let new = add(&mc, "new.bin", b"new").await;
        assert_eq!(is_object(&stored(&mc, root.path(), &new).await), protect);
        assert_eq!(read(&mc, &new, None).await, b"new");

        std::fs::write(&path, content).unwrap();
        let again = turn(&mc, protect).await;
        assert_eq!((again.phase.as_str(), again.last_error), ("running", None));
        assert!(upgrade(&mc).await.unwrap().complete());
        assert_eq!(read(&mc, &away, None).await, b"away");
        assert_eq!(keys_of(&mc).await.is_some(), protect);
    }
}

/// Asked the other way before it is done, and over a restart: the files go back.
#[tokio::test]
async fn a_change_goes_back_midway() {
    for remote in [false, true] {
        let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = root.path();
        let mc = in_clear(root, data.path(), remote).await;
        let first = add(&mc, "first.bin", b"first").await;
        let second = add(&mc, "second.bin", b"second").await;
        let source = async |id: &str| {
            let store = mc.store.get_library_store(LIBRARY).unwrap();
            store.get_media_source(id).await.unwrap().unwrap().source
        };
        turn(&mc, true).await;
        let keys = keys_of(&mc).await.unwrap();
        let pass = Pass {
            mc: &mc,
            library_id: LIBRARY,
            secret: keys.stored().unwrap(),
            keys,
            background: false,
        };
        let converted = pass.media(&first, &source(&first).await).await.unwrap();
        assert!(matches!(converted, Upgrade::Converted));
        assert!(is_object(&stored(&mc, root, &first).await));

        // The server starts again: all it knows is in the database.
        mc.cache_update_all_libraries().await.unwrap();
        assert_eq!(read(&mc, &first, None).await, b"first");
        assert_eq!(read(&mc, &second, None).await, b"second");

        turn(&mc, false).await;
        // The pass that was under way stops there, and ends nothing.
        let stopped = pass.media(&second, &source(&second).await).await.unwrap();
        assert!(matches!(stopped, Upgrade::Stopped));
        assert!(!pass.end().await.unwrap());

        let totals = upgrade(&mc).await.unwrap();
        assert_eq!((totals.converted, totals.current), (1, 1), "{totals:?}");
        assert!(keys_of(&mc).await.is_none());
        assert_eq!(stored(&mc, root, &first).await, b"first");
        assert_eq!(stored(&mc, root, &second).await, b"second");
    }
}

/// Turned the other way while a pass waits for who uses the library: that pass goes on with
/// what is asked now, and what was being written as before is converted too.
#[tokio::test]
async fn a_pass_follows_what_is_asked() {
    let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mc = in_clear(root.path(), data.path(), false).await;
    add(&mc, "file.bin", b"photo").await;
    turn(&mc, true).await;
    let gate = mc.library_encryption_gate(LIBRARY).await;
    let writing = gate.clone().read_owned().await;
    let (pass, ()) = tokio::join!(upgrade(&mc), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(status(&mc).await.total_items, 0);
        turn(&mc, false).await;
        drop(writing);
    });
    assert!(pass.unwrap().complete());
    assert!(keys_of(&mc).await.is_none());

    turn(&mc, true).await;
    let writing = gate.read_owned().await;
    let (pass, ()) = tokio::join!(upgrade(&mc), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        // An upload started before the protection: in clear.
        mc.cache_update_library(library(root.path(), None)).await;
        add(&mc, "late.bin", b"late").await;
        mc.cache_update_all_libraries().await.unwrap();
        drop(writing);
    });
    let pass = pass.unwrap();
    assert!(pass.complete());
    assert_eq!(pass.converted, 2);
}

/// A file of the first version looks like one in clear: a library that has some is converted
/// to the second one first, then its protection is turned off.
#[tokio::test]
async fn files_of_the_first_version_are_turned_off_in_two_steps() {
    for remote in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let keys = FileKeys::generate(Some(PASSWORD.to_string())).unwrap();
        let mut library = library(root.path(), Some(keys.stored().unwrap()));
        if remote {
            library.source = TestRemote::NAME.into();
        }
        let mc = with_library(library).await;
        let (id, _) = former_media(&mc, root.path(), "file.bin", b"photo").await;
        turn(&mc, false).await;
        assert_eq!(read(&mc, &id, None).await, b"photo");
        // Still encrypted until the files of the first version are gone.
        let new = add(&mc, "new.bin", b"new").await;
        assert!(is_object(&stored(&mc, root.path(), &new).await));

        let totals = upgrade(&mc).await.unwrap();
        assert_eq!((totals.converted, totals.current), (2, 0), "{totals:?}");
        assert!(keys_of(&mc).await.is_none());
        assert_eq!(stored(&mc, root.path(), &id).await, b"photo");
        assert_eq!(stored(&mc, root.path(), &new).await, b"new");
        assert_eq!(read(&mc, &id, None).await, b"photo");
    }
}

/// On a plugin's storage a file is uploaded again under another name, and the former one goes
/// only once the new one was read back.
#[tokio::test]
async fn a_remote_file_is_replaced_once_its_upload_is_checked() {
    let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let keys = FileKeys::generate(Some(PASSWORD.to_string())).unwrap();
    let mc = with_library(ServerLibrary {
        source: TestRemote::NAME.into(),
        settings: ServerLibrarySettings {
            data_path: Some(data.path().to_string_lossy().to_string()),
            ..Default::default()
        },
        ..library(root.path(), Some(keys.stored().unwrap()))
    })
    .await;
    let plain: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let (id, former) = former_media(&mc, root.path(), "file.bin", &plain).await;
    let stored = std::fs::read(&former).unwrap();
    let files = || files_in(root.path());
    assert_eq!(
        read(&mc, &id, Some((70_000, 70_009))).await,
        plain[70_000..70_010]
    );

    // An upload the storage didn't keep whole: the former file stays, the new one goes.
    let cuts = root.path().join(TestRemote::CUTS);
    std::fs::write(&cuts, b"").unwrap();
    let totals = upgrade(&mc).await.unwrap();
    assert_eq!((totals.converted, totals.failed), (0, 1), "{totals:?}");
    assert_eq!(std::fs::read(&former).unwrap(), stored);
    std::fs::remove_file(&cuts).unwrap();
    for _ in 0..50 {
        if files().len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(files(), std::slice::from_ref(&former));
    assert!(read(&mc, &id, None).await == plain);

    assert!(upgrade(&mc).await.unwrap().complete());
    let now = files();
    assert!(now.len() == 1 && now[0] != former, "{now:?}");
    assert!(is_object(&std::fs::read(&now[0]).unwrap()));
    assert!(read(&mc, &id, None).await == plain);
    assert_eq!(
        read(&mc, &id, Some((70_000, 70_009))).await,
        plain[70_000..70_010]
    );
}

/// All the files below a folder.
fn files_in(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => found.extend(files_in(&path)),
            false => found.push(path),
        }
    }
    found
}

/// A library whose clients encrypted its files in the first version, and protected by the
/// server too: ranges address what is after the clients' header.
#[tokio::test]
async fn ranges_skip_the_header_of_a_file_its_client_encrypted_too() {
    let root = tempfile::tempdir().unwrap();
    let keys = FileKeys::generate(None).unwrap();
    let mc = with_library(ServerLibrary {
        crypt: Some(true),
        ..library(root.path(), Some(keys.stored().unwrap()))
    })
    .await;
    let header = vec![0u8; 312];
    let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8 + 1).collect();
    let content = Cursor::new([header, data.clone()].concat());
    let media = (mc.add_library_file(LIBRARY, "file.bin", None, content, &ADMIN))
        .await
        .unwrap();
    assert_eq!(read(&mc, &media.id, Some((0, 99))).await, data[..100]);
    assert!(read(&mc, &media.id, None).await == data);
}

/// Cleaning the library may remove an upload before its media has it: the media keeps its
/// file, and is converted later.
#[tokio::test]
async fn a_media_keeps_its_file_when_its_upload_is_cleaned() {
    for (protect, content) in [(true, &b"photo"[..]), (false, b"photo"), (false, b"")] {
        let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = root.path();
        let mc = in_clear(root, data.path(), true).await;
        if !protect {
            turn(&mc, true).await;
            assert_eq!(upgrade(&mc).await.unwrap(), UpgradeTotals::default());
        }
        let id = add(&mc, "file.bin", content).await;
        let former = files_in(root);
        turn(&mc, protect).await;
        let keys = keys_of(&mc).await.unwrap();
        let pass = Pass {
            mc: &mc,
            library_id: LIBRARY,
            secret: keys.stored().unwrap(),
            keys,
            background: false,
        };
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        let source = store.get_media_source(&id).await.unwrap().unwrap().source;
        let gate = mc.library_encryption_gate(LIBRARY).await;
        let reading = gate.read_owned().await;
        let (converted, ()) = tokio::join!(pass.media(&id, &source), async {
            while files_in(root).len() < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            for file in files_in(root) {
                if !former.contains(&file) {
                    std::fs::remove_file(file).unwrap();
                }
            }
            drop(reading);
        });
        assert!(converted.is_err());
        assert_eq!(files_in(root), former);
        assert_eq!(read(&mc, &id, None).await, content);
        assert!(upgrade(&mc).await.unwrap().complete());
        assert_eq!(read(&mc, &id, None).await, content);
    }
}

/// A media removed once the pass listed it is no failure.
#[tokio::test]
async fn a_media_removed_meanwhile_is_gone() {
    for remote in [false, true] {
        let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mc = in_clear(root.path(), data.path(), remote).await;
        let id = add(&mc, "file.bin", b"photo").await;
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        let source = store.get_media_source(&id).await.unwrap().unwrap().source;
        turn(&mc, true).await;
        let keys = keys_of(&mc).await.unwrap();
        let pass = Pass {
            mc: &mc,
            library_id: LIBRARY,
            secret: keys.stored().unwrap(),
            keys,
            background: false,
        };
        mc.remove_library_file(LIBRARY, &id, &ADMIN).await.unwrap();
        let removed = pass.media(&id, &source).await.unwrap();
        assert!(matches!(removed, Upgrade::Gone));
    }
}

/// What a backup has of a library isn't read with the key it has after a change: the next
/// one sends its files again.
#[tokio::test]
async fn a_backup_sends_the_files_again_after_a_change() {
    let (root, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mc = in_clear(root.path(), data.path(), false).await;
    let id = add(&mc, "file.bin", b"photo").await;
    let backup = serde_json::json!({
        "id": "backup", "name": "Backup", "source": "PathProvider", "library": LIBRARY,
        "path": "", "size": 0, "maxVersions": 1, "maxDatabaseVersions": 1,
    });
    let backup = serde_json::from_value(backup).unwrap();
    mc.store.add_backup(backup).await.unwrap();
    for protect in [true, false] {
        let name = format!("sent-{protect}");
        let sent = serde_json::json!({
            "backup": "backup", "library": LIBRARY, "file": id, "id": name, "path": "",
            "hash": "", "sourcehash": format!("version:{}:{name}", hash(b"photo")),
            "size": 5, "modified": 0, "added": i64::from(!protect),
        });
        let sent = serde_json::from_value(sent).unwrap();
        mc.store.add_backup_file(sent).await.unwrap();
        let last = async || {
            let states = mc.store.get_backup_media_states("backup", LIBRARY).await;
            states.unwrap().remove(0).source_hash
        };
        turn(&mc, protect).await;
        assert!(last().await.contains(&hash(b"photo")));
        assert!(upgrade(&mc).await.unwrap().complete());
        assert_eq!(last().await, format!("version:missing:{name}"));
    }
}

/// Two passes at once would write the same files beside those they replace.
#[tokio::test]
async fn passes_are_made_one_at_a_time() {
    let root = tempfile::tempdir().unwrap();
    let keys = FileKeys::generate(Some(PASSWORD.to_string())).unwrap();
    let mc = with_library(library(root.path(), Some(keys.stored().unwrap()))).await;
    let (id, _) = former_media(&mc, root.path(), "file.bin", b"photo").await;
    let (first, second) = tokio::join!(upgrade(&mc), upgrade(&mc));
    assert_eq!(first.unwrap().converted, 1);
    // All was done when its turn came.
    assert_eq!(second, None);
    assert_eq!(read(&mc, &id, None).await, b"photo");
}

/// A file is replaced once what is known of it is right: nothing corrects it after.
#[tokio::test]
async fn a_file_whose_infos_are_not_written_is_converted_later() {
    for remote in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let keys = FileKeys::generate(Some(PASSWORD.to_string())).unwrap();
        let mut library = library(root.path(), Some(keys.stored().unwrap()));
        if remote {
            library.source = TestRemote::NAME.into();
        }
        let mc = with_library(library).await;
        let (id, path) = former_media(&mc, root.path(), "file.bin", b"photo").await;
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        store
            .execute_batch(
                "UPDATE medias SET size = 21, md5 = 'encrypted';
                 CREATE TRIGGER fails BEFORE UPDATE OF md5 ON medias
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .await
            .unwrap();
        let totals = upgrade(&mc).await.unwrap();
        assert_eq!((totals.converted, totals.failed), (0, 1));
        assert!(!is_object(&std::fs::read(&path).unwrap()));
        assert_eq!(read(&mc, &id, None).await, b"photo");

        store.execute_batch("DROP TRIGGER fails;").await.unwrap();
        assert_eq!(upgrade(&mc).await.unwrap().converted, 1);
        let media = store.get_media(&id, None).await.unwrap().unwrap().item;
        assert_eq!(media.size, Some(5));
        assert_eq!(media.md5, Some(hash(b"photo")));
        assert_eq!(read(&mc, &id, None).await, b"photo");
    }
}

/// Without the disk of its images, a library isn't done.
#[tokio::test]
async fn a_library_whose_images_are_away_is_not_done() {
    let root = tempfile::tempdir().unwrap();
    let keys = FileKeys::generate(Some(PASSWORD.to_string())).unwrap();
    let mc = with_library(library(root.path(), Some(keys.stored().unwrap()))).await;
    let (id, _) = former_media(&mc, root.path(), "file.bin", b"photo").await;
    let store = mc.store.get_library_store(LIBRARY).unwrap();
    store.update_media_thumb(id).await.unwrap();
    assert!(mc.upgrade_library_encryption(LIBRARY, false).await.is_err());
}

/// FFmpeg reads a decrypted copy of a protected video, which goes with its conversion.
#[tokio::test]
async fn ffmpeg_gets_a_plain_copy_of_a_protected_video() {
    let root = tempfile::tempdir().unwrap();
    let keys = FileKeys::generate(Some(PASSWORD.to_string())).unwrap();
    let mc = with_library(library(root.path(), Some(keys.stored().unwrap()))).await;
    let (id, path) = former_media(&mc, root.path(), "video.mp4", b"a video").await;
    let store = mc.store.get_library_store(LIBRARY).unwrap();
    let media = store.get_media(&id, None).await.unwrap().unwrap().item;
    let storage = mc.source_for_library_unchecked(LIBRARY).await.unwrap();
    let path = path.to_string_lossy().to_string();
    let (readable, copy) = mc
        .readable_video(&*storage, LIBRARY, &media, path.clone())
        .await
        .unwrap();
    assert_ne!(readable, path);
    assert_eq!(std::fs::read(&readable).unwrap(), b"a video");
    drop(copy);
    assert!(!Path::new(&readable).exists());
}
