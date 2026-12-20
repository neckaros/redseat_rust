//! The one-time repair of photo positions whose hemisphere was lost: before this
//! version the EXIF read ignored `GPSLatitudeRef` and `GPSLongitudeRef`, so a photo
//! taken south of the equator or west of Greenwich got a positive latitude or
//! longitude. The database cannot tell such a position from a real one, so the pass
//! reads the position of each photo again from its file, without decoding the picture.
//! See `docs/MAP.md` "Positions of photos read before".

use std::{
    path::Path,
    time::{Duration, Instant},
};

use axum::async_trait;
use tokio::io::AsyncReadExt;

use crate::{
    domain::{library::ServerLibrary, media::FileType},
    error::RsResult,
    plugins::sources::is_missing_file_error,
    routes::mw_range::RangeDefinition,
    tools::{
        file_tools::file_type_from_mime_or_filename,
        image_tools::{ExifGps, ExifGpsRead, read_exif_gps},
        log::{LogServiceType, log_error, log_info},
    },
};

use super::{
    ModelController, medias::MediaFileQuery, store::sql::library::SqliteLibraryStore,
    users::ConnectedUser,
};

/// Medias read from the database at a time; the pass resumes after the last batch
/// done (a restart checks at most this many again).
const BATCH: usize = 200;
/// Bytes read first: the EXIF block of a JPEG is in its first 64 KB, that of a photo's
/// HEIC almost always near its start.
const PREFIX: u64 = 128 * 1024;
/// Pause after each file of a library on a remote source (a plugin): at most a few
/// small ranged reads a second.
const REMOTE_PAUSE: Duration = Duration::from_millis(250);
/// Bytes read at most when the EXIF block lies past the start of a local file (a RAW
/// whose EXIF is at its end): a larger file keeps its position.
const WHOLE_FILE_LIMIT: u64 = 256 * 1024 * 1024;
/// Failures in a row that stop the pass of a library (its source unreachable): it is
/// tried again later from the first of them, rather than skipping its photos.
const FAILURE_STREAK: usize = 20;
/// Seconds between two progress lines in the log.
const PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// How a library's files are read by the repair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpsRepairReach {
    /// Files on the server's disks: the start of each file, the whole file when the
    /// EXIF block lies further.
    Local,
    /// Files of a plugin (a cloud storage): only the start of each file, one ranged
    /// read, with a pause between files. A file whose EXIF block lies further keeps
    /// its position.
    Remote,
    /// Nothing to repair: a library its clients encrypt (the server cannot read its
    /// files, it gets no position), or a virtual one (its files are links of other
    /// sites, read through requests; their pictures rarely keep a position).
    None,
}

impl GpsRepairReach {
    pub fn of(library: &ServerLibrary) -> Self {
        if library.crypt == Some(true) || library.is_virtual() {
            Self::None
        } else if library.source == "PathProvider" {
            Self::Local
        } else {
            Self::Remote
        }
    }
}

/// How the repair of a library ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpsRepairOutcome {
    /// Done (or never needed): it never runs again for the library.
    Done,
    /// Stopped before the end (the server stopping, the library busy or removed, its
    /// source failing): a later pass resumes it.
    Stopped,
}

/// The position to store when the file tells the hemisphere the stored position lost:
/// a coordinate stored positive whose file says south (or west) with the same value.
/// A stored coordinate that is not the file's (set by a person, an app, a plugin) is
/// left as it is. `None` when nothing changes.
pub fn corrected_position(stored: (f64, f64), file: ExifGps) -> Option<(f64, f64)> {
    let fix = |stored: f64, read: Option<f64>| match read {
        Some(read) if read < 0.0 && stored > 0.0 && (stored + read).abs() < 1e-6 => read,
        _ => stored,
    };
    let corrected = (fix(stored.0, file.lat), fix(stored.1, file.long));
    (corrected != stored).then_some(corrected)
}

/// Where the repair of a library resumes. The next batch is read after the last media
/// handled, but what is saved never passes files that may be read later: those that
/// failed since the last file read (a source offline), and those found missing since
/// the source was last known reachable (a disk or mount gone looks like missing files).
/// A later pass reads them again.
#[derive(Debug, Clone, PartialEq)]
struct RepairCursor {
    /// The last media handled: read, passed over, missing or failed.
    last: String,
    /// Failures since the last file read.
    streak: usize,
    /// The last media handled before the current streak's first failure.
    before_streak: String,
    /// Missing files since the source was last known reachable.
    missing: usize,
    /// The last media handled before the first of those missing files.
    before_missing: String,
}

