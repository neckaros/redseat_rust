//! How far conversions are, and their time left. See docs/MEDIA_FILES.md "Video
//! conversions".

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use rs_plugin_common_interfaces::video::{RsVideoTranscodeJobStatus, RsVideoTranscodeStatus};

use crate::domain::media::ConvertProgress;

/// How far a step must have moved before its time left is told.
const MIN_MOVED: f64 = 0.01;

/// The time left of the conversions running, from how fast their percent moves. Counted
/// for each step alone (downloading, measuring, converting): each has its own speed, and
/// its percent starts from 0.
#[derive(Debug, Default)]
pub struct ConvertTimesLeft(Mutex<HashMap<String, Step>>);

/// The step a conversion is at, from the first progress seen of it.
#[derive(Debug)]
struct Step {
    status: RsVideoTranscodeStatus,
    measuring: bool,
    since: Instant,
    from: f64,
    last: f64,
}

impl ConvertTimesLeft {
    /// Gives `progress` its time left, once known, unless its converter told it.
    pub fn fill(&self, progress: &mut ConvertProgress) {
        self.fill_at(progress, Instant::now());
    }

    fn fill_at(&self, progress: &mut ConvertProgress, now: Instant) {
        let mut steps = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if progress.done || !is_running(&progress.status) {
            steps.remove(&progress.id);
            return;
        }
        let percent = progress.percent;
        let start = || Step {
            status: progress.status.clone(),
            measuring: progress.measuring,
            since: now,
            from: percent,
            last: percent,
        };
        let step = steps.entry(progress.id.clone()).or_insert_with(start);
        // Another step, or the same one started again (a converter trying another way).
        if step.status != progress.status
            || step.measuring != progress.measuring
            || percent < step.last
        {
            *step = start();
        }
        step.last = percent;
        let moved = percent - step.from;
        if progress.remaining_secondes.is_none() && moved >= MIN_MOVED {
            let elapsed = now.duration_since(step.since).as_secs_f64();
            progress.remaining_secondes = Some((elapsed / moved * (1.0 - percent)) as u64);
        }
    }
}

fn is_running(status: &RsVideoTranscodeStatus) -> bool {
    matches!(
        status,
        RsVideoTranscodeStatus::Downloading | RsVideoTranscodeStatus::Processing
    )
}

/// How far a plugin's job is, from 0 to 1. Older services count from 0 to 100: past 1, it
/// is divided by 100. A 1 is the end for a service, 1% for an older one: it is read as 1%
/// while the job runs and was not past it (`previous`, how far its step was at the last
/// read, 0 for a new step).
pub fn plugin_job_progress(job: &RsVideoTranscodeJobStatus, previous: f64) -> f64 {
    let progress = job.progress as f64;
    if progress > 1.0 || (progress == 1.0 && is_running(&job.status) && previous <= 0.01) {
        (progress / 100.0).clamp(0.0, 1.0)
    } else {
        progress.clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    use RsVideoTranscodeStatus::{Completed, Downloading, Processing, Queued};

    /// The time left told for progresses of one conversion: (seconds, status, measuring,
    /// percent).
    fn times_left(events: &[(u64, RsVideoTranscodeStatus, bool, f64)]) -> Vec<Option<u64>> {
        let (times, start) = (ConvertTimesLeft::default(), Instant::now());
        let told = events
            .iter()
            .map(|(at, status, measuring, percent)| {
                let mut progress = ConvertProgress {
                    id: "job".to_string(),
                    status: status.clone(),
                    measuring: *measuring,
                    percent: *percent,
                    ..Default::default()
                };
                times.fill_at(&mut progress, start + Duration::from_secs(*at));
                progress.remaining_secondes
            })
            .collect();
        let ended = events
            .last()
            .is_some_and(|(_, status, ..)| !is_running(status));
        assert_eq!(times.0.lock().unwrap().is_empty(), ended);
        told
    }

    #[test]
    fn each_step_has_its_own_time_left() {
        assert_eq!(
            times_left(&[
                (0, Processing, true, 0.0),
                (10, Processing, true, 0.25),
                (100, Queued, false, 0.0),
                (110, Downloading, false, 0.0),
                (120, Downloading, false, 0.5),
                (200, Processing, false, 0.0),
                (201, Processing, false, 0.005),
                (300, Processing, false, 0.25),
                (600, Completed, false, 1.0),
            ]),
            [
                None,
                Some(30),
                None,
                None,
                Some(10),
                None,
                None,
                Some(300),
                None
            ]
        );
    }

    #[test]
    fn a_job_seen_midway_or_started_again_counts_from_there() {
        assert_eq!(
            times_left(&[
                (0, Processing, false, 0.5),
                (50, Processing, false, 0.75),
                (60, Processing, false, 0.0),
                (70, Processing, false, 0.5),
            ]),
            [None, Some(50), None, Some(10)]
        );
    }

    #[test]
    fn the_time_left_told_by_the_converter_is_kept() {
        let (times, start) = (ConvertTimesLeft::default(), Instant::now());
        for percent in [0.0, 0.5] {
            let mut progress = ConvertProgress {
                status: Processing,
                percent,
                remaining_secondes: Some(7),
                ..Default::default()
            };
            times.fill_at(&mut progress, start + Duration::from_secs(60));
            assert_eq!(progress.remaining_secondes, Some(7));
        }
    }

    #[test]
    fn a_plugin_counting_to_100_is_not_done_at_1() {
        let read = |status, progress, previous| {
            let job = RsVideoTranscodeJobStatus {
                status,
                progress,
                ..Default::default()
            };
            (plugin_job_progress(&job, previous) * 1000.0).round() / 1000.0
        };
        assert_eq!(read(Processing, 1.0, 0.0), 0.01);
        assert_eq!(read(Processing, 1.0, 0.01), 0.01);
        assert_eq!(read(Processing, 2.0, 0.01), 0.02);
        assert_eq!(read(Processing, 100.0, 0.99), 1.0);
        // From 0 to 1.
        assert_eq!(read(Processing, 0.42, 0.4), 0.42);
        assert_eq!(read(Processing, 1.0, 0.98), 1.0);
        assert_eq!(read(Completed, 1.0, 0.0), 1.0);
    }
}
