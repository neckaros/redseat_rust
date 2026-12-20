//! The one-time repair of photo positions whose hemisphere was lost: before this
//! version the EXIF read ignored `GPSLatitudeRef` and `GPSLongitudeRef`, so a photo
//! taken south of the equator or west of Greenwich got a positive latitude or
//! longitude. The database cannot tell such a position from a real one, so the pass
//! reads the position of each photo again from its file, without decoding the picture.
//! See `docs/MAP.md` "Positions of photos read before".

use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;

use crate::{
    domain::{library::ServerLibrary, media::FileType},
    error::RsResult,
    routes::mw_range::RangeDefinition,
    tools::{
        file_tools::file_type_from_mime_or_filename,
        image_tools::{ExifGps, ExifGpsRead, read_exif_gps},
        log::{LogServiceType, log_error, log_info},
    },
};

use super::{ModelController, medias::MediaFileQuery, users::ConnectedUser};

/// Medias read from the database at a time; the pass resumes after the last batch
/// done (a restart checks at most this many again).
const BATCH: usize = 200;
/// Bytes read first: the EXIF block of a JPEG is in its first 64 KB, that of a photo's
/// HEIC almost always near its start.
const PREFIX: u64 = 128 * 1024;
/// Pause after each file of a library on a remote source (a plugin): at most a few
/// small ranged reads a second.
const REMOTE_PAUSE: Duration = Duration::from_millis(250);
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

impl ModelController {
    /// Repairs the positions of one library's photos, resuming where an earlier pass
    /// stopped. Corrected medias get `medias` events (`Updated`), up to 100 a event.
    pub async fn repair_library_gps(&self, library_id: &str) -> RsResult<GpsRepairOutcome> {
        let store = self.store.get_library_store(library_id)?;
        let Some(mut cursor) = store.gps_repair_cursor().await? else {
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

        let started = Instant::now();
        let mut last_log = Instant::now();
        let (mut checked, mut corrected, mut failed) = (0usize, 0usize, 0usize);
        let mut streak = 0usize;
        // The cursor to save when a failure streak stops the pass: the media before
        // the streak's first failure, so that its medias are tried again.
        let mut before_streak = cursor.clone();
        let user = ConnectedUser::ServerAdmin;
        loop {
            let candidates = store.gps_repair_candidates(cursor.clone(), BATCH).await?;
            if candidates.is_empty() {
                store.finish_gps_repair().await?;
                break;
            }
            let mut corrected_ids = Vec::new();
            for candidate in candidates {
                let usable = self.cache_get_library(library_id).await.is_some()
                    && self
                        .ensure_library_encryption_readable(library_id)
                        .await
                        .is_ok()
                    && !self.scheduler.is_cancelled().await;
                if !usable {
                    store.set_gps_repair_cursor(cursor).await?;
                    self.send_media_update_events(library_id, &corrected_ids, &user)
                        .await;
                    return Ok(GpsRepairOutcome::Stopped);
                }
                let kind = file_type_from_mime_or_filename(
                    candidate.mimetype.as_deref().unwrap_or_default(),
                    &candidate.name,
                );
                if kind == FileType::Photo {
                    checked += 1;
                    match self.read_media_gps(library_id, &candidate.id, reach).await {
                        Ok(read) => {
                            streak = 0;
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
                        }
                        Err(error) => {
                            failed += 1;
                            if streak == 0 {
                                before_streak = cursor.clone();
                            }
                            streak += 1;
                            if streak >= FAILURE_STREAK {
                                log_error(
                                    LogServiceType::Scheduler,
                                    format!(
                                        "Photo positions of library {}: stopped after {} files it could not read, tried again later (last: {}: {:#})",
                                        library.name, streak, candidate.id, error
                                    ),
                                );
                                store.set_gps_repair_cursor(before_streak).await?;
                                self.send_media_update_events(library_id, &corrected_ids, &user)
                                    .await;
                                return Ok(GpsRepairOutcome::Stopped);
                            }
                        }
                    }
                    if reach == GpsRepairReach::Remote {
                        tokio::time::sleep(REMOTE_PAUSE).await;
                    }
                }
                cursor = candidate.id;
            }
            store.set_gps_repair_cursor(cursor.clone()).await?;
            self.send_media_update_events(library_id, &corrected_ids, &user)
                .await;
            if last_log.elapsed() >= PROGRESS_LOG_INTERVAL {
                last_log = Instant::now();
                log_info(
                    LogServiceType::Scheduler,
                    format!(
                        "Photo positions of library {}: {} photos checked, {} corrected",
                        library.name, checked, corrected
                    ),
                );
            }
        }
        if checked > 0 {
            log_info(
                LogServiceType::Scheduler,
                format!(
                    "Photo positions of library {} checked in {}s: {} photos, {} corrected, {} not readable",
                    library.name,
                    started.elapsed().as_secs(),
                    checked,
                    corrected,
                    failed
                ),
            );
        }
        Ok(GpsRepairOutcome::Done)
    }

    /// Reads only the position in a media's EXIF: the start of its file, then for a
    /// local library the whole file when the EXIF block lies further.
    async fn read_media_gps(
        &self,
        library_id: &str,
        media_id: &str,
        reach: GpsRepairReach,
    ) -> RsResult<ExifGpsRead> {
        let prefix = self
            .read_media_bytes(
                library_id,
                media_id,
                Some(RangeDefinition {
                    start: Some(0),
                    end: Some(PREFIX - 1),
                }),
            )
            .await?;
        let read = read_exif_gps(&prefix);
        // A file shorter than the prefix was read whole.
        if read != ExifGpsRead::Truncated
            || reach != GpsRepairReach::Local
            || (prefix.len() as u64) < PREFIX
        {
            return Ok(read);
        }
        let whole = self.read_media_bytes(library_id, media_id, None).await?;
        Ok(read_exif_gps(&whole))
    }

    /// The bytes of a media's file (decrypted for a library with a password), at most
    /// those of `range`.
    async fn read_media_bytes(
        &self,
        library_id: &str,
        media_id: &str,
        range: Option<RangeDefinition>,
    ) -> RsResult<Vec<u8>> {
        let user = ConnectedUser::ServerAdmin;
        let limit = range
            .as_ref()
            .and_then(|range| Some(range.end? + 1 - range.start.unwrap_or(0)))
            .unwrap_or(u64::MAX);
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
        reader.stream.take(limit).read_to_end(&mut bytes).await?;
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