impl RepairCursor {
    fn new(after: String) -> Self {
        Self {
            before_streak: after.clone(),
            before_missing: after.clone(),
            last: after,
            streak: 0,
            missing: 0,
        }
    }

    /// A file read: the source is reachable, what failed before it is passed over.
    fn read(&mut self, id: String) {
        self.streak = 0;
        self.missing = 0;
        self.last = id;
    }

    /// A media that is not a photo: not read.
    fn passed(&mut self, id: String) {
        self.last = id;
    }

    /// A file missing. Returns whether enough came in a run to check the source.
    fn missing(&mut self, id: String) -> bool {
        if self.missing == 0 {
            self.before_missing = self.last.clone();
        }
        self.missing += 1;
        self.last = id;
        self.missing >= FAILURE_STREAK
    }

    /// The source was found reachable: the files found missing are passed over.
    fn source_reachable(&mut self) {
        self.missing = 0;
    }

    /// A file that could not be read. Returns whether the streak stops the pass.
    fn failed(&mut self, id: String) -> bool {
        if self.streak == 0 {
            self.before_streak = self.last.clone();
        }
        self.streak += 1;
        self.last = id;
        self.streak >= FAILURE_STREAK
    }

    /// Whether files handled since the last save point may still be read later.
    fn unsure(&self) -> bool {
        self.streak > 0 || self.missing > 0
    }

    /// What to save: the last media handled, or the one before the first file that
    /// may be read later. Medias are handled in the order of their ids.
    fn resume(&self) -> String {
        let mut resume = &self.last;
        if self.streak > 0 && self.before_streak < *resume {
            resume = &self.before_streak;
        }
        if self.missing > 0 && self.before_missing < *resume {
            resume = &self.before_missing;
        }
        resume.clone()
    }
}

/// Whether the root folder of a library on the server's disks is there: it can be
/// listed and holds something. A disk not mounted leaves an empty folder, or none.
pub async fn library_root_reachable(root: &Path) -> bool {
    match tokio::fs::read_dir(root).await {
        Ok(mut entries) => matches!(entries.next_entry().await, Ok(Some(_))),
        Err(_) => false,
    }
}

/// What the repair of a library does outside its database.
#[async_trait]
trait GpsRepairIo {
    /// Whether the pass may go on: the server running, the library there and readable.
    async fn usable(&self) -> bool;
    /// Whether the library's source is reachable, so that a missing file is really
    /// missing. Always for a plugin's source: an offline plugin fails, it does not
    /// answer missing.
    async fn source_reachable(&self) -> bool;
    async fn read_gps(&self, media_id: &str) -> RsResult<ExifGpsRead>;
    /// After each photo read.
    async fn pause(&self);
    /// The medias corrected since the last call (their events).
    async fn corrected(&self, media_ids: &[String]);
}

struct LibraryRepairIo<'a> {
    mc: &'a ModelController,
    library: &'a ServerLibrary,
    reach: GpsRepairReach,
}

#[async_trait]
impl GpsRepairIo for LibraryRepairIo<'_> {
    async fn usable(&self) -> bool {
        self.mc.cache_get_library(&self.library.id).await.is_some()
            && self
                .mc
                .ensure_library_encryption_readable(&self.library.id)
                .await
                .is_ok()
            && !self.mc.scheduler.is_cancelled().await
    }

    async fn source_reachable(&self) -> bool {
        match (self.reach, &self.library.root) {
            (GpsRepairReach::Local, Some(root)) => library_root_reachable(Path::new(root)).await,
            (GpsRepairReach::Local, None) => false,
            _ => true,
        }
    }

    async fn read_gps(&self, media_id: &str) -> RsResult<ExifGpsRead> {
        self.mc
            .read_media_gps(&self.library.id, media_id, self.reach)
            .await
    }

    async fn pause(&self) {
        if self.reach == GpsRepairReach::Remote {
            tokio::time::sleep(REMOTE_PAUSE).await;
        }
    }

    async fn corrected(&self, media_ids: &[String]) {
        self.mc
            .send_media_update_events(&self.library.id, media_ids, &ConnectedUser::ServerAdmin)
            .await;
    }
}

