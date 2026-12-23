//! Target quality of a conversion (`VideoConvertRequest::vmaf`): the highest `crf` whose
//! encode keeps a VMAF score against the source, measured on a few samples of the video.
//! See docs/MEDIA_FILES.md "Target quality (`vmaf`)".

use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use redseat_log::{LogServiceType, log_info, log_warn};
use rs_plugin_common_interfaces::RsVideoCodec;
use rs_plugin_common_interfaces::video::VideoConvertRequest;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use crate::{
    FFMPEG_LOCK, FFPROBE_LOCK, NvencSupport, VideoCommandBuilder, VideoToolsError,
    VideoToolsResult, default_crf, nvenc_support, probe_video_until, without_query,
};

/// Samples of a video long enough to have several.
pub const SAMPLE_COUNT: usize = 4;
/// Length of a sample, in seconds.
pub const SAMPLE_SECONDS: f64 = 4.0;
/// A video shorter than this (seconds) is measured whole, as one sample.
pub const SHORT_VIDEO_SECONDS: f64 = 20.0;
/// The most the samples cut for another machine may last together, in seconds: each
/// starts at the keyframe before its place, far before it in a video with few of them.
const MAX_CUT_SECONDS: f64 = 60.0;
/// Sources whose picture is larger than 1080p (shorter side above this) are scored with
/// the 4K model.
const MODEL_4K_ABOVE_LINES: u32 = 1080;

/// Refuses a request the server can't convert: a `min_gain` outside [0, 100], a `vmaf`
/// outside (0, 100], and, for a conversion of the server (`plugin` false), a `vmaf` on
/// anything but a plain re-encode (H.264, H.265 or AV1, the picture unchanged), the only
/// conversion its samples can measure. A plugin gets any other request as it is, not
/// measured.
pub fn check_request(request: &VideoConvertRequest, plugin: bool) -> VideoToolsResult<()> {
    if let Some(gain) = request.min_gain
        && !(0.0..=100.0).contains(&gain)
    {
        return Err(VideoToolsError::InvalidParams(format!("minGain: {gain}")));
    }
    let Some(target) = request.vmaf else {
        return Ok(());
    };
    if !(target > 0.0 && target <= 100.0) {
        return Err(VideoToolsError::InvalidParams(format!("vmaf: {target}")));
    }
    if !plugin && !is_plain_reencode(request) {
        return Err(VideoToolsError::InvalidParams(
            "vmaf: not a plain re-encode".into(),
        ));
    }
    Ok(())
}

/// A conversion to H.264, H.265 or AV1 that keeps the picture as it is (size, crop,
/// frame rate, overlays, texts, cut): its samples compare frame to frame with the source.
pub fn is_plain_reencode(request: &VideoConvertRequest) -> bool {
    request
        .codec
        .as_ref()
        .is_some_and(|c| crf_range(c).is_some())
        && request.width.is_none()
        && request.height.is_none()
        && request.crop_width.is_none()
        && request.crop_height.is_none()
        && request.aspect_ratio.is_none()
        && request.framerate.is_none()
        && request.overlay.is_none()
        && request.texts.as_ref().is_none_or(|t| t.is_empty())
        && request.intervals.is_empty()
}

/// The `crf` (`cq` for NVENC) values the search tries for `codec`: from near transparent
/// to the encoder's end of scale (x264, x265, h264_nvenc and hevc_nvenc are on a 0-51
/// scale, SVT-AV1 and av1_nvenc on 0-63), so a low target (a small file for phones) is
/// reached too.
/// `None` for a codec the search doesn't handle.
pub fn crf_range(codec: &RsVideoCodec) -> Option<RangeInclusive<u16>> {
    match codec {
        RsVideoCodec::H264 | RsVideoCodec::H265 => Some(16..=51),
        RsVideoCodec::AV1 => Some(16..=63),
        _ => None,
    }
}

/// Where the samples of a video of `duration` seconds are, as (start, length) in
/// seconds: [`SAMPLE_COUNT`] samples of [`SAMPLE_SECONDS`] centered at 1/8, 3/8, 5/8 and
/// 7/8 of the video, or the whole video, one sample, when shorter than
/// [`SHORT_VIDEO_SECONDS`].
pub fn sample_windows(duration: f64) -> Vec<(f64, f64)> {
    if duration < SHORT_VIDEO_SECONDS {
        return vec![(0.0, duration)];
    }
    (0..SAMPLE_COUNT)
        .map(|i| {
            let center = duration * (2 * i + 1) as f64 / (2 * SAMPLE_COUNT) as f64;
            ((center - SAMPLE_SECONDS / 2.0).max(0.0), SAMPLE_SECONDS)
        })
        .collect()
}

/// The `crf` chosen and every score measured: per `crf` tried, each sample's mean VMAF.
#[derive(Debug, Clone, PartialEq)]
pub struct CrfChoice {
    pub crf: u16,
    /// Whether `crf` keeps the target; false when none scored does (`crf` is then the
    /// lowest of the range, or the best guess of [`search_crf_within`]).
    pub passed: bool,
    pub scores: BTreeMap<u16, Vec<f64>>,
    /// Whether the samples were encoded by the GPU ([`find_crf`]): `crf` is on that
    /// encoder's scale.
    pub hardware: bool,
}

/// Fall of the worst sample's VMAF per `crf` step assumed while a single `crf` is
/// measured (then the measured slope is used): near the targets, real videos lose about
/// 0.9 to 1.6 points per `crf`.
const ASSUMED_SLOPE: f64 = 1.0;
/// The target the encoders' default `crf` keeps about: the search starts one `crf` higher
/// per point of target below it, one lower per point above ([`start_crf`]).
const DEFAULT_CRF_TARGET: f64 = 95.0;
/// `crf` values scored at most by a search.
pub const MAX_CANDIDATES: usize = 8;
/// Guesses by interpolation before the search halves its interval instead (scores too
/// noisy to interpolate).
const MAX_INTERPOLATIONS: usize = 4;
/// A slope flatter than this (VMAF per `crf`) is not interpolated: halving instead.
const MIN_SLOPE: f64 = 0.05;

/// When a search stops before the boundary is known.
#[derive(Debug, Clone, Copy)]
pub struct SearchLimits {
    /// `crf` values scored at most.
    pub candidates: usize,
    /// A `crf` whose worst sample keeps the target by less than this is good enough: 0
    /// looks for the highest.
    pub close: f64,
}

/// Highest `crf` keeping `target` below the lowest failing one, and that lowest failing
/// one, among the worst sample scores `worst` measured.
fn bracket(worst: &BTreeMap<u16, f64>, target: f64) -> (Option<u16>, Option<u16>) {
    let failing = worst
        .iter()
        .filter(|(_, score)| **score < target)
        .map(|(crf, _)| *crf)
        .min();
    let passing = worst
        .iter()
        .filter(|(crf, score)| **score >= target && failing.is_none_or(|f| **crf < f))
        .map(|(crf, _)| *crf)
        .max();
    (passing, failing)
}

/// Where the search for `target` starts in `range`: the encoder's `default` `crf` moved by
/// the distance of `target` to [`DEFAULT_CRF_TARGET`] at [`ASSUMED_SLOPE`] (VMAF 85 from
/// 10 `crf` above the default), so the first guess lands near the answer.
pub fn start_crf(default: u16, target: f64, range: &RangeInclusive<u16>) -> u16 {
    let start = default as f64 + ((DEFAULT_CRF_TARGET - target) / ASSUMED_SLOPE).round();
    start.clamp(*range.start() as f64, *range.end() as f64) as u16
}

