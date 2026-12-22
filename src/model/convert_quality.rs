//! The quality of a conversion by a plugin (`VideoConvertRequest::vmaf`): the server finds
//! the `crf` before it hands the video over. An estimate with its own encoder first, then
//! short samples encoded by the plugin itself and scored here. See docs/MEDIA_FILES.md
//! "Target quality (`vmaf`)".

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use nanoid::nanoid;
use rs_plugin_common_interfaces::{
    RsRequest,
    video::{RsVideoTranscodeStatus, VideoConvertRequest},
};
use tokio::{
    fs::File,
    io::{AsyncWriteExt, copy},
    time::{Duration, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use super::{
    ModelController, PluginConvertMeasure,
    medias::{PLUGIN_CONVERT_STATUS_FAILURE_GRACE, PLUGIN_CONVERT_STATUS_MAX_FAILURES},
    users::ConnectedUser,
};
use crate::{
    domain::{
        media::{ConvertMessage, ConvertProgress},
        plugin_convert_queue::{PluginConvertQueueItem, PluginConvertQueueStatus},
    },
    error::{RsError, RsResult},
    plugins::sources::SourceRead,
    server::{get_public_base_url, get_server_local_path, get_server_port},
    tools::{
        log::{LogServiceType, log_info, log_warn},
        video_tools::{
            self,
            vmaf::{self, CrfChoice, CutSamples, SearchLimits},
        },
    },
};

/// How long the server measures the quality of a plugin's job at most (a source that
/// stalls would hold the next ones): the job then keeps its own `crf`.
const MEASURE_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
/// The part of a measure's progress its estimate takes, before the tries on the plugin.
const ESTIMATE_SHARE: f64 = 0.5;
/// What the tries on a plugin look for: each wakes its machine, so 3 at most, and one a
/// point above the target is not improved.
const PLUGIN_TESTS: SearchLimits = SearchLimits {
    candidates: 3,
    close: 1.0,
};
/// How long a plugin has to encode the samples, a cold start included.
const PLUGIN_TEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Between two reads of a try's status.
const PLUGIN_TEST_POLL: Duration = Duration::from_secs(2);

impl ModelController {
    /// Whether the server measures the `crf` of a plugin's job first: a `vmaf` on a plain
    /// re-encode, all its samples can measure.
    pub(super) fn plugin_convert_needs_measure(request: &VideoConvertRequest) -> bool {
        request.vmaf.is_some() && vmaf::is_plain_reencode(request)
    }

    /// How many places of a plugin its measures take: its jobs being measured, and the
    /// small jobs of measures given up it still runs.
    pub(super) async fn plugin_convert_jobs_measuring(&self, plugin_id: &str) -> usize {
        let leftovers = self.plugin_convert_leftovers.read().await;
        let leftovers = leftovers.values().filter(|p| *p == plugin_id).count();
        let measures = self.plugin_convert_measures.read().await;
        let measuring = measures
            .values()
            .filter(|measure| !measure.done && measure.plugin == plugin_id)
            .count();
        leftovers + measuring
    }

    /// Starts measuring the queued plugin job `item`, in its own task, unless a measure (of
    /// any plugin's job) is under way. Its plugin has room for it. Whether it started.
    pub(super) async fn start_plugin_convert_measure(&self, item: &PluginConvertQueueItem) -> bool {
        let under_way = |measures: &HashMap<String, PluginConvertMeasure>| {
            measures.values().any(|measure| !measure.done)
        };
        if under_way(&*self.plugin_convert_measures.read().await) {
            return false;
        }
        // The source is read through this server's own route: not listening yet at startup,
        // it is tried again at the next tick. Asked without the measures held: it can take
        // seconds, and a job removed meanwhile needs them.
        let local = ("localhost", get_server_port().await);
        if tokio::net::TcpStream::connect(local).await.is_err() {
            return false;
        }
        let (id, plugin) = (item.id.clone(), item.plugin_id.clone());
        let cancel = CancellationToken::new();
        let mut measures = self.plugin_convert_measures.write().await;
        if under_way(&measures) {
            return false;
        }
        measures.insert(
            id.clone(),
            PluginConvertMeasure {
                plugin,
                cancel: cancel.clone(),
                done: false,
            },
        );
        drop(measures);
        let mc = self.clone();
        tokio::spawn(async move {
            // In a task of its own: a panic in it still ends the measure here.
            let measure = {
                let (mc, id, cancel) = (mc.clone(), id.clone(), cancel.clone());
                tokio::spawn(async move { mc.measure_plugin_convert_job(&id, &cancel).await })
            };
            let result = measure
                .await
                .unwrap_or_else(|error| Err(RsError::Error(error.to_string()).into()));
            let mut measures = mc.plugin_convert_measures.write().await;
            // Removed: an entry of that id would be another job's, added since.
            if cancel.is_cancelled() {
                return;
            }
            if let Err(error) = &result {
                log_warn(
                    LogServiceType::Source,
                    format!("Plugin convert job {id}: quality not measured: {error:#}"),
                );
            }
            if matches!(result, Ok(false)) {
                measures.remove(&id);
            } else if let Some(measure) = measures.get_mut(&id) {
                measure.done = true;
            }
        });
        true
    }

    /// Finds the `crf` keeping the `vmaf` of the queued plugin job `id`, and writes it in
    /// the job's request: an estimate with this server's encoder, moved to the plugin's
    /// (hardware or not, `video_codecs_hw`), then tried on the plugin's
    /// ([`Self::test_crf_on_plugin`]; the estimate is used when it can't be). Not
    /// measurable, the request keeps its own `crf`. `false` when the job isn't queued
    /// anymore.
    async fn measure_plugin_convert_job(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> RsResult<bool> {
        let Some(item) = self
            .store
            .get_plugin_convert_queue_item(id)
            .await?
            .filter(|item| item.status == PluginConvertQueueStatus::Queued)
        else {
            return Ok(false);
        };
        let (Some(target), Some(codec)) = (item.request.vmaf, item.request.codec.clone()) else {
            return Ok(true);
        };
        let plugin_hw = self
            .plugin_convert_capabilities(&item.plugin_id)
            .await?
            .video_codecs_hw
            .contains(&codec);
        // Read through the server: the file may be in a plugin's storage, or encrypted. No
        // encryption guard held here, the route takes its own.
        let source = self
            .get_media_uri(
                &item.library_id,
                &item.media_id,
                Some(MEASURE_TIMEOUT.as_secs()),
            )
            .await?;
        let work_dir = get_server_local_path()
            .await?
            .join(".cache")
            .join(format!("vmaf-{}", nanoid!()));
        let send = |request: &VideoConvertRequest, status, percent: f64, measuring: bool| {
            if cancel.is_cancelled() {
                return;
            }
            self.send_convert_progress(ConvertMessage {
                library: item.library_id.clone(),
                progress: ConvertProgress {
                    percent,
                    filename: item.filename.clone(),
                    status,
                    id: item.id.clone(),
                    request: Some(request.clone()),
                    measuring,
                    ..Default::default()
                },
            })
        };
        let measuring = |percent: f64| {
            send(
                &item.request,
                RsVideoTranscodeStatus::Processing,
                percent,
                true,
            )
        };
        measuring(0.0);
        // Stopped as by a cancel when it lasts too long, its processes ended and its files
        // removed.
        let stop = cancel.child_token();
        let measured_codec =
            video_tools::measuring_codec(&codec, &video_tools::nvenc_support().await, plugin_hw);
        let measured_request = VideoConvertRequest {
            codec: Some(measured_codec.clone()),
            ..item.request.clone()
        };
        let work = async {
            let estimating = |fraction: f64| measuring(fraction * ESTIMATE_SHARE);
            let Some(choice) = Self::convert_target_crf(
                &measured_request,
                target,
                &source,
                &work_dir,
                &stop,
                &estimating,
            )
            .await?
            else {
                return Ok(None);
            };
            let estimate = video_tools::crf_for_encoder(
                choice.crf,
                (&measured_codec, choice.hardware),
                (&codec, plugin_hw),
            );
            log_info(
                LogServiceType::Source,
                format!(
                    "Plugin convert job {id}: crf {estimate} estimated for VMAF {target} (server: {} in {measured_codec:?}, hardware {}, plugin: {codec:?}, hardware {plugin_hw})",
                    choice.crf, choice.hardware
                ),
            );
            let testing =
                |fraction: f64| measuring(ESTIMATE_SHARE + fraction * (1.0 - ESTIMATE_SHARE));
            let tested = self
                .test_crf_on_plugin(&item, target as f64, estimate, &source, &stop, &testing)
                .await;
            match tested {
                Ok(tested) => {
                    log_info(
                        LogServiceType::Source,
                        format!(
                            "Plugin convert job {id}: crf {} for VMAF {target} on the plugin (kept: {}), scores {:?}",
                            tested.crf, tested.passed, tested.scores
                        ),
                    );
                    Ok(Some(tested.crf))
                }
                Err(error) if cancel.is_cancelled() => Err(error),
                Err(error) => {
                    let reason = if stop.is_cancelled() {
                        "too long".to_string()
                    } else {
                        format!("{error:#}")
                    };
                    log_warn(
                        LogServiceType::Source,
                        format!(
                            "Plugin convert job {id}: not tried on the plugin ({reason}), estimate used"
                        ),
                    );
                    Ok(Some(estimate))
                }
            }
        };
        let found: RsResult<Option<u16>> = {
            tokio::pin!(work);
            tokio::select! {
                found = &mut work => found,
                _ = sleep(MEASURE_TIMEOUT) => {
                    stop.cancel();
                    work.await
                }
            }
        };
        let found = match found {
            Ok(found) => found,
            Err(error) if cancel.is_cancelled() => return Err(error),
            Err(_) => {
                log_warn(
                    LogServiceType::Source,
                    format!("Plugin convert job {id}: quality measure given up, too long"),
                );
                None
            }
        };
        let mut request = item.request.clone();
        if found.is_some() {
            request.crf = found;
            self.store
                .update_plugin_convert_request(id, &request)
                .await?;
        }
        // Waiting for its plugin again.
        send(&request, RsVideoTranscodeStatus::Queued, 0.0, false);
        Ok(true)
    }

    /// Finds the `crf` keeping `target` with the plugin's own encoder, from `start`: the
    /// samples of `source` are encoded by the plugin, as small jobs, and scored here. An
    /// error when the plugin or the score fails.
    async fn test_crf_on_plugin(
        &self,
        item: &PluginConvertQueueItem,
        target: f64,
        start: u16,
        source: &str,
        cancel: &CancellationToken,
        on_progress: &(dyn Fn(f64) + Send + Sync),
    ) -> RsResult<CrfChoice> {
        let codec = item.request.codec.clone();
        let range = codec
            .as_ref()
            .and_then(vmaf::crf_range)
            .ok_or(RsError::Error("vmaf: codec not measured".to_string()))?;
        let work_dir = get_server_local_path()
            .await?
            .join(".cache")
            .join(format!("vmaf-{}", nanoid!()));
        let samples = CutSamples::cut(source, &work_dir, cancel).await?;
        // Served to whoever has this id, while they are tried.
        let served = nanoid!(40);
        self.convert_samples
            .write()
            .await
            .insert(served.clone(), samples.file().to_path_buf());
        let (samples_ref, served_ref) = (&samples, &served);
        let tried = AtomicUsize::new(0);
        let tried = &tried;
        let choice =
            vmaf::search_crf_within(range, start, target, PLUGIN_TESTS, |crf| async move {
                let started = Instant::now();
                let encoded = samples_ref.encode_path(&format!("plugin-{crf}.video"));
                self.encode_samples_on_plugin(item, crf, samples_ref, served_ref, &encoded, cancel)
                    .await?;
                let encoded_in = started.elapsed().as_secs_f64();
                let scores = samples_ref.score(&encoded, cancel).await?;
                let _ = tokio::fs::remove_file(&encoded).await;
                log_info(
                    LogServiceType::Source,
                    format!(
                        "VMAF of crf {crf} on the plugin: {scores:?}, encoded in {encoded_in:.1}s, {:.1}s in all",
                        started.elapsed().as_secs_f64()
                    ),
                );
                let done = tried.fetch_add(1, Ordering::Relaxed) + 1;
                on_progress(done as f64 / (PLUGIN_TESTS.candidates + 1) as f64);
                Ok(scores)
            })
            .await;
        self.convert_samples.write().await.remove(&served);
        samples.remove().await;
        choice
    }

    /// Has the plugin of `item` encode `samples` (served as `served`) at `crf` with the
    /// job's own settings, into `to`. Its small job is then cleaned from the plugin; one
    /// that fails, lasts too long or whose `cancel` is cancelled is ended apart
    /// ([`Self::end_plugin_encode`]).
    async fn encode_samples_on_plugin(
        &self,
        item: &PluginConvertQueueItem,
        crf: u16,
        samples: &CutSamples,
        served: &str,
        to: &Path,
        cancel: &CancellationToken,
    ) -> RsResult<()> {
        let source = RsRequest {
            url: format!("{}/convert-samples/{served}", get_public_base_url().await?),
            size: Some(tokio::fs::metadata(samples.file()).await?.len()),
            mime: Some("video/x-matroska".to_string()),
            filename: Some("samples.mkv".to_string()),
            ..Default::default()
        };
        // Without the denoising, which the score would count as loss.
        let request = VideoConvertRequest {
            id: nanoid!(),
            crf: Some(crf),
            vmaf: None,
            min_gain: None,
            denoise: None,
            no_audio: true,
            ..item.request.clone()
        };
        let plugin = item.plugin_id.as_str();
        // Nothing is sent, and no machine woken, for a measure stopped since.
        if cancel.is_cancelled() {
            return Err(RsError::Error("Conversion canceled".to_string()));
        }
        let job = self
            .convert_submit_source(source, request, plugin)
            .await?
            .id;
        let result = tokio::select! {
            fetched = timeout(PLUGIN_TEST_TIMEOUT, self.fetch_plugin_encode(item, &job, to)) => {
                fetched.unwrap_or_else(|_| {
                    Err(RsError::Error("samples not encoded in time".to_string()))
                })
            }
            _ = cancel.cancelled() => Err(RsError::Error("Conversion canceled".to_string())),
        };
        if result.is_ok() {
            let _ = self.convert_clean(&job, plugin).await;
        } else {
            self.end_plugin_encode(job, plugin.to_string()).await;
        }
        result
    }

    /// Cancels the plugin's small `job` in its own task, and cleans it once ended: a plugin
    /// that can't cancel runs it to its end, its place taken until then, and would write
    /// its files after an earlier clean.
    async fn end_plugin_encode(&self, job: String, plugin: String) {
        self.plugin_convert_leftovers
            .write()
            .await
            .insert(job.clone(), plugin.clone());
        let mc = self.clone();
        tokio::spawn(async move {
            let _ = mc.convert_cancel(RsRequest::default(), &job, &plugin).await;
            // Not answering, or running for that long: left to the plugin's own cleaning.
            let ended = timeout(MEASURE_TIMEOUT, mc.plugin_encode_ended(&job, &plugin)).await;
            if matches!(ended, Ok(Ok(_))) {
                let _ = mc.convert_clean(&job, &plugin).await;
            }
            mc.plugin_convert_leftovers.write().await.remove(&job);
        });
    }

    /// Waits for the plugin's `job` to end, and says how (completed, failed or canceled).
    /// An error when its status can't be read for a while.
    async fn plugin_encode_ended(
        &self,
        job: &str,
        plugin: &str,
    ) -> RsResult<RsVideoTranscodeStatus> {
        let mut failures: Option<(usize, Instant)> = None;
        loop {
            sleep(PLUGIN_TEST_POLL).await;
            match self.convert_status(job, plugin).await {
                Ok(status) => {
                    failures = None;
                    if matches!(
                        status.status,
                        RsVideoTranscodeStatus::Completed
                            | RsVideoTranscodeStatus::Failed
                            | RsVideoTranscodeStatus::Canceled
                    ) {
                        return Ok(status.status);
                    }
                }
                // As for a job: a converter starting cold answers errors for a while.
                Err(error) => {
                    let (count, since) = failures.unwrap_or((0, Instant::now()));
                    failures = Some((count + 1, since));
                    if count + 1 >= PLUGIN_CONVERT_STATUS_MAX_FAILURES
                        && since.elapsed() >= PLUGIN_CONVERT_STATUS_FAILURE_GRACE
                    {
                        return Err(error);
                    }
                }
            }
        }
    }

    /// Waits for the plugin's `job` to end and downloads what it made into `to`.
    async fn fetch_plugin_encode(
        &self,
        item: &PluginConvertQueueItem,
        job: &str,
        to: &Path,
    ) -> RsResult<()> {
        let plugin = item.plugin_id.as_str();
        let ended = self.plugin_encode_ended(job, plugin).await?;
        if !matches!(ended, RsVideoTranscodeStatus::Completed) {
            return Err(RsError::Error("samples not encoded".to_string()));
        }
        let link = self.convert_link(job, plugin).await?;
        let mut reader = SourceRead::Request(link)
            .into_reader(
                Some(&item.library_id),
                None,
                None,
                Some((self.clone(), &ConnectedUser::ServerAdmin)),
                None,
            )
            .await?
            .stream;
        let mut file = File::create(to).await?;
        copy(&mut reader, &mut file).await?;
        file.shutdown().await?;
        Ok(())
    }
}