/// The pass over the photos of one library, from `after` (see [`RepairCursor`]).
async fn run_gps_repair(
    store: &SqliteLibraryStore,
    io: &(impl GpsRepairIo + Sync),
    name: &str,
    after: String,
) -> RsResult<GpsRepairOutcome> {
    if !io.source_reachable().await {
        log_error(
            LogServiceType::Scheduler,
            format!(
                "Photo positions of library {name}: its folder cannot be read, tried again later"
            ),
        );
        return Ok(GpsRepairOutcome::Stopped);
    }
    let started = Instant::now();
    let mut last_log = Instant::now();
    let (mut checked, mut corrected, mut failed) = (0usize, 0usize, 0usize);
    let mut cursor = RepairCursor::new(after);
    // Saves the cursor and announces the corrected medias: the pass stops.
    async fn stop(
        store: &SqliteLibraryStore,
        io: &(impl GpsRepairIo + Sync),
        cursor: &RepairCursor,
        corrected_ids: &[String],
    ) -> RsResult<GpsRepairOutcome> {
        store.set_gps_repair_cursor(cursor.resume()).await?;
        io.corrected(corrected_ids).await;
        Ok(GpsRepairOutcome::Stopped)
    }
    loop {
        let candidates = store
            .gps_repair_candidates(cursor.last.clone(), BATCH)
            .await?;
        if candidates.is_empty() {
            if cursor.missing > 0 && io.source_reachable().await {
                cursor.source_reachable();
            }
            if cursor.unsure() {
                // The last files failed, or went missing with the source: tried again
                // later, not left for good.
                log_error(
                    LogServiceType::Scheduler,
                    format!(
                        "Photo positions of library {name}: its last photos could not be read, tried again later"
                    ),
                );
                return stop(store, io, &cursor, &[]).await;
            }
            store.finish_gps_repair().await?;
            break;
        }
        let mut corrected_ids = Vec::new();
        for candidate in candidates {
            if !io.usable().await {
                return stop(store, io, &cursor, &corrected_ids).await;
            }
            let kind = file_type_from_mime_or_filename(
                candidate.mimetype.as_deref().unwrap_or_default(),
                &candidate.name,
            );
            if kind != FileType::Photo {
                cursor.passed(candidate.id);
                continue;
            }
            checked += 1;
            match io.read_gps(&candidate.id).await {
                Ok(read) => {
                    let fix = match read {
                        ExifGpsRead::Read(gps) => {
                            corrected_position((candidate.lat, candidate.long), gps)
                        }
                        ExifGpsRead::NoExif | ExifGpsRead::Truncated => None,
                    };
                    if let Some(fix) = fix {
                        if store
                            .correct_media_position(
                                candidate.id.clone(),
                                (candidate.lat, candidate.long),
                                fix,
                            )
                            .await?
                        {
                            corrected += 1;
                            corrected_ids.push(candidate.id.clone());
                        }
                    }
                    cursor.read(candidate.id);
                }
                Err(error) if is_missing_file_error(&error) => {
                    failed += 1;
                    if cursor.missing(candidate.id) {
                        if !io.source_reachable().await {
                            log_error(
                                LogServiceType::Scheduler,
                                format!(
                                    "Photo positions of library {name}: its folder cannot be read any more, tried again later"
                                ),
                            );
                            return stop(store, io, &cursor, &corrected_ids).await;
                        }
                        cursor.source_reachable();
                    }
                }
                Err(error) => {
                    failed += 1;
                    if cursor.failed(candidate.id.clone()) {
                        log_error(
                            LogServiceType::Scheduler,
                            format!(
                                "Photo positions of library {name}: stopped after {} files it could not read, tried again later (last: {}: {:#})",
                                cursor.streak, candidate.id, error
                            ),
                        );
                        return stop(store, io, &cursor, &corrected_ids).await;
                    }
                }
            }
            io.pause().await;
        }
        store.set_gps_repair_cursor(cursor.resume()).await?;
        io.corrected(&corrected_ids).await;
        if last_log.elapsed() >= PROGRESS_LOG_INTERVAL {
            last_log = Instant::now();
            log_info(
                LogServiceType::Scheduler,
                format!(
                    "Photo positions of library {name}: {checked} photos checked, {corrected} corrected"
                ),
            );
        }
    }
    if checked > 0 {
        log_info(
            LogServiceType::Scheduler,
            format!(
                "Photo positions of library {name} checked in {}s: {checked} photos, {corrected} corrected, {failed} not readable",
                started.elapsed().as_secs()
            ),
        );
    }
    Ok(GpsRepairOutcome::Done)
}