/// The next `crf` to score, from the worst sample score of each `crf` scored (`worst`),
/// or `None` once the boundary is known: the highest passing `crf` next to the lowest
/// failing one, or an end of the range reached. The first is `start`; then the crossing
/// of the target is guessed by a line through the two scores nearest the target (one
/// score and [`ASSUMED_SLOPE`] at first), kept between the highest passing and the lowest
/// failing `crf`; or, without `interpolate`, with too flat a slope, or when the line
/// points beyond a passing and a failing `crf` with more than 5 `crf` left between (a
/// curved score: guessing on would creep one `crf` at a time), the middle of what is left.
pub fn next_candidate(
    worst: &BTreeMap<u16, f64>,
    range: &RangeInclusive<u16>,
    start: u16,
    target: f64,
    interpolate: bool,
) -> Option<u16> {
    let (first, last) = (*range.start() as i64, *range.end() as i64);
    if worst.is_empty() {
        return Some(start.clamp(*range.start(), *range.end()));
    }
    let (passing, failing) = bracket(worst, target);
    let low = passing.map_or(first, |crf| crf as i64 + 1);
    let high = failing.map_or(last, |crf| crf as i64 - 1);
    if low > high {
        return None;
    }
    // The two scores nearest the target, the nearest first: far ones would bend the line
    // (VMAF falls faster as `crf` rises).
    let mut points: Vec<(f64, f64)> = worst.iter().map(|(c, s)| (*c as f64, *s)).collect();
    points.sort_by(|a, b| (a.1 - target).abs().total_cmp(&(b.1 - target).abs()));
    points.truncate(2);
    let slope = match points.as_slice() {
        [(c1, s1), (c2, s2)] => (s1 - s2) / (c2 - c1),
        _ => ASSUMED_SLOPE,
    };
    let middle = low + (high - low) / 2;
    let guess = if interpolate && slope.is_finite() && slope >= MIN_SLOPE {
        let (crf, score) = points[0];
        let guess = (crf + (score - target) / slope).floor();
        let bracketed = passing.is_some() && failing.is_some();
        if bracketed && (guess < low as f64 || guess > high as f64) && high - low > 4 {
            middle
        } else {
            guess.clamp(low as f64, high as f64) as i64
        }
    } else {
        middle
    };
    Some(guess.clamp(low, high) as u16)
}

/// The highest `crf` of `range` whose samples all keep `target` (`score` gives each
/// sample's mean VMAF at a `crf`), from `start` ([`start_crf`]), guessed from the
/// scores ([`next_candidate`]): VMAF falls smoothly as `crf` rises, so a few `crf` values
/// are scored, at most [`MAX_CANDIDATES`]. None passing gives the lowest of the range. An
/// error of `score` stops the search.
pub async fn search_crf<F, Fut>(
    range: RangeInclusive<u16>,
    start: u16,
    target: f64,
    score: F,
) -> VideoToolsResult<CrfChoice>
where
    F: FnMut(u16) -> Fut,
    Fut: Future<Output = VideoToolsResult<Vec<f64>>>,
{
    let limits = SearchLimits {
        candidates: MAX_CANDIDATES,
        close: 0.0,
    };
    let lowest = *range.start();
    let mut choice = search_crf_within(range, start, target, limits, score).await?;
    if !choice.passed {
        choice.crf = lowest;
    }
    Ok(choice)
}

/// [`search_crf`] within `limits`. Stopped by them before one passes, it gives the next
/// `crf` it would score: the best guess, not measured.
pub async fn search_crf_within<F, Fut, E>(
    range: RangeInclusive<u16>,
    start: u16,
    target: f64,
    limits: SearchLimits,
    mut score: F,
) -> Result<CrfChoice, E>
where
    F: FnMut(u16) -> Fut,
    Fut: Future<Output = Result<Vec<f64>, E>>,
{
    let mut scores: BTreeMap<u16, Vec<f64>> = BTreeMap::new();
    let mut worst: BTreeMap<u16, f64> = BTreeMap::new();
    while scores.len() < limits.candidates {
        // The first guess comes from `start`, not an interpolation.
        let interpolate = scores.len() <= MAX_INTERPOLATIONS;
        let Some(crf) = next_candidate(&worst, &range, start, target, interpolate) else {
            break;
        };
        let measured = score(crf).await?;
        let lowest = if measured.is_empty() || measured.iter().any(|s| s.is_nan()) {
            f64::NEG_INFINITY
        } else {
            measured.iter().copied().fold(f64::INFINITY, f64::min)
        };
        worst.insert(crf, lowest);
        scores.insert(crf, measured);
        if lowest >= target && lowest < target + limits.close {
            break;
        }
    }
    let (passing, _) = bracket(&worst, target);
    let crf = passing
        .or_else(|| next_candidate(&worst, &range, start, target, true))
        .unwrap_or(*range.start());
    Ok(CrfChoice {
        crf,
        passed: passing.is_some(),
        scores,
        hardware: false,
    })
}

static LIBVMAF: OnceCell<bool> = OnceCell::const_new();

/// Whether FFmpeg has the `libvmaf` filter, looked once (not kept while FFmpeg can't run
/// or fails).
pub async fn libvmaf_available() -> bool {
    LIBVMAF
        .get_or_try_init(|| async {
            let _lock = FFMPEG_LOCK.read().await;
            let out = Command::new(VideoCommandBuilder::get_ffmpeg_path())
                .args(["-hide_banner", "-filters"])
                .stdin(Stdio::null())
                .output()
                .await?;
            if !out.status.success() {
                return Err(std::io::Error::other("ffmpeg -filters failed"));
            }
            let filters = String::from_utf8_lossy(&out.stdout);
            Ok::<_, std::io::Error>(
                filters
                    .lines()
                    .any(|line| line.split_whitespace().nth(1) == Some("libvmaf")),
            )
        })
        .await
        .copied()
        .unwrap_or(false)
}

/// The VMAF model for a picture of `width` x `height`: the 4K model above 1080p, scored
/// at the source's own size, never downscaled (that would hide the loss of fine detail a
/// 4K screen shows).
pub fn vmaf_model(width: u32, height: u32) -> &'static str {
    if width.min(height) > MODEL_4K_ABOVE_LINES {
        "vmaf_4k_v0.6.1"
    } else {
        "vmaf_v0.6.1"
    }
}

/// Removes its folder ([`Self::remove`], or when dropped): the samples go whatever ends
/// the search.
struct WorkDir(PathBuf);

impl WorkDir {
    async fn remove(self) {
        let _ = tokio::fs::remove_dir_all(&self.0).await;
        std::mem::forget(self);
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `source` for an FFmpeg run in another folder: a path made absolute, an `http` URL as
/// it is.
fn absolute_source(source: &str) -> VideoToolsResult<String> {
    if source.starts_with("http://") || source.starts_with("https://") {
        return Ok(source.to_string());
    }
    let path = std::path::absolute(source)?;
    Ok(path
        .to_str()
        .ok_or(VideoToolsError::Message(format!(
            "vmaf: source path {path:?}"
        )))?
        .to_string())
}

/// Finds the `crf` of a conversion of `source` to `codec` keeping `target`: each sample
/// encoded with the conversion's own settings ([`VideoCommandBuilder::set_video_codec`])
/// and scored against the source, in `work_dir` (created, then removed); the next sample
/// is encoded while one is scored. `source` is a file or an `http` URL. Stops once
/// `cancel` is cancelled.
pub async fn find_crf(
    source: &str,
    codec: &RsVideoCodec,
    target: f64,
    work_dir: &Path,
    cancel: &CancellationToken,
    on_progress: &(dyn Fn(f64) + Send + Sync),
) -> VideoToolsResult<CrfChoice> {
    let range =
        crf_range(codec).ok_or(VideoToolsError::InvalidParams(format!("vmaf: {codec:?}")))?;
    let source = absolute_source(source)?;
    let source = source.as_str();
    let work_dir = std::path::absolute(work_dir)?;
    let probe = probe_video_until(source, cancel).await?;
    // The stream the conversion encodes, sampled and scored.
    let video = probe
        .converted_video_stream()
        .ok_or(VideoToolsError::Message("vmaf: no video stream".into()))?;
    let duration = probe
        .stream_duration(video)
        .filter(|d| *d > 0.0)
        .ok_or(VideoToolsError::Message("vmaf: unknown duration".into()))?;
    let stream = video.index;
    let model = vmaf_model(video.width.unwrap_or(0), video.height.unwrap_or(0));
    let windows = sample_windows(duration);
    let nvenc = nvenc_support().await;
    let start = start_crf(default_crf(codec, &nvenc), target, &range);
    // An NVENC encode reads the samples decoded by the GPU (NVDEC), in the pixel format
    // the encoder gets; back to the CPU for good once that fails (a source NVDEC can't
    // decode, like 4:4:4 or 10-bit H.264).
    let gpu_format = match codec {
        RsVideoCodec::H265 if nvenc.hevc_10bit => "p010le",
        RsVideoCodec::AV1 => "p010le",
        _ => "nv12",
    };
    let gpu_decode = AtomicBool::new(nvenc.encodes(codec));

    tokio::fs::create_dir_all(&work_dir).await?;
    let work = WorkDir(work_dir);
    let started = std::time::Instant::now();
    let sampler = Sampler {
        source,
        codec,
        nvenc,
        work_dir: &work.0,
        cancel,
        stream,
        gpu_format,
        gpu_decode: &gpu_decode,
    };
    let progress = SearchProgress::new(windows.len(), on_progress);
    let (windows_ref, sampler_ref, progress_ref) = (&windows, &sampler, &progress);
    let searched = search_crf(range, start, target, |crf| async move {
        let candidate_started = std::time::Instant::now();
        let candidate = progress_ref.candidate_started();
        let mut scores = Vec::with_capacity(windows_ref.len());
        let mut encoded = sampler_ref.encode(crf, 0, windows_ref[0]).await;
        for index in 0..windows_ref.len() {
            let sample = encoded?;
            let scoring = sampler_ref.score(&sample, windows_ref[index], model);
            let (score, next) = match windows_ref.get(index + 1) {
                Some(window) => {
                    let (score, next) =
                        tokio::join!(scoring, sampler_ref.encode(crf, index + 1, *window));
                    (score, Some(next))
                }
                None => (scoring.await, None),
            };
            let _ = tokio::fs::remove_file(&sample).await;
            scores.push(score?);
            progress_ref.sample_scored(candidate);
            match next {
                Some(next) => encoded = next,
                None => break,
            }
        }
        log_info(
            LogServiceType::Other,
            format!(
                "VMAF of crf {crf}: {scores:?} in {:.1}s",
                candidate_started.elapsed().as_secs_f64()
            ),
        );
        Ok(scores)
    })
    .await;
    work.remove().await;
    let mut choice = searched?;
    choice.hardware = nvenc.encodes(codec);
    log_info(
        LogServiceType::Other,
        format!(
            "VMAF {target}: crf {} ({}) in {:.1}s with {model}, {} samples, {} crf scored",
            choice.crf,
            if choice.passed {
                "kept"
            } else {
                "none kept it"
            },
            started.elapsed().as_secs_f64(),
            windows.len(),
            choice.scores.len()
        ),
    );
    Ok(choice)
}

/// How many `crf` a search usually scores: what its progress counts on until it scores
/// more.
const EXPECTED_CANDIDATES: usize = 3;

/// The progress of a search, told as samples scored out of those it expects to score:
/// [`EXPECTED_CANDIDATES`] `crf` of every sample, more once it scores more. An estimate
/// that never goes back (it waits instead) and never reaches 1 (the search ends first).
struct SearchProgress<'a> {
    samples_per_crf: usize,
    candidates: AtomicUsize,
    scored: AtomicUsize,
    told: Mutex<f64>,
    on_progress: &'a (dyn Fn(f64) + Send + Sync),
}

impl<'a> SearchProgress<'a> {
    fn new(samples_per_crf: usize, on_progress: &'a (dyn Fn(f64) + Send + Sync)) -> Self {
        Self {
            samples_per_crf: samples_per_crf.max(1),
            candidates: AtomicUsize::new(0),
            scored: AtomicUsize::new(0),
            told: Mutex::new(0.0),
            on_progress,
        }
    }

    /// A `crf` starts being scored: its number, from 1.
    fn candidate_started(&self) -> usize {
        self.candidates.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// A sample of the `candidate`-th `crf` was scored.
    fn sample_scored(&self, candidate: usize) {
        let scored = self.scored.fetch_add(1, Ordering::Relaxed) + 1;
        let fraction = search_fraction(scored, candidate, self.samples_per_crf);
        let told = {
            let Ok(mut told) = self.told.lock() else {
                return;
            };
            if fraction <= *told {
                return;
            }
            *told = fraction;
            fraction
        };
        (self.on_progress)(told);
    }
}

/// How far a search is once `scored` samples are scored, the `candidate`-th `crf` being
/// scored: out of [`EXPECTED_CANDIDATES`] `crf` (or `candidate`, when more) of
/// `samples_per_crf` samples, below 1.
fn search_fraction(scored: usize, candidate: usize, samples_per_crf: usize) -> f64 {
    let expected = samples_per_crf * candidate.max(EXPECTED_CANDIDATES);
    (scored as f64 / expected as f64).min(0.99)
}

/// Encodes and scores the samples of a search.
struct Sampler<'a> {
    source: &'a str,
    codec: &'a RsVideoCodec,
    /// What the search found NVENC can do: every sample uses the same encoder.
    nvenc: NvencSupport,
    work_dir: &'a Path,
    cancel: &'a CancellationToken,
    /// Index of the source's stream sampled (the one the conversion encodes).
    stream: isize,
    /// Pixel format of the frames NVDEC gives the encoder.
    gpu_format: &'static str,
    /// Whether the samples are still decoded by the GPU.
    gpu_decode: &'a AtomicBool,
}

impl Sampler<'_> {
    /// Encodes the sample `index`, (start, length) `window`, at `crf`: decoded by the GPU
    /// while that works, else by the CPU.
    async fn encode(
        &self,
        crf: u16,
        index: usize,
        window: (f64, f64),
    ) -> VideoToolsResult<PathBuf> {
        let to = self.work_dir.join(format!("sample-{index}-{crf}.mp4"));
        if self.gpu_decode.load(Ordering::Relaxed) {
            let gpu = encode_sample(self, crf, window, &to, Some(self.gpu_format)).await;
            match gpu {
                Ok(()) => return Ok(to),
                Err(error) if self.cancel.is_cancelled() => return Err(error),
                Err(error) => {
                    self.gpu_decode.store(false, Ordering::Relaxed);
                    log_warn(
                        LogServiceType::Other,
                        format!("VMAF samples: GPU decoding failed ({error:?}), CPU decoding"),
                    );
                }
            }
        }
        encode_sample(self, crf, window, &to, None).await?;
        Ok(to)
    }

    async fn score(&self, sample: &Path, window: (f64, f64), model: &str) -> VideoToolsResult<f64> {
        score_sample(
            self.source,
            self.stream,
            sample,
            window.0,
            window.1,
            model,
            self.work_dir,
            self.cancel,
        )
        .await
    }
}