impl ModelController {
    /// Repairs the positions of one library's photos, resuming where an earlier pass
    /// stopped. Corrected medias get `medias` events (`Updated`), up to 100 a event.
    pub async fn repair_library_gps(&self, library_id: &str) -> RsResult<GpsRepairOutcome> {
        let store = self.store.get_library_store(library_id)?;
        let Some(after) = store.gps_repair_cursor().await? else {
            return Ok(GpsRepairOutcome::Done);
        };
        let Some(library) = self.cache_get_library(library_id).await else {
            return Ok(GpsRepairOutcome::Stopped);
        };
        let reach = GpsRepairReach::of(&library);
        if reach == GpsRepairReach::None {
            store.finish_gps_repair().await?;
            return Ok(GpsRepairOutcome::Done);
        }
        let io = LibraryRepairIo {
            mc: self,
            library: &library,
            reach,
        };
        run_gps_repair(&store, &io, &library.name, after).await
    }

    /// Reads only the position in a media's EXIF: the start of its file, then for a
    /// local library the whole file (up to [`WHOLE_FILE_LIMIT`]) when the EXIF block
    /// lies further.
    async fn read_media_gps(
        &self,
        library_id: &str,
        media_id: &str,
        reach: GpsRepairReach,
    ) -> RsResult<ExifGpsRead> {
        let prefix = self
            .read_media_bytes(library_id, media_id, Some(PREFIX))
            .await?;
        // A file shorter than the prefix was read whole.
        let whole = (prefix.len() as u64) < PREFIX;
        let read = read_exif_gps(&prefix, whole);
        if read != ExifGpsRead::Truncated || reach != GpsRepairReach::Local {
            return Ok(read);
        }
        let bytes = self.read_media_bytes(library_id, media_id, None).await?;
        let whole = (bytes.len() as u64) < WHOLE_FILE_LIMIT;
        Ok(read_exif_gps(&bytes, whole))
    }

    /// The bytes of a media's file (decrypted for a library with a password): its first
    /// `prefix` bytes (one ranged read), or the whole file up to [`WHOLE_FILE_LIMIT`].
    async fn read_media_bytes(
        &self,
        library_id: &str,
        media_id: &str,
        prefix: Option<u64>,
    ) -> RsResult<Vec<u8>> {
        let user = ConnectedUser::ServerAdmin;
        let range = prefix.map(|prefix| RangeDefinition {
            start: Some(0),
            end: Some(prefix - 1),
        });
        let reader = self
            .library_file(
                library_id,
                media_id,
                range.clone(),
                MediaFileQuery::default(),
                &user,
            )
            .await?
            .into_reader(
                Some(library_id),
                range,
                None,
                Some((self.clone(), &user)),
                None,
            )
            .await?;
        let mut bytes = Vec::new();
        reader
            .stream
            .take(prefix.unwrap_or(WHOLE_FILE_LIMIT))
            .read_to_end(&mut bytes)
            .await?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gps(lat: f64, long: f64) -> ExifGps {
        ExifGps {
            lat: Some(lat),
            long: Some(long),
        }
    }

    #[test]
    fn only_a_lost_hemisphere_is_corrected() {
        let read = gps(46.509_8, -1.818_6);
        assert_eq!(
            corrected_position((46.509_8, 1.818_6), read),
            Some((46.509_8, -1.818_6))
        );
        assert_eq!(
            corrected_position((33.858_6, 70.666_7), gps(-33.858_6, -70.666_7)),
            Some((-33.858_6, -70.666_7))
        );
        // Right already, or both positive in the file.
        assert_eq!(corrected_position((46.509_8, -1.818_6), read), None);
        assert_eq!(
            corrected_position((46.509_8, 1.818_6), gps(46.509_8, 1.818_6)),
            None
        );
        // A position that is not the file's: set by a person or an app.
        assert_eq!(corrected_position((48.85, 2.35), read), None);
        // No position in the file.
        assert_eq!(corrected_position((46.5, 1.8), ExifGps::default()), None);
    }

    #[test]
    fn the_cursor_never_passes_files_that_may_be_read_later() {
        let mut cursor = RepairCursor::new("a".into());
        cursor.read("b".into());
        assert_eq!(cursor.resume(), "b");

        // Failures: what is saved stays before them, the next batch is read after them.
        assert!(!cursor.failed("c".into()));
        cursor.passed("d".into());
        assert!(!cursor.failed("e".into()));
        assert!(cursor.unsure());
        assert_eq!(cursor.resume(), "b");
        assert_eq!(cursor.last, "e");

        // A file read after them: they are passed over.
        cursor.read("f".into());
        assert!(!cursor.unsure());
        assert_eq!(cursor.resume(), "f");

        // Missing files are held back too, until the source is found reachable.
        assert!(!cursor.missing("g".into()));
        assert!(!cursor.failed("h".into()));
        assert_eq!(cursor.resume(), "f");
        cursor.source_reachable();
        assert_eq!(cursor.resume(), "g");
        cursor.read("i".into());
        assert_eq!(cursor.resume(), "i");
        for index in 0..FAILURE_STREAK {
            let check = cursor.missing(format!("j{index:02}"));
            assert_eq!(check, index + 1 == FAILURE_STREAK);
        }
        assert_eq!(cursor.resume(), "i");

        // A streak long enough stops the pass, saved before its first failure.
        cursor.read("k".into());
        let mut stop = false;
        for index in 0..FAILURE_STREAK {
            stop = cursor.failed(format!("l{index:02}"));
            assert_eq!(stop, index + 1 == FAILURE_STREAK);
        }
        assert!(stop);
        assert_eq!(cursor.resume(), "k");
    }

    #[tokio::test]
    async fn a_library_root_is_reachable_when_it_holds_something() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("library");
        assert!(!library_root_reachable(&root).await);
        std::fs::create_dir(&root).unwrap();
        // An empty folder: a disk not mounted on its mount point.
        assert!(!library_root_reachable(&root).await);
        std::fs::write(root.join("photo.jpg"), b"x").unwrap();
        assert!(library_root_reachable(&root).await);
    }

    /// A library of files in a folder: a photo whose file is there says south and west.
    struct FolderIo {
        root: std::path::PathBuf,
        /// Removes the folder before this read (counted from 1).
        gone_at_read: Option<usize>,
        reads: std::sync::Mutex<usize>,
        corrected: std::sync::Mutex<Vec<String>>,
    }

    impl FolderIo {
        fn new(root: std::path::PathBuf, gone_at_read: Option<usize>) -> Self {
            Self {
                root,
                gone_at_read,
                reads: Default::default(),
                corrected: Default::default(),
            }
        }
    }

    #[async_trait]
    impl GpsRepairIo for FolderIo {
        async fn usable(&self) -> bool {
            true
        }
        async fn source_reachable(&self) -> bool {
            library_root_reachable(&self.root).await
        }
        async fn read_gps(&self, media_id: &str) -> RsResult<ExifGpsRead> {
            let reads = {
                let mut reads = self.reads.lock().unwrap();
                *reads += 1;
                *reads
            };
            if self.gone_at_read == Some(reads) {
                std::fs::remove_dir_all(&self.root).unwrap();
            }
            if self.root.join(media_id).exists() {
                Ok(ExifGpsRead::Read(gps(-46.5, -1.8)))
            } else {
                Err(crate::plugins::sources::error::SourcesError::NotFound(None).into())
            }
        }
        async fn pause(&self) {}
        async fn corrected(&self, media_ids: &[String]) {
            self.corrected
                .lock()
                .unwrap()
                .extend(media_ids.iter().cloned());
        }
    }