/// Encodes the sample `window` (start, length) of the source, video only, exactly as the
/// conversion would at `crf` (`-ss` and `-t` on the input: frame-accurate as it
/// re-encodes, the same frames [`score_sample`] reads), decoded by the GPU into
/// `gpu_format` when given. Not rotated (a GPU decode can't be): kept as coded, as the
/// scoring reads both.
async fn encode_sample(
    sampler: &Sampler<'_>,
    crf: u16,
    (at, length): (f64, f64),
    to: &Path,
    gpu_format: Option<&str>,
) -> VideoToolsResult<()> {
    let mut builder = VideoCommandBuilder::new(sampler.source.to_string()).await;
    builder.nvenc = sampler.nvenc;
    builder.set_cancel(sampler.cancel.clone());
    builder
        .add_input_option("-noautorotate")
        .add_input_option("-ss")
        .add_input_option(at.to_string())
        .add_input_option("-t")
        .add_input_option(length.to_string());
    match gpu_format {
        Some(format) => {
            builder.decode_on_gpu(format, sampler.stream);
        }
        None => {
            builder
                .add_out_option("-map")
                .add_out_option(format!("0:{}", sampler.stream));
        }
    }
    builder.remove_audio();
    builder.add_out_option("-sn").add_out_option("-dn");
    builder
        .set_video_codec(Some(sampler.codec.clone()), Some(crf))
        .await;
    let to = to.to_str().ok_or(VideoToolsError::Message(format!(
        "vmaf: sample path {to:?}"
    )))?;
    builder.run_file(to).await
}

/// The mean VMAF of `sample` (in `work_dir`) against the same part of `source`
/// (absolute), its stream `stream`, both at their own size and as coded (not rotated), in 10 bits, frame by
/// frame until the shorter ends; every second frame scored. Read from libvmaf's JSON log,
/// written in `work_dir`.
async fn score_sample(
    source: &str,
    stream: isize,
    sample: &Path,
    at: f64,
    length: f64,
    model: &str,
    work_dir: &Path,
    cancel: &CancellationToken,
) -> VideoToolsResult<f64> {
    let window = Some((at, length));
    let log = vmaf_log(source, stream, window, sample, model, 2, work_dir, cancel).await?;
    parse_vmaf_log(&log).ok_or(VideoToolsError::Message(
        "vmaf: no score in libvmaf log".into(),
    ))
}

/// libvmaf's JSON log of `sample` against `source`, whole or its part `window` (start,
/// length), one frame scored out of `subsample`: see [`score_sample`].
async fn vmaf_log(
    source: &str,
    stream: isize,
    window: Option<(f64, f64)>,
    sample: &Path,
    model: &str,
    subsample: u32,
    work_dir: &Path,
    cancel: &CancellationToken,
) -> VideoToolsResult<String> {
    let log_name = format!(
        "{}.json",
        sample
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "vmaf".to_string())
    );
    let log_path = work_dir.join(&log_name);
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().min(16))
        .unwrap_or(4);
    // libvmaf compares its first input (distorted) to its second (reference), pairing
    // frames by timestamp: both get their frame number as timestamp, in one time base, as
    // the containers' own timestamps round differently (a frame paired with its neighbor
    // every few frames). The log is named relative to the working folder: a Windows path
    // would need escaping.
    // A frame left over at the end of one (a sample a frame short) is not scored against
    // a repeated frame of the other.
    let filter = format!(
        "[0:v:0]settb=AVTB,setpts=N,format=yuv420p10le[dist];\
         [1:{stream}]settb=AVTB,setpts=N,format=yuv420p10le[ref];\
         [dist][ref]libvmaf=model=version={model}:n_threads={threads}:n_subsample={subsample}:log_fmt=json:log_path={log_name}:shortest=1:repeatlast=0"
    );
    let sample_name = sample.file_name().ok_or(VideoToolsError::Message(format!(
        "vmaf: sample path {sample:?}"
    )))?;
    let mut command = ffmpeg_in(work_dir)?;
    command
        .args(["-noautorotate", "-i"])
        .arg(sample_name)
        .arg("-noautorotate");
    if let Some((at, length)) = window {
        command.args(["-ss", &at.to_string(), "-t", &length.to_string()]);
    }
    command
        .args(["-i", source])
        .args(["-lavfi", &filter, "-f", "null", "-"]);
    let ran = run_ffmpeg(command, source, cancel).await;
    let log = tokio::fs::read_to_string(&log_path).await;
    let _ = tokio::fs::remove_file(&log_path).await;
    ran?;
    Ok(log?)
}

/// An FFmpeg run in `work_dir`, saying only its errors.
fn ffmpeg_in(work_dir: &Path) -> VideoToolsResult<Command> {
    let ffmpeg = std::path::absolute(VideoCommandBuilder::get_ffmpeg_path())?;
    let mut command = Command::new(ffmpeg);
    command
        .current_dir(work_dir)
        .args(["-hide_banner", "-nostdin", "-v", "error"]);
    Ok(command)
}

/// Runs an FFmpeg reading `source` to its end, stopped once `cancel` is cancelled.
async fn run_ffmpeg(
    mut command: Command,
    source: &str,
    cancel: &CancellationToken,
) -> VideoToolsResult<()> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let (status, stderr) = {
        let _lock = FFMPEG_LOCK.read().await;
        let mut child = command.spawn()?;
        let mut stderr_pipe = child.stderr.take();
        let reading = tokio::spawn(async move {
            let mut text = Vec::new();
            if let Some(pipe) = stderr_pipe.as_mut() {
                let _ = pipe.read_to_end(&mut text).await;
            }
            text
        });
        tokio::select! {
            status = child.wait() => (status?, reading.await.unwrap_or_default()),
            _ = cancel.cancelled() => {
                // Waits for FFmpeg to end: its files can then be removed.
                let _ = child.kill().await;
                return Err(VideoToolsError::Message("Conversion canceled".into()));
            }
        }
    };
    if !status.success() {
        return Err(VideoToolsError::Message(format!(
            "vmaf: ffmpeg failed: {}",
            without_query(String::from_utf8_lossy(&stderr).trim(), source)
        )));
    }
    Ok(())
}

/// Samples of a video cut from it as they are (no re-encode) and joined in one file, for
/// another machine to encode; its encode is then scored here against them.
pub struct CutSamples {
    work: WorkDir,
    file: PathBuf,
    /// When each frame its decoder gives is shown, in seconds, in order.
    times: Vec<f64>,
    /// How many of these each sample has, in the file's order.
    frames: Vec<usize>,
    model: &'static str,
}

impl CutSamples {
    /// Cuts the samples of `source` (a file or an `http` URL), at the same places as
    /// [`find_crf`]'s, in `work_dir` (created, removed with them). Cut without decoding,
    /// each starts at the keyframe before its place. Their rotation is dropped: encoded
    /// as coded, as the score reads them. An error when they last more than
    /// [`MAX_CUT_SECONDS`].
    pub async fn cut(
        source: &str,
        work_dir: &Path,
        cancel: &CancellationToken,
    ) -> VideoToolsResult<CutSamples> {
        let source = absolute_source(source)?;
        let work_dir = std::path::absolute(work_dir)?;
        let probe = probe_video_until(&source, cancel).await?;
        let video = probe
            .converted_video_stream()
            .ok_or(VideoToolsError::Message("vmaf: no video stream".into()))?;
        let duration = probe
            .stream_duration(video)
            .filter(|d| *d > 0.0)
            .ok_or(VideoToolsError::Message("vmaf: unknown duration".into()))?;
        let model = vmaf_model(video.width.unwrap_or(0), video.height.unwrap_or(0));
        let map = format!("0:{}", video.index);
        tokio::fs::create_dir_all(&work_dir).await?;
        let work = WorkDir(work_dir);
        let mut counts = vec![];
        let mut seconds = 0.0;
        let mut list = String::new();
        for (index, (at, length)) in sample_windows(duration).into_iter().enumerate() {
            let name = format!("cut-{index}.mkv");
            let mut command = ffmpeg_in(&work.0)?;
            command
                .args(["-display_rotation", "0"])
                .args(["-ss", &at.to_string(), "-t", &length.to_string()])
                .args(["-i", &source, "-map", &map, "-c", "copy"])
                .args(["-avoid_negative_ts", "make_zero", "-y", &name]);
            run_ffmpeg(command, &source, cancel).await?;
            let packets = video_times(&work.0.join(&name), "packet", cancel).await?;
            seconds += packets.iter().copied().fold(0.0, f64::max);
            if seconds > MAX_CUT_SECONDS {
                return Err(VideoToolsError::Message(
                    "vmaf: samples too long, few keyframes".into(),
                ));
            }
            counts.push(packets.len());
            list.push_str(&format!("file '{name}'\n"));
        }
        tokio::fs::write(work.0.join("cuts.txt"), list).await?;
        let mut command = ffmpeg_in(&work.0)?;
        command
            .args(["-f", "concat", "-i", "cuts.txt", "-map", "0:v:0"])
            .args(["-c", "copy", "-y", "samples.mkv"]);
        run_ffmpeg(command, &source, cancel).await?;
        let file = work.0.join("samples.mkv");
        let packets = video_times(&file, "packet", cancel).await?;
        if packets.len() != counts.iter().sum::<usize>() {
            return Err(VideoToolsError::Message(
                "vmaf: samples not joined whole".into(),
            ));
        }
        // Not every frame in the file is decoded: the first ones of a cut may need frames
        // before it (an open GOP).
        let mut times = video_times(&file, "frame", cancel).await?;
        times.sort_by(f64::total_cmp);
        let frames = frames_of_samples(&packets, &counts, &times);
        Ok(CutSamples {
            work,
            file,
            times,
            frames,
            model,
        })
    }