    /// A library database with its marker and 30 photos stored at 46.5, 1.8 (`m00` to
    /// `m29`), and a folder holding the files of `files` of them and one other file.
    async fn library(files: std::ops::Range<usize>) -> (SqliteLibraryStore, tempfile::TempDir) {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        let rows: Vec<String> = (0..30)
            .map(|i| format!("('m{i:02}', 'm{i:02}.jpg', 'photo', 'image/jpeg', 46.5, 1.8)"))
            .collect();
        store
            .execute_test_batch(format!(
                "INSERT INTO gps_repair_pending (after) VALUES ('');
                 INSERT INTO medias (id, name, type, mimetype, lat, long) VALUES {};",
                rows.join(", ")
            ))
            .await;
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("library");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join(".redseat"), b"").unwrap();
        for i in files {
            std::fs::write(root.join(format!("m{i:02}")), b"").unwrap();
        }
        (store, folder)
    }

    /// The photos no longer positive: those the pass corrected.
    async fn corrected_ids(store: &SqliteLibraryStore) -> Vec<String> {
        let left: Vec<String> = store
            .gps_repair_candidates(String::new(), 100)
            .await
            .unwrap()
            .into_iter()
            .map(|candidate| candidate.id)
            .collect();
        (0..30)
            .map(|i| format!("m{i:02}"))
            .filter(|id| !left.contains(id))
            .collect()
    }

    #[tokio::test]
    async fn a_library_whose_folder_is_gone_keeps_its_marker() {
        let (store, folder) = library(0..30).await;
        let root = folder.path().join("library");
        std::fs::remove_dir_all(&root).unwrap();
        let io = FolderIo::new(root, None);
        let outcome = run_gps_repair(&store, &io, "Photos", String::new()).await;
        assert_eq!(outcome.unwrap(), GpsRepairOutcome::Stopped);
        assert_eq!(
            store.gps_repair_cursor().await.unwrap().as_deref(),
            Some("")
        );
        assert_eq!(*io.reads.lock().unwrap(), 0);
        assert!(corrected_ids(&store).await.is_empty());
    }

    #[tokio::test]
    async fn a_folder_gone_during_the_pass_passes_nothing_over() {
        // Gone before the 4th read: the 20 missing files that follow stop the pass.
        let (store, folder) = library(0..30).await;
        let io = FolderIo::new(folder.path().join("library"), Some(4));
        let outcome = run_gps_repair(&store, &io, "Photos", String::new()).await;
        assert_eq!(outcome.unwrap(), GpsRepairOutcome::Stopped);
        assert_eq!(
            store.gps_repair_cursor().await.unwrap().as_deref(),
            Some("m02")
        );
        assert_eq!(corrected_ids(&store).await, ["m00", "m01", "m02"]);
        assert_eq!(*io.corrected.lock().unwrap(), ["m00", "m01", "m02"]);

        // Gone before the 26th: fewer than 20 left, the pass still stops before them.
        let (store, folder) = library(0..30).await;
        let io = FolderIo::new(folder.path().join("library"), Some(26));
        let outcome = run_gps_repair(&store, &io, "Photos", String::new()).await;
        assert_eq!(outcome.unwrap(), GpsRepairOutcome::Stopped);
        assert_eq!(
            store.gps_repair_cursor().await.unwrap().as_deref(),
            Some("m24")
        );
        assert_eq!(corrected_ids(&store).await.len(), 25);
    }

    #[tokio::test]
    async fn missing_files_of_a_reachable_folder_are_passed_over() {
        let (store, folder) = library(25..30).await;
        let io = FolderIo::new(folder.path().join("library"), None);
        let outcome = run_gps_repair(&store, &io, "Photos", String::new()).await;
        assert_eq!(outcome.unwrap(), GpsRepairOutcome::Done);
        assert_eq!(store.gps_repair_cursor().await.unwrap(), None);
        assert_eq!(
            corrected_ids(&store).await,
            ["m25", "m26", "m27", "m28", "m29"]
        );
    }

    #[test]
    fn what_each_library_reads() {
        let library = |source: &str, crypt: Option<bool>| ServerLibrary {
            source: source.to_string(),
            crypt,
            ..Default::default()
        };
        assert_eq!(
            GpsRepairReach::of(&library("PathProvider", None)),
            GpsRepairReach::Local
        );
        assert_eq!(
            GpsRepairReach::of(&library("PluginProvider", Some(false))),
            GpsRepairReach::Remote
        );
        assert_eq!(
            GpsRepairReach::of(&library("PathProvider", Some(true))),
            GpsRepairReach::None
        );
        assert_eq!(
            GpsRepairReach::of(&library("virtual", None)),
            GpsRepairReach::None
        );
    }
}