    /// The samples, one after the other in one video.
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// Where an encode of them can be written, removed with them.
    pub fn encode_path(&self, name: &str) -> PathBuf {
        self.work.0.join(name)
    }

    /// Each sample's mean VMAF in `encoded` ([`Self::encode_path`]), an encode of
    /// [`Self::file`]: one frame scored out of 3. An error when it hasn't the same frames
    /// at the same times (they couldn't be paired): a variable frame rate loses some.
    pub async fn score(
        &self,
        encoded: &Path,
        cancel: &CancellationToken,
    ) -> VideoToolsResult<Vec<f64>> {
        let mut found = video_times(encoded, "packet", cancel).await?;
        found.sort_by(f64::total_cmp);
        if !same_times(&self.times, &found) {
            return Err(VideoToolsError::Message(format!(
                "vmaf: not the same frames encoded ({} of {})",
                found.len(),
                self.times.len()
            )));
        }
        let samples = self.file.to_str().ok_or(VideoToolsError::Message(format!(
            "vmaf: samples path {:?}",
            self.file
        )))?;
        let log = vmaf_log(
            samples,
            0,
            None,
            encoded,
            self.model,
            3,
            &self.work.0,
            cancel,
        )
        .await?;
        parse_vmaf_samples(&log, &self.frames).ok_or(VideoToolsError::Message(
            "vmaf: no score in libvmaf log".into(),
        ))
    }

    pub async fn remove(self) {
        self.work.remove().await;
    }
}

/// When each `entry` of the video of `file` is shown, in seconds, in the file's order: a
/// `packet` (read without decoding) or a `frame` (decoded).
async fn video_times(
    file: &Path,
    entry: &str,
    cancel: &CancellationToken,
) -> VideoToolsResult<Vec<f64>> {
    let _lock = FFPROBE_LOCK.read().await;
    let output = Command::new(VideoCommandBuilder::get_ffprobe_path())
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .args([&format!("{entry}=pts_time"), "-of", "csv=p=0"])
        .arg(file)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::select! {
        output = output => output?,
        _ = cancel.cancelled() => {
            return Err(VideoToolsError::Message("Conversion canceled".into()));
        }
    };
    let times: Vec<f64> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split(',').next()?.trim().parse().ok())
        .collect();
    if times.is_empty() {
        return Err(VideoToolsError::Message("vmaf: no frame read".into()));
    }
    Ok(times)
}

/// How many of the frames decoded (`times`, sorted) each sample has: `packets` are the
/// joined file's, in its order, `counts` how many each sample brought. A sample starts
/// with its first packet shown.
fn frames_of_samples(packets: &[f64], counts: &[usize], times: &[f64]) -> Vec<usize> {
    let mut rest = packets;
    let mut starts: Vec<usize> = counts
        .iter()
        .map(|count| {
            let (sample, after) = rest.split_at((*count).min(rest.len()));
            rest = after;
            let start = sample.iter().copied().fold(f64::INFINITY, f64::min);
            times.partition_point(|time| *time < start)
        })
        .collect();
    starts.push(times.len());
    starts
        .windows(2)
        .map(|w| w[1].saturating_sub(w[0]))
        .collect()
}

/// Whether two videos have the same frames, from when each is shown (sorted): as many,
/// none of them off by a whole frame (a frame lost and another repeated would shift those
/// between).
fn same_times(source: &[f64], encoded: &[f64]) -> bool {
    if source.len() != encoded.len() {
        return false;
    }
    let mut gaps: Vec<f64> = source.windows(2).map(|w| w[1] - w[0]).collect();
    gaps.sort_by(f64::total_cmp);
    let Some(frame) = gaps.get(gaps.len() / 2) else {
        return true;
    };
    source
        .iter()
        .zip(encoded)
        .all(|(s, e)| ((e - encoded[0]) - (s - source[0])).abs() < frame * 0.9)
}

/// The mean VMAF of each sample in a libvmaf JSON log of samples one after the other, of
/// `frames` frames each. `None` when one has no frame scored.
pub fn parse_vmaf_samples(log: &str, frames: &[usize]) -> Option<Vec<f64>> {
    let json: serde_json::Value = serde_json::from_str(log).ok()?;
    let scored: Vec<(usize, f64)> = json
        .get("frames")?
        .as_array()?
        .iter()
        .filter_map(|frame| {
            let number = frame.get("frameNum")?.as_u64()? as usize;
            Some((number, vmaf_metric(frame.get("metrics")?)?.as_f64()?))
        })
        .collect();
    let mut first = 0;
    frames
        .iter()
        .map(|count| {
            let sample = first..first + count;
            first = sample.end;
            let scores: Vec<f64> = scored
                .iter()
                .filter(|(number, _)| sample.contains(number))
                .map(|(_, score)| *score)
                .collect();
            (!scores.is_empty()).then(|| scores.iter().sum::<f64>() / scores.len() as f64)
        })
        .collect()
}

/// The VMAF among libvmaf's `metrics`: may be named after its model, like `vmaf_4k`.
fn vmaf_metric(metrics: &serde_json::Value) -> Option<&serde_json::Value> {
    let metrics = metrics.as_object()?;
    metrics.get("vmaf").or_else(|| {
        metrics
            .iter()
            .find(|(name, _)| name.starts_with("vmaf") && !name.contains("motion"))
            .map(|(_, metric)| metric)
    })
}

/// The pooled mean VMAF of a libvmaf JSON log (`pooled_metrics.vmaf.mean`).
pub fn parse_vmaf_log(log: &str) -> Option<f64> {
    let json: serde_json::Value = serde_json::from_str(log).ok()?;
    vmaf_metric(json.get("pooled_metrics")?)?
        .get("mean")?
        .as_f64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rs_plugin_common_interfaces::video::{VideoConvertInterval, VideoTextOverlay};

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// A score falling by one point per `crf` from 100 at `crf` 0, the same on each sample.
    fn linear(crf: u16) -> Vec<f64> {
        vec![100.0 - crf as f64; 4]
    }

    #[test]
    fn a_frame_not_decoded_is_not_counted_in_its_sample() {
        // Two samples of 4 frames, in decode order; the second starts at 0.4 and its first
        // two frames need one before the cut.
        let packets = [0.0, 0.3, 0.1, 0.2, 0.6, 0.4, 0.5, 0.7];
        let decoded = [0.0, 0.1, 0.2, 0.3, 0.6, 0.7];
        assert_eq!(frames_of_samples(&packets, &[4, 4], &decoded), vec![4, 2]);
        assert_eq!(
            frames_of_samples(&packets, &[4, 4], &decoded[..4]),
            vec![4, 0]
        );
    }

    #[test]
    fn frames_are_the_same_only_at_the_same_times() {
        let source: Vec<f64> = (0..10).map(|i| i as f64 / 25.0).collect();
        let rounded: Vec<f64> = source.iter().map(|t| t + 0.08 + 0.004).collect();
        assert!(same_times(&source, &rounded));
        assert!(!same_times(&source, &rounded[1..]));
        // One lost at the 3rd, one repeated at the 7th: as many, those between shifted.
        let shifted: Vec<f64> = (0..10)
            .map(|i| if (2..7).contains(&i) { i + 1 } else { i } as f64 / 25.0)
            .collect();
        assert!(!same_times(&source, &shifted));
    }

    #[test]
    fn a_search_out_of_tries_without_a_pass_gives_the_lowest_crf() {
        // Just below the target everywhere it looks, the bottom never reached.
        let choice = block_on(search_crf(16..=63, 63, 95.0, |crf| async move {
            Ok(vec![95.0 - (crf - 16) as f64 * 0.02 - 0.01])
        }))
        .unwrap();
        assert_eq!((choice.crf, choice.passed), (16, false));
    }

    #[test]
    fn the_highest_crf_keeping_the_target_is_found() {
        let mut tried = vec![];
        let choice = block_on(search_crf(16..=40, 28, 70.0, |crf| {
            tried.push(crf);
            async move { Ok(linear(crf)) }
        }))
        .unwrap();
        assert_eq!(choice.crf, 30);
        assert!(choice.passed);
        assert_eq!(tried[0], 28, "starts from the default");
        assert_eq!(tried, vec![28, 30, 31], "interpolated, then confirmed");
        // Each crf scored once.
        let mut unique = tried.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), tried.len());
        assert_eq!(choice.scores.len(), tried.len());
    }

    #[test]
    fn a_search_within_limits_stops_close_to_the_target() {
        let limits = SearchLimits {
            candidates: 3,
            close: 1.0,
        };
        let search = |start: u16, slope: f64| {
            let mut tried = vec![];
            let choice = block_on(search_crf_within(16..=63, start, 95.0, limits, |crf| {
                tried.push(crf);
                async move { Ok::<_, VideoToolsError>(vec![95.5 + slope * (40.0 - crf as f64)]) }
            }))
            .unwrap();
            (choice.crf, choice.passed, tried)
        };
        // A good guess is tried once; a wrong one is corrected, either way.
        assert_eq!(search(40, 1.0), (40, true, vec![40]));
        assert_eq!(search(44, 1.0), (40, true, vec![44, 40]));
        assert_eq!(search(36, 1.0), (40, true, vec![36, 40]));
        // None kept the target yet: the next guess, not the lowest of the range.
        let once = SearchLimits {
            candidates: 1,
            close: 1.0,
        };
        let choice = block_on(search_crf_within(16..=63, 44, 95.0, once, |_| async {
            Ok::<_, VideoToolsError>(vec![92.0])
        }))
        .unwrap();
        assert_eq!((choice.crf, choice.passed), (41, false));
    }

    #[test]
    fn each_joined_sample_has_its_own_mean() {
        let log = r#"{"frames": [
            {"frameNum": 0, "metrics": {"integer_motion": 1.0, "vmaf": 90.0}},
            {"frameNum": 3, "metrics": {"integer_motion": 1.0, "vmaf": 94.0}},
            {"frameNum": 6, "metrics": {"integer_motion": 1.0, "vmaf": 80.0}}
        ]}"#;
        assert_eq!(parse_vmaf_samples(log, &[5, 3]), Some(vec![92.0, 80.0]));
        // A sample without a frame scored tells nothing.
        assert_eq!(parse_vmaf_samples(log, &[5, 3, 4]), None);
    }

    #[test]
    fn a_smooth_score_takes_about_three_crf() {
        // Half a point per crf (flatter than the assumed slope), a bit curved.
        let score = |crf: u16| {
            let x = crf as f64;
            vec![108.0 - 0.45 * x - 0.002 * x * x; 4]
        };
        for target in [93.0, 95.0, 96.5] {
            let mut tried = vec![];
            let choice = block_on(search_crf(16..=40, 28, target, |crf| {
                tried.push(crf);
                let scores = score(crf);
                async move { Ok(scores) }
            }))
            .unwrap();
            let best = (16..=40u16)
                .filter(|c| score(*c)[0] >= target)
                .max()
                .unwrap();
            assert_eq!(choice.crf, best, "target {target}");
            assert!(tried.len() <= 4, "target {target}: {tried:?}");
        }
    }

    #[test]
    fn a_score_jumping_around_stops_after_the_most_crf() {
        let choice = block_on(search_crf(16..=55, 32, 90.0, |crf| async move {
            Ok(vec![if crf % 2 == 0 { 99.0 } else { 50.0 }; 4])
        }))
        .unwrap();
        assert!(choice.scores.len() <= MAX_CANDIDATES);
        assert!(!choice.passed || choice.scores[&choice.crf][0] >= 90.0);
    }

    #[test]
    fn the_boundary_known_ends_the_search() {
        let range = 16..=40;
        let worst = BTreeMap::from([(28, 96.0), (30, 95.2), (31, 94.8)]);
        assert_eq!(next_candidate(&worst, &range, 28, 95.0, true), None);
        // The top of the range passing, or its bottom failing, ends it too.
        let worst = BTreeMap::from([(28, 99.0), (40, 98.0)]);
        assert_eq!(next_candidate(&worst, &range, 28, 95.0, true), None);
        let worst = BTreeMap::from([(28, 90.0), (16, 92.0)]);
        assert_eq!(next_candidate(&worst, &range, 28, 95.0, true), None);
    }

    #[test]
    fn the_next_crf_is_where_the_line_crosses_the_target() {
        let range = 16..=40;
        // One score: the assumed slope (a point per crf).
        let worst = BTreeMap::from([(28, 97.0)]);
        assert_eq!(next_candidate(&worst, &range, 28, 95.0, true), Some(30));
        let worst = BTreeMap::from([(28, 93.0)]);
        assert_eq!(next_candidate(&worst, &range, 28, 95.0, true), Some(26));
        // Two around the target: between them.
        let worst = BTreeMap::from([(28, 97.0), (36, 93.0)]);
        assert_eq!(next_candidate(&worst, &range, 28, 95.0, true), Some(32));
        // A flat slope, or no interpolation: the middle of what is left.
        let worst = BTreeMap::from([(28, 97.0), (30, 97.0)]);
        assert_eq!(next_candidate(&worst, &range, 28, 95.0, true), Some(35));
        let worst = BTreeMap::from([(28, 97.0), (36, 90.0)]);
        assert_eq!(next_candidate(&worst, &range, 28, 95.0, true), Some(30));
        assert_eq!(next_candidate(&worst, &range, 28, 95.0, false), Some(32));
        // Never past the end of the range.
        let worst = BTreeMap::from([(38, 99.0)]);
        assert_eq!(next_candidate(&worst, &range, 38, 95.0, true), Some(40));
        // A line pointing below what is left between a passing and a failing crf (a
        // score falling faster at the end): the middle, not one crf higher at a time.
        let range = 16..=51;
        let worst = BTreeMap::from([(28, 98.0), (51, 10.0)]);
        assert_eq!(next_candidate(&worst, &range, 28, 95.0, true), Some(39));
        // More scores: the line through the two nearest the target, not through the
        // ends of the bracket (it crept 35, 37, 38 from the far 51 on a real video).
        let worst = BTreeMap::from([
            (28, 97.17),
            (35, 91.19),
            (37, 88.52),
            (38, 86.92),
            (51, 57.33),
        ]);
        assert_eq!(next_candidate(&worst, &range, 28, 85.0, true), Some(39));
    }

    #[test]
    fn the_search_starts_from_the_target() {
        let range = 16..=51;
        assert_eq!(start_crf(28, 95.0, &range), 28);
        assert_eq!(start_crf(28, 93.0, &range), 30);
        assert_eq!(start_crf(28, 85.0, &range), 38);
        assert_eq!(start_crf(28, 99.0, &range), 24);
        // Within the range.
        assert_eq!(start_crf(28, 40.0, &range), 51);
        assert_eq!(start_crf(24, 100.0, &(20..=51)), 20);
    }

    #[test]
    fn a_low_target_is_found_in_few_crf() {
        // The worst sample scores of a real 1080p video (between them: a line), where
        // VMAF 85 took 8 crf from the default 28.
        let measured = [
            (28.0, 97.17),
            (35.0, 91.19),
            (37.0, 88.52),
            (38.0, 86.92),
            (44.0, 74.5),
            (51.0, 57.33),
        ];
        let score = move |crf: u16| {
            let x = crf as f64;
            let i = measured.windows(2).position(|w| x <= w[1].0).unwrap_or(0);
            let ((c1, s1), (c2, s2)) = (measured[i], measured[i + 1]);
            let x = x.max(c1);
            vec![s1 + (s2 - s1) * (x - c1) / (c2 - c1); 4]
        };
        let range = 16..=51;
        let best = range
            .clone()
            .filter(|c| score(*c)[0] >= 85.0)
            .max()
            .unwrap();
        for start in [start_crf(28, 85.0, &range), 28] {
            let mut tried = vec![];
            let choice = block_on(search_crf(range.clone(), start, 85.0, |crf| {
                tried.push(crf);
                let scores = score(crf);
                async move { Ok(scores) }
            }))
            .unwrap();
            assert_eq!(choice.crf, best, "from {start}: {tried:?}");
            assert!(tried.len() <= 4, "from {start}: {tried:?}");
        }
    }

    #[test]
    fn a_score_falling_fast_at_the_end_of_the_range_is_still_found() {
        // Flat, then falling off a cliff: crossing 95 at 33.
        let score = |crf: u16| {
            let x = crf as f64;
            vec![
                if x <= 30.0 {
                    98.0 - 0.1 * (x - 16.0)
                } else {
                    96.6 - 0.8 * (x - 30.0).powf(1.6)
                };
                4
            ]
        };
        let best = (16..=51u16).filter(|c| score(*c)[0] >= 95.0).max().unwrap();
        let choice = block_on(search_crf(16..=51, 28, 95.0, |crf| {
            let scores = score(crf);
            async move { Ok(scores) }
        }))
        .unwrap();
        assert_eq!(choice.crf, best, "{:?}", choice.scores.keys());
        assert!(choice.passed);
    }

    #[test]
    fn every_sample_must_keep_the_target() {
        // One sample (a hard scene) loses 5 points more than the others.
        let choice = block_on(search_crf(16..=40, 28, 70.0, |crf| async move {
            let mut scores = linear(crf);
            scores[2] -= 5.0;
            Ok(scores)
        }))
        .unwrap();
        assert_eq!(choice.crf, 25);
    }

    #[test]
    fn a_noisy_score_still_gives_a_crf_measured_keeping_it() {
        // Not monotone: the search can't find the best, but what it gives kept the target.
        let noise = [0.0, 3.0, -2.5, 1.5, -1.0, 2.0, -3.0];
        let choice = block_on(search_crf(16..=40, 28, 70.0, |crf| async move {
            Ok(vec![
                100.0 - crf as f64 + noise[crf as usize % noise.len()];
                4
            ])
        }))
        .unwrap();
        assert!(choice.passed);
        assert!(choice.scores[&choice.crf].iter().all(|s| *s >= 70.0));
        assert!((27..=33).contains(&choice.crf), "{}", choice.crf);
    }

    #[test]
    fn none_keeping_the_target_gives_the_lowest_crf() {
        let choice = block_on(search_crf(16..=40, 28, 99.0, |crf| async move {
            Ok(linear(crf))
        }))
        .unwrap();
        assert_eq!(choice.crf, 16);
        assert!(!choice.passed);
        assert!(choice.scores.contains_key(&16));
    }

    #[test]
    fn all_keeping_the_target_gives_the_highest_crf() {
        let choice = block_on(search_crf(16..=55, 32, 10.0, |crf| async move {
            Ok(linear(crf))
        }))
        .unwrap();
        assert_eq!(choice.crf, 55);
        assert!(choice.passed);
    }

    #[test]
    fn a_start_outside_the_range_is_brought_into_it() {
        let mut tried = vec![];
        let choice = block_on(search_crf(16..=40, 60, 70.0, |crf| {
            tried.push(crf);
            async move { Ok(linear(crf)) }
        }))
        .unwrap();
        assert_eq!(tried[0], 40);
        assert_eq!(choice.crf, 30);
    }

    #[test]
    fn a_failed_measure_stops_the_search() {
        let result = block_on(search_crf(16..=40, 28, 70.0, |_| async {
            Err(VideoToolsError::Message("ffmpeg".into()))
        }));
        assert!(result.is_err());
    }

    #[test]
    fn a_long_video_has_four_samples_spread_over_it() {
        let windows = sample_windows(800.0);
        assert_eq!(
            windows,
            vec![(98.0, 4.0), (298.0, 4.0), (498.0, 4.0), (698.0, 4.0)]
        );
        let windows = sample_windows(20.0);
        assert_eq!(windows.len(), 4);
        assert!(windows.iter().all(|(at, length)| at + length <= 20.0));
    }

    #[test]
    fn a_short_video_is_one_sample_the_whole_video() {
        assert_eq!(sample_windows(12.5), vec![(0.0, 12.5)]);
    }

    fn plain(codec: RsVideoCodec, vmaf: f32) -> VideoConvertRequest {
        VideoConvertRequest {
            codec: Some(codec),
            vmaf: Some(vmaf),
            ..Default::default()
        }
    }

    #[test]
    fn a_plain_reencode_with_a_target_is_accepted() {
        for codec in [RsVideoCodec::H264, RsVideoCodec::H265, RsVideoCodec::AV1] {
            assert!(check_request(&plain(codec, 95.0), false).is_ok());
        }
        assert!(check_request(&plain(RsVideoCodec::H265, 100.0), false).is_ok());
        // Without a target anything goes.
        let request = VideoConvertRequest {
            width: Some("640".into()),
            ..Default::default()
        };
        assert!(check_request(&request, false).is_ok());
        // An empty list of texts changes nothing.
        let request = VideoConvertRequest {
            texts: Some(vec![]),
            ..plain(RsVideoCodec::H265, 95.0)
        };
        assert!(check_request(&request, false).is_ok());
    }

    #[test]
    fn a_target_outside_0_to_100_is_refused() {
        for vmaf in [0.0, -1.0, 100.5, f32::NAN, f32::INFINITY] {
            let request = plain(RsVideoCodec::H265, vmaf);
            assert!(matches!(
                check_request(&request, false),
                Err(VideoToolsError::InvalidParams(_))
            ));
            assert!(check_request(&request, true).is_err(), "plugin too: {vmaf}");
        }
    }

    #[test]
    fn a_target_on_a_changed_picture_is_refused_but_a_plugin_gets_it() {
        let base = plain(RsVideoCodec::H265, 95.0);
        let changed = [
            VideoConvertRequest {
                width: Some("1280".into()),
                ..base.clone()
            },
            VideoConvertRequest {
                height: Some("720".into()),
                ..base.clone()
            },
            VideoConvertRequest {
                crop_width: Some(100),
                crop_height: Some(100),
                ..base.clone()
            },
            VideoConvertRequest {
                aspect_ratio: Some("1/1".into()),
                ..base.clone()
            },
            VideoConvertRequest {
                framerate: Some(24),
                ..base.clone()
            },
            VideoConvertRequest {
                overlay: Some(Default::default()),
                ..base.clone()
            },
            VideoConvertRequest {
                texts: Some(vec![VideoTextOverlay::default()]),
                ..base.clone()
            },
            VideoConvertRequest {
                intervals: vec![VideoConvertInterval::default()],
                ..base.clone()
            },
            VideoConvertRequest {
                codec: None,
                ..base.clone()
            },
            VideoConvertRequest {
                codec: Some(RsVideoCodec::Custom("vp9".into())),
                ..base.clone()
            },
        ];
        for request in changed {
            assert!(
                matches!(
                    check_request(&request, false),
                    Err(VideoToolsError::InvalidParams(_))
                ),
                "{request:?}"
            );
            assert!(check_request(&request, true).is_ok(), "{request:?}");
        }
    }

    #[test]
    fn sources_above_1080p_use_the_4k_model() {
        assert_eq!(vmaf_model(1920, 1080), "vmaf_v0.6.1");
        assert_eq!(vmaf_model(1080, 1920), "vmaf_v0.6.1");
        assert_eq!(vmaf_model(1280, 720), "vmaf_v0.6.1");
        assert_eq!(vmaf_model(3840, 2160), "vmaf_4k_v0.6.1");
        assert_eq!(vmaf_model(2560, 1440), "vmaf_4k_v0.6.1");
    }

    #[test]
    fn the_mean_is_read_from_the_libvmaf_log() {
        let log = r#"{"version":"3.0.0","frames":[],"pooled_metrics":{"integer_motion":{"mean":3.2},"vmaf":{"min":90.1,"max":99.0,"mean":95.42,"harmonic_mean":95.3}}}"#;
        assert_eq!(parse_vmaf_log(log), Some(95.42));
        let log = r#"{"pooled_metrics":{"integer_motion2":{"mean":1.0},"vmaf_4k":{"mean":97.5}}}"#;
        assert_eq!(parse_vmaf_log(log), Some(97.5));
        assert_eq!(parse_vmaf_log("not json"), None);
        assert_eq!(parse_vmaf_log(r#"{"pooled_metrics":{}}"#), None);
    }

    /// A real search with the server's FFmpeg on a generated clip: `cargo test -p redseat-video vmaf_real
    /// -- --ignored --nocapture`, with FFmpeg (libvmaf) next to the test binary.
    /// `VMAF_TEST_SIZE` (1920x1080), `VMAF_TEST_SECONDS` (30), `VMAF_TEST_NOISE` (8: grain
    /// changing every frame; 20 keeps any encode under 95), `VMAF_TEST_TARGET` (95), or
    /// `VMAF_TEST_SOURCE`, a video to measure instead.
    #[tokio::test]
    #[ignore]
    async fn vmaf_real_search_on_a_generated_clip() {
        let size = std::env::var("VMAF_TEST_SIZE").unwrap_or("1920x1080".into());
        let seconds = std::env::var("VMAF_TEST_SECONDS").unwrap_or("30".into());
        let noise = std::env::var("VMAF_TEST_NOISE").unwrap_or("8".into());
        let target: f64 = std::env::var("VMAF_TEST_TARGET")
            .ok()
            .and_then(|t| t.parse().ok())
            .unwrap_or(95.0);
        let dir = std::env::temp_dir().join(format!("rs-vmaf-test-{}", nanoid::nanoid!(6)));
        std::fs::create_dir_all(&dir).unwrap();
        // A video of yours (only read), or a generated one.
        let source = match std::env::var("VMAF_TEST_SOURCE") {
            Ok(path) => PathBuf::from(path),
            Err(_) => {
                let source = dir.join("source.mkv");
                let status = Command::new(VideoCommandBuilder::get_ffmpeg_path())
                    .args(["-hide_banner", "-v", "error", "-y", "-f", "lavfi", "-i"])
                    .arg(format!(
                        "testsrc2=s={size}:r=30,noise=alls={noise}:allf=t,format=yuv420p"
                    ))
                    .args([
                        "-t",
                        &seconds,
                        "-c:v",
                        "libx264",
                        "-qp",
                        "0",
                        "-preset",
                        "ultrafast",
                    ])
                    .arg(&source)
                    .status()
                    .await
                    .unwrap();
                assert!(status.success());
                source
            }
        };
        assert!(libvmaf_available().await);
        println!("NVENC: {:?}", nvenc_support().await);
        let started = std::time::Instant::now();
        let choice = find_crf(
            source.to_str().unwrap(),
            &RsVideoCodec::H265,
            target,
            &dir.join("work"),
            &CancellationToken::new(),
            &|_| {},
        )
        .await
        .unwrap();
        println!(
            "chosen crf {} (kept: {}) in {:.1}s",
            choice.crf,
            choice.passed,
            started.elapsed().as_secs_f64()
        );
        for (crf, scores) in &choice.scores {
            println!("  crf {crf}: {scores:?}");
        }
        assert!(!dir.join("work").exists(), "samples removed");

        // The samples cut for another machine, encoded here in its place at that `crf`:
        // about the same scores.
        let cancel = CancellationToken::new();
        let samples = CutSamples::cut(source.to_str().unwrap(), &dir.join("cut"), &cancel)
            .await
            .unwrap();
        let encoded = samples.encode_path("encoded.mp4");
        let mut builder =
            VideoCommandBuilder::new(samples.file().to_str().unwrap().to_string()).await;
        builder
            .set_video_codec(Some(RsVideoCodec::H265), Some(choice.crf))
            .await;
        builder.run_file(encoded.to_str().unwrap()).await.unwrap();
        let started = std::time::Instant::now();
        let scores = samples.score(&encoded, &cancel).await.unwrap();
        println!(
            "cut samples at crf {}: {scores:?}, {:?} frames, scored in {:.1}s",
            choice.crf,
            samples.frames,
            started.elapsed().as_secs_f64()
        );
        assert_eq!(scores.len(), samples.frames.len());
        assert!(scores.iter().all(|score| *score > target - 5.0));
        samples.remove().await;
        assert!(!dir.join("cut").exists(), "samples removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_min_gain_outside_0_to_100_is_refused() {
        let request = |gain: f32| VideoConvertRequest {
            min_gain: Some(gain),
            ..Default::default()
        };
        assert!(check_request(&request(15.0), false).is_ok());
        assert!(check_request(&request(0.0), true).is_ok());
        assert!(check_request(&request(-1.0), false).is_err());
        assert!(check_request(&request(101.0), true).is_err());
        assert!(check_request(&request(f32::NAN), false).is_err());
    }

    #[test]
    fn search_progress_counts_on_three_crf_then_waits() {
        // 4 samples per crf: 12 expected.
        assert_eq!(search_fraction(3, 1, 4), 0.25);
        assert_eq!(search_fraction(6, 2, 4), 0.5);
        assert_eq!(search_fraction(12, 3, 4), 0.99);
        // A fourth crf: out of 16 now, lower than told before (the progress waits).
        assert_eq!(search_fraction(13, 4, 4), 13.0 / 16.0);
        // A short video: one sample per crf.
        assert!((search_fraction(1, 1, 1) - 1.0 / 3.0).abs() < 1e-9);

        let told = std::sync::Mutex::new(Vec::new());
        let on_progress = |fraction: f64| told.lock().unwrap().push(fraction);
        let progress = SearchProgress::new(4, &on_progress);
        for candidate in 1..=4 {
            assert_eq!(progress.candidate_started(), candidate);
            for _ in 0..4 {
                progress.sample_scored(candidate);
            }
        }
        let told = told.into_inner().unwrap();
        assert!(
            told.windows(2).all(|w| w[0] < w[1]),
            "never goes back: {told:?}"
        );
        assert!(told.iter().all(|f| *f < 1.0));
    }
}
