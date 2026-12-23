//! The tagging models the server knows: each has its description and its files,
//! downloaded on first use into `<models>/<folder>/`, pinned to one commit and checked
//! against their SHA-256. A plugin row whose path is `tagger:<id>` runs one of them
//! (see `docs/TAGGING.md`).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use super::{
    ColorOrder, ModelDescription, Normalization, OutputActivation, PredictionTagKind, SquareMode,
    TagListFormat, TaggingError, TaggingFiles, TaggingResult, TensorLayout, Thresholds,
};
use redseat_log::{LogServiceType, log_error, log_info};
use redseat_onnx::model_files::{self, ModelFile, ModelFileError};

/// The start of the path of a built-in tagger's plugin row: `tagger:<id>`.
pub const PATH_PREFIX: &str = "tagger:";

/// A download that failed is not tried again before this.
const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinTagger {
    /// WD SwinV2 Tagger v3 (`SmilingWolf/wd-swinv2-tagger-v3`, Apache-2.0): Danbooru
    /// tags, characters and rating tags.
    WdV3,
    /// RAM++, Recognize Anything Plus (Apache-2.0), dynamic INT8 ONNX: about 4,585
    /// everyday tags for photos.
    RamPlus,
}

const WD_V3_FILES: &[ModelFile] = &[
    ModelFile {
        name: "model.onnx",
        url: "https://huggingface.co/SmilingWolf/wd-swinv2-tagger-v3/resolve/627aef95638667ddcaa3ac8ae625e88ea5b02f51/model.onnx",
        sha256: "e6774bff34d43bd49f75a47db4ef217dce701c9847b546523eb85ff6dbba1db1",
        size: 467_460_978,
    },
    ModelFile {
        name: "selected_tags.csv",
        url: "https://huggingface.co/SmilingWolf/wd-swinv2-tagger-v3/resolve/627aef95638667ddcaa3ac8ae625e88ea5b02f51/selected_tags.csv",
        sha256: "298633d94d0031d2081c0893f29c82eab7f0df00b08483ba8f29d1e979441217",
        size: 308_468,
    },
];

/// The model is anakhiu's dynamic INT8 quantization of CannotFindObject's ONNX export of
/// the official weights. The tag list and the thresholds are the official files of the
/// recognize-anything repository.
const RAM_PLUS_FILES: &[ModelFile] = &[
    ModelFile {
        name: "ram_plus_int8.onnx",
        url: "https://huggingface.co/anakhiu/ram-plus-onnx-int8/resolve/f5226bd4d7667a08fe475b95dcf0be66c86aa4fb/ram_plus_int8.onnx",
        sha256: "44836da6724dcbdd7446632599c190426af96bd47d4457d47d876b019e10f8bd",
        size: 872_789_856,
    },
    ModelFile {
        name: "ram_tag_list.txt",
        url: "https://raw.githubusercontent.com/xinyu1205/recognize-anything/7cb804a8609e9f4b1a50b7f31436d2df40bb9481/ram/data/ram_tag_list.txt",
        sha256: "5d96d2f7225527480ad773aaac76b6e5c08a18adf6eae9ca7d2ab923d5e7bd8b",
        size: 41_904,
    },
    ModelFile {
        name: "ram_tag_list_threshold.txt",
        url: "https://raw.githubusercontent.com/xinyu1205/recognize-anything/7cb804a8609e9f4b1a50b7f31436d2df40bb9481/ram/data/ram_tag_list_threshold.txt",
        sha256: "b6f81d0de1bc7f9c251af512c413eae976c77dbfbadf700d4e3d90510f4c6447",
        size: 22_016,
    },
];

impl BuiltinTagger {
    pub const ALL: [Self; 2] = [Self::WdV3, Self::RamPlus];

    /// Its id, the start of its tag ids (`<id>:<tag id>`) and of its plugin path.
    pub fn id(self) -> &'static str {
        match self {
            Self::WdV3 => "wd-v3",
            Self::RamPlus => "ram-plus",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::WdV3 => "WD SwinV2 Tagger v3",
            Self::RamPlus => "RAM++ (Recognize Anything Plus)",
        }
    }

    pub fn summary(self) -> String {
        let what = match self {
            Self::WdV3 => {
                "Tags of illustrations and photos: Danbooru tags, characters and rating tags."
            }
            Self::RamPlus => "Everyday tags of photos: about 4,585 objects, scenes and actions.",
        };
        format!(
            "{what} Built in: downloads {} MB on first use.",
            self.download_megabytes()
        )
    }

    /// Where it runs: RAM++ stays on the CPU. Its INT8 layers (integer matrix products)
    /// have no GPU kernel and go back to the CPU anyway: on the GPU it was slower, used
    /// nearly as much CPU and gave other tags at their thresholds (`builtin_gpu_matches_cpu`).
    pub fn device(self) -> super::TaggingDevice {
        match self {
            Self::WdV3 => super::TaggingDevice::Auto,
            Self::RamPlus => super::TaggingDevice::Cpu,
        }
    }

    /// The path of its plugin row.
    pub fn plugin_path(self) -> String {
        format!("{PATH_PREFIX}{}", self.id())
    }

    /// The built-in tagger a plugin row's path names, if it names one.
    pub fn from_path(path: &str) -> Option<Self> {
        let id = path.strip_prefix(PATH_PREFIX)?;
        Self::ALL.into_iter().find(|tagger| tagger.id() == id)
    }

    /// Its folder in the models folder.
    pub fn folder(self) -> &'static str {
        match self {
            Self::WdV3 => "wd-swinv2-tagger-v3",
            Self::RamPlus => "ram-plus-int8",
        }
    }

    pub fn files(self) -> &'static [ModelFile] {
        match self {
            Self::WdV3 => WD_V3_FILES,
            Self::RamPlus => RAM_PLUS_FILES,
        }
    }

    pub fn download_size(self) -> u64 {
        self.files().iter().map(|file| file.size).sum()
    }

    /// [`BuiltinTagger::download_size`] in MB, rounded.
    pub fn download_megabytes(self) -> u64 {
        (self.download_size() + 500_000) / 1_000_000
    }

    pub fn description(self) -> ModelDescription {
        match self {
            // The thresholds of its official demo (the SmilingWolf/wd-tagger space).
            // Rating tags (category 9) are kept as tags, as for custom plugins.
            Self::WdV3 => ModelDescription {
                id_prefix: self.id().into(),
                layout: TensorLayout::Nhwc,
                input_size: Some(448),
                color: ColorOrder::Bgr,
                normalization: Normalization::None,
                square: SquareMode::Pad,
                activation: OutputActivation::Probabilities,
                tag_list: TagListFormat::WdCsv,
                thresholds: Thresholds {
                    global: 0.35,
                    categories: vec![(PredictionTagKind::Character, 0.85)],
                },
            },
            // As `ram/transform.py`: stretched to the square, ImageNet normalization.
            // Every tag has its threshold in the official file; 0.68 is the default of
            // the official code.
            Self::RamPlus => ModelDescription {
                id_prefix: self.id().into(),
                layout: TensorLayout::Nchw,
                input_size: Some(384),
                color: ColorOrder::Rgb,
                normalization: Normalization::IMAGENET,
                square: SquareMode::Resize,
                activation: OutputActivation::Logits,
                tag_list: TagListFormat::PlainList,
                thresholds: Thresholds::global(0.68),
            },
        }
    }

    /// The version a media tagged by it is recorded with: its id and a hash of its
    /// pinned files and of its description, so a change of either has the tagging
    /// pass tag the medias again. See `docs/TAGGING.md` "The tagging pass".
    pub fn version(self) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        for file in self.files() {
            hasher.update(file.name.as_bytes());
            hasher.update(b"\0");
            hasher.update(file.sha256.as_bytes());
            hasher.update(b"\n");
        }
        hasher.update(format!("{:?}", self.description()).as_bytes());
        let digest = hex::encode(hasher.finalize());
        format!("{}/{}", self.id(), &digest[..12])
    }

    /// Whether its files are downloading now. Never starts a download.
    pub fn downloading(self) -> bool {
        matches!(DOWNLOADS.lock().get(&self), Some(Download::Running))
    }

    pub fn directory(self, models_dir: &Path) -> PathBuf {
        models_dir.join(self.folder())
    }

    /// Its files in `models_dir`, once downloaded.
    pub fn tagging_files(self, models_dir: &Path) -> TaggingFiles {
        let directory = self.directory(models_dir);
        let [model, tags, thresholds @ ..] = self.files() else {
            unreachable!("a built-in tagger has a model and a tag list");
        };
        TaggingFiles {
            model: directory.join(model.name),
            tags: directory.join(tags.name),
            thresholds: thresholds.first().map(|file| directory.join(file.name)),
        }
    }

    pub fn files_present(self, models_dir: &Path) -> bool {
        model_files::files_present(&self.directory(models_dir), self.files())
    }

    /// Its tag list file: the second of its files.
    fn tag_list_file(self) -> &'static ModelFile {
        &self.files()[1]
    }

    /// Downloads its missing files. Blocks until done: prefer [`BuiltinTagger::prepare`].
    pub async fn ensure_files(self, models_dir: &Path) -> TaggingResult<()> {
        let report = |message: String| log_info(LogServiceType::Plugin, message);
        let directory = self.directory(models_dir);
        tokio::fs::create_dir_all(&directory).await?;
        for file in self.files() {
            // The tag list may be fetched alone meanwhile (`ensure_tag_list`): never
            // both into one `.tmp`.
            let _fetching = if file.name == self.tag_list_file().name {
                Some(TAG_LIST_FETCH.lock().await)
            } else {
                None
            };
            model_files::ensure_file(&directory, file.name, file.url, file.sha256, &report).await?;
        }
        Ok(())
    }

    /// Its tag list file, fetched alone when missing (it is small, pinned and checked as
    /// the other files): the management of a model's tags reads names without the
    /// model. The model itself stays not downloaded.
    pub async fn ensure_tag_list(self, models_dir: &Path) -> TaggingResult<PathBuf> {
        let directory = self.directory(models_dir);
        let file = self.tag_list_file();
        let path = directory.join(file.name);
        if path.exists() {
            return Ok(path);
        }
        let _fetching = TAG_LIST_FETCH.lock().await;
        tokio::fs::create_dir_all(&directory).await?;
        let report = |message: String| log_info(LogServiceType::Plugin, message);
        model_files::ensure_file(&directory, file.name, file.url, file.sha256, &report).await?;
        Ok(path)
    }

    /// Whether it can run now. When its files are missing, starts their download in the
    /// background (unless it runs already, or failed less than [`RETRY_AFTER`] ago) and
    /// answers [`Readiness::Downloading`]: the caller skips the model meanwhile.
    pub fn prepare(self, models_dir: &Path) -> Readiness {
        DOWNLOADS.prepare(
            self,
            Instant::now(),
            || self.files_present(models_dir),
            || {
                log_info(
                    LogServiceType::Plugin,
                    format!(
                        "Downloading the {} tagging model ({} MB) into {}: medias tagged meanwhile skip it",
                        self.name(),
                        self.download_megabytes(),
                        self.directory(models_dir).display()
                    ),
                );
                let models_dir = models_dir.to_path_buf();
                async move {
                    let result = self.ensure_files(&models_dir).await;
                    match &result {
                        Ok(()) => log_info(
                            LogServiceType::Plugin,
                            format!("The {} tagging model is downloaded", self.name()),
                        ),
                        Err(error) => log_error(
                            LogServiceType::Plugin,
                            format!(
                                "Unable to download the {} tagging model, tried again in {} minutes: {error}",
                                self.name(),
                                RETRY_AFTER.as_secs() / 60
                            ),
                        ),
                    }
                    result
                }
            },
        )
    }
}

/// Whether a built-in tagger can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// Its files are downloading (or their download failed a moment ago).
    Downloading,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Download {
    Running,
    Failed(Instant),
}

/// The downloads of the built-in taggers' files: at most one at a time per tagger, and
/// none again before [`RETRY_AFTER`] once one failed.
#[derive(Default)]
struct Downloads {
    states: Mutex<HashMap<BuiltinTagger, Download>>,
}

impl Downloads {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<BuiltinTagger, Download>> {
        self.states.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// [`Readiness::Ready`] when `present` says the files are there. Otherwise spawns
    /// the future of `download` unless a download of `tagger` runs, or failed less than
    /// [`RETRY_AFTER`] before `now`.
    fn prepare<F, E>(
        &'static self,
        tagger: BuiltinTagger,
        now: Instant,
        present: impl Fn() -> bool,
        download: impl FnOnce() -> F,
    ) -> Readiness
    where
        F: Future<Output = Result<(), E>> + Send + 'static,
    {
        if present() {
            return Readiness::Ready;
        }
        {
            let mut states = self.lock();
            match states.get(&tagger) {
                Some(Download::Running) => return Readiness::Downloading,
                Some(Download::Failed(at)) if now.saturating_duration_since(*at) < RETRY_AFTER => {
                    return Readiness::Downloading;
                }
                _ => {}
            }
            // Again under the lock: a download that ended since the first look renamed
            // its files before letting go of its state.
            if present() {
                return Readiness::Ready;
            }
            states.insert(tagger, Download::Running);
        }
        // Made before the spawn: whatever ends the download, its state is cleared.
        let guard = DownloadGuard {
            downloads: self,
            tagger,
            ended: false,
        };
        let future = download();
        tokio::spawn(async move {
            let mut guard = guard;
            let result = future.await;
            guard.end(result.is_ok());
        });
        Readiness::Downloading
    }
}

/// Clears the state of a download when it ends. Dropped before [`DownloadGuard::end`]
/// (a panic, an aborted task), it records a failure.
struct DownloadGuard {
    downloads: &'static Downloads,
    tagger: BuiltinTagger,
    ended: bool,
}

impl DownloadGuard {
    fn end(&mut self, succeeded: bool) {
        self.ended = true;
        let mut states = self.downloads.lock();
        if succeeded {
            states.remove(&self.tagger);
        } else {
            states.insert(self.tagger, Download::Failed(Instant::now()));
        }
    }
}

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        if !self.ended {
            self.downloads
                .lock()
                .insert(self.tagger, Download::Failed(Instant::now()));
            log_error(
                LogServiceType::Plugin,
                format!(
                    "The download of the {} tagging model stopped, tried again in {} minutes",
                    self.tagger.name(),
                    RETRY_AFTER.as_secs() / 60
                ),
            );
        }
    }
}

static DOWNLOADS: LazyLock<Downloads> = LazyLock::new(Downloads::default);

/// Held while a built-in tagger's tag list file downloads, alone or with the model.
static TAG_LIST_FETCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl From<ModelFileError> for TaggingError {
    fn from(error: ModelFileError) -> Self {
        match error {
            ModelFileError::Io(error) => Self::Io(error),
            ModelFileError::Download(message) => Self::Download(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The version a media tagged by a built-in model is recorded with. Changing it has
    /// the tagging pass tag every media of every library again: it moves only with the
    /// files or the description of the model, on purpose.
    #[test]
    fn versions_are_pinned() {
        assert_eq!(BuiltinTagger::WdV3.version(), "wd-v3/385e7f992534");
        assert_eq!(BuiltinTagger::RamPlus.version(), "ram-plus/18597052ff29");
    }

    #[test]
    fn ids_and_paths() {
        assert_eq!(BuiltinTagger::WdV3.plugin_path(), "tagger:wd-v3");
        assert_eq!(BuiltinTagger::RamPlus.plugin_path(), "tagger:ram-plus");
        for tagger in BuiltinTagger::ALL {
            assert_eq!(
                BuiltinTagger::from_path(&tagger.plugin_path()),
                Some(tagger)
            );
            assert_eq!(tagger.description().id_prefix, tagger.id());
        }
        assert_eq!(BuiltinTagger::from_path("wd-v1-4-tags.onnx"), None);
        assert_eq!(BuiltinTagger::from_path("tagger:other"), None);
        assert_eq!(BuiltinTagger::from_path("gallery-dl:wd-v3"), None);
    }

    #[test]
    fn wd_v3_description() {
        let description = BuiltinTagger::WdV3.description();
        assert_eq!(description.layout, TensorLayout::Nhwc);
        assert_eq!(description.input_size, Some(448));
        assert_eq!(description.color, ColorOrder::Bgr);
        assert_eq!(description.normalization, Normalization::None);
        assert_eq!(description.square, SquareMode::Pad);
        assert_eq!(description.activation, OutputActivation::Probabilities);
        assert_eq!(description.tag_list, TagListFormat::WdCsv);
        let thresholds = &description.thresholds;
        assert_eq!(
            thresholds.threshold_for(&PredictionTagKind::Tag, None),
            0.35
        );
        assert_eq!(
            thresholds.threshold_for(&PredictionTagKind::Character, None),
            0.85
        );
        // Rating tags are kept like general tags.
        assert_eq!(
            thresholds.threshold_for(&PredictionTagKind::Category, None),
            0.35
        );
    }

    #[test]
    fn ram_plus_description() {
        let description = BuiltinTagger::RamPlus.description();
        assert_eq!(description.layout, TensorLayout::Nchw);
        assert_eq!(description.input_size, Some(384));
        assert_eq!(description.color, ColorOrder::Rgb);
        assert_eq!(description.normalization, Normalization::IMAGENET);
        assert_eq!(description.square, SquareMode::Resize);
        assert_eq!(description.activation, OutputActivation::Logits);
        assert_eq!(description.tag_list, TagListFormat::PlainList);
        assert_eq!(description.thresholds, Thresholds::global(0.68));
    }

    #[test]
    fn every_file_is_pinned_and_checked() {
        for tagger in BuiltinTagger::ALL {
            let files = tagger.files();
            assert!(files.len() >= 2, "{tagger:?} has a model and a tag list");
            for file in files {
                assert!(
                    model_files::is_pinned(file.url),
                    "{} is not pinned",
                    file.url
                );
                assert!(!file.url.contains("/main/"), "{}", file.url);
                assert!(model_files::is_sha256(file.sha256), "{}", file.name);
                assert!(
                    file.url.ends_with(&format!("/{}", file.name)),
                    "{}",
                    file.url
                );
                assert!(file.size > 0);
            }
        }
        // Each tagger has its own folder.
        assert_ne!(
            BuiltinTagger::WdV3.folder(),
            BuiltinTagger::RamPlus.folder()
        );
    }

    #[test]
    fn files_in_the_models_folder() {
        let models = Path::new("models");
        let wd = BuiltinTagger::WdV3.tagging_files(models);
        assert_eq!(wd.model, Path::new("models/wd-swinv2-tagger-v3/model.onnx"));
        assert_eq!(
            wd.tags,
            Path::new("models/wd-swinv2-tagger-v3/selected_tags.csv")
        );
        assert_eq!(wd.thresholds, None);
        let ram = BuiltinTagger::RamPlus.tagging_files(models);
        assert_eq!(
            ram.model,
            Path::new("models/ram-plus-int8/ram_plus_int8.onnx")
        );
        assert_eq!(ram.tags, Path::new("models/ram-plus-int8/ram_tag_list.txt"));
        assert_eq!(
            ram.thresholds,
            Some(PathBuf::from(
                "models/ram-plus-int8/ram_tag_list_threshold.txt"
            ))
        );
        assert!(BuiltinTagger::RamPlus.summary().contains("873 MB"));
        assert!(BuiltinTagger::WdV3.summary().contains("468 MB"));
    }

    #[tokio::test]
    async fn ready_when_its_files_are_there() {
        let models =
            std::env::temp_dir().join(format!("redseat-builtin-tagger-{}", std::process::id()));
        let directory = BuiltinTagger::WdV3.directory(&models);
        std::fs::create_dir_all(&directory).unwrap();
        for file in BuiltinTagger::WdV3.files() {
            std::fs::write(directory.join(file.name), b"x").unwrap();
        }
        assert_eq!(BuiltinTagger::WdV3.prepare(&models), Readiness::Ready);
        let _ = std::fs::remove_dir_all(models);
    }

    /// A tracker of its own, so tests never share their state.
    fn downloads() -> &'static Downloads {
        Box::leak(Box::default())
    }

    fn state(downloads: &Downloads) -> Option<Download> {
        downloads.lock().get(&BuiltinTagger::WdV3).copied()
    }

    /// Waits for the spawned download to end, at most two seconds.
    async fn ended(downloads: &Downloads) {
        for _ in 0..200 {
            if state(downloads) != Some(Download::Running) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the download never ended");
    }

    type Started = std::sync::Arc<std::sync::atomic::AtomicUsize>;

    fn started_count(started: &Started) -> usize {
        started.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Prepares the tagger as missing, with a download that counts its starts and ends
    /// with `result`.
    fn prepare_missing(
        downloads: &'static Downloads,
        now: Instant,
        started: &Started,
        result: Result<(), String>,
    ) -> Readiness {
        let started = started.clone();
        downloads.prepare(
            BuiltinTagger::WdV3,
            now,
            || false,
            move || {
                started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move { result }
            },
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_prepares_start_one_download() {
        let downloads = downloads();
        let started = Started::default();
        let (release, released) = tokio::sync::watch::channel(false);
        let tasks: Vec<_> = (0..16)
            .map(|_| {
                let started = started.clone();
                let mut released = released.clone();
                tokio::spawn(async move {
                    downloads.prepare(
                        BuiltinTagger::WdV3,
                        Instant::now(),
                        || false,
                        move || {
                            started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            async move {
                                let _ = released.wait_for(|released| *released).await;
                                Ok::<(), String>(())
                            }
                        },
                    )
                })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap(), Readiness::Downloading);
        }
        assert_eq!(started_count(&started), 1);
        assert_eq!(state(downloads), Some(Download::Running));

        release.send(true).unwrap();
        ended(downloads).await;
        // Done: its state is cleared.
        assert_eq!(state(downloads), None);
    }

    #[tokio::test]
    async fn present_files_are_ready_without_a_download() {
        let downloads = downloads();
        let started = Started::default();
        let readiness = downloads.prepare(
            BuiltinTagger::WdV3,
            Instant::now(),
            || true,
            || {
                started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Ok::<(), String>(()) }
            },
        );
        assert_eq!(readiness, Readiness::Ready);
        assert_eq!(started_count(&started), 0);
    }

    #[tokio::test]
    async fn files_downloaded_meanwhile_are_seen_under_the_lock() {
        let downloads = downloads();
        let started = Started::default();
        // Missing at the first look, there at the second: a download ended in between.
        let looks = std::sync::atomic::AtomicUsize::new(0);
        let readiness = downloads.prepare(
            BuiltinTagger::WdV3,
            Instant::now(),
            || looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0,
            || {
                started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Ok::<(), String>(()) }
            },
        );
        assert_eq!(readiness, Readiness::Ready);
        assert_eq!(started_count(&started), 0);
        assert_eq!(state(downloads), None);
    }

    #[tokio::test]
    async fn a_failed_download_is_retried_only_after_a_while() {
        let downloads = downloads();
        let started = Started::default();
        let readiness = prepare_missing(downloads, Instant::now(), &started, Err("refused".into()));
        assert_eq!(readiness, Readiness::Downloading);
        ended(downloads).await;
        assert!(matches!(state(downloads), Some(Download::Failed(_))));
        assert_eq!(started_count(&started), 1);

        // Not before RETRY_AFTER.
        let readiness = prepare_missing(downloads, Instant::now(), &started, Ok(()));
        assert_eq!(readiness, Readiness::Downloading);
        assert_eq!(started_count(&started), 1);

        // After it, tried again.
        let later = Instant::now() + RETRY_AFTER + Duration::from_secs(1);
        let readiness = prepare_missing(downloads, later, &started, Ok(()));
        assert_eq!(readiness, Readiness::Downloading);
        assert_eq!(started_count(&started), 2);
        ended(downloads).await;
        assert_eq!(state(downloads), None);
    }

    #[tokio::test]
    async fn a_download_that_panics_is_recorded_as_failed() {
        let downloads = downloads();
        let readiness = downloads.prepare(
            BuiltinTagger::WdV3,
            Instant::now(),
            || false,
            || async {
                if true {
                    panic!("the download panicked");
                }
                Ok::<(), String>(())
            },
        );
        assert_eq!(readiness, Readiness::Downloading);
        ended(downloads).await;
        assert!(matches!(state(downloads), Some(Download::Failed(_))));
    }

    fn init_tls() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }

    /// The model folder of the smoke tests: `REDSEAT_TAGGING_TEST_MODELS`, else a
    /// folder of the temporary directory (kept, so a second run downloads nothing).
    fn smoke_models_dir() -> PathBuf {
        init_tls();
        std::env::var("REDSEAT_TAGGING_TEST_MODELS")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("redseat-tagging-models"))
    }

    async fn smoke(tagger: BuiltinTagger) -> Vec<String> {
        let models = smoke_models_dir();
        tagger.ensure_files(&models).await.unwrap();
        let started = Instant::now();
        let model = super::super::Tagger::load_async(
            tagger.tagging_files(&models),
            tagger.description(),
            super::super::TaggingDevice::Auto,
        )
        .await
        .unwrap();
        println!(
            "{} loaded in {:?}, on the GPU: {} {:?}",
            tagger.name(),
            started.elapsed(),
            model.on_gpu(),
            model.gpu_error()
        );
        let image =
            std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test_data/image.jpg"))
                .unwrap();
        let started = Instant::now();
        let tags = model.tag_image_async(image).await.unwrap();
        println!("tagged in {:?}", started.elapsed());
        for tag in &tags {
            println!("{:.1} {} ({})", tag.probability, tag.tag.name, tag.tag.id);
        }
        assert!(!tags.is_empty());
        assert!(
            tags.iter()
                .all(|tag| tag.tag.id.starts_with(&format!("{}:", tagger.id())))
        );
        tags.into_iter().map(|tag| tag.tag.name).collect()
    }

    /// Downloads WD v3 (about 468 MB) and tags a sample image. Run with
    /// `cargo test -p redseat-tagging builtin_wd_v3_smoke -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "downloads the model"]
    async fn builtin_wd_v3_smoke() {
        smoke(BuiltinTagger::WdV3).await;
    }

    /// The same tags on the GPU as on the CPU, and the time and CPU time of each: a load
    /// then a video's worth of frames (22), at their size (512). The built-in models that
    /// run on the GPU, or every one with `REDSEAT_TAGGING_TEST_ALL` (to see if one should).
    /// Needs a `gpu` build. Run with
    /// `cargo test --features gpu -p redseat-tagging builtin_gpu_matches_cpu -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "downloads the models, needs a GPU"]
    async fn builtin_gpu_matches_cpu() {
        use super::super::{Tagger, TaggingDevice};
        assert!(redseat_onnx::onnx::gpu_supported(), "no GPU in this build");
        let models = smoke_models_dir();
        // At the size of the frames and thumbnails a media is tagged from.
        let image =
            image::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test_data/image.jpg"))
                .unwrap()
                .thumbnail(512, 512);
        let all = std::env::var("REDSEAT_TAGGING_TEST_ALL").is_ok();
        for tagger in BuiltinTagger::ALL {
            if !all && tagger.device() == TaggingDevice::Cpu {
                continue;
            }
            tagger.ensure_files(&models).await.unwrap();
            let mut runs = Vec::new();
            for device in [TaggingDevice::Cpu, TaggingDevice::Auto] {
                let started = Instant::now();
                let model =
                    Tagger::load_async(tagger.tagging_files(&models), tagger.description(), device)
                        .await
                        .unwrap();
                let loaded = started.elapsed();
                assert_eq!(
                    model.on_gpu(),
                    device == TaggingDevice::Auto,
                    "{:?}",
                    model.gpu_error()
                );
                let started = Instant::now();
                let cpu = redseat_onnx::onnx::process_cpu_time();
                let mut tags = Vec::new();
                for _ in 0..22 {
                    tags = model.tag_decoded(&image).unwrap();
                }
                println!(
                    "{} {device:?}: loaded in {loaded:?}, 22 images in {:?}, CPU time {:?}",
                    tagger.name(),
                    started.elapsed(),
                    redseat_onnx::onnx::process_cpu_time() - cpu
                );
                runs.push(tags);
            }
            let ids = |tags: &[super::super::PredictionTagResult]| -> Vec<(String, f32)> {
                tags.iter()
                    .map(|tag| (tag.tag.id.clone(), tag.probability))
                    .collect()
            };
            println!("CPU {:?}", ids(&runs[0]));
            println!("GPU {:?}", ids(&runs[1]));
            let names = |tags: &[super::super::PredictionTagResult]| -> Vec<String> {
                let mut names: Vec<String> = tags.iter().map(|tag| tag.tag.id.clone()).collect();
                names.sort();
                names
            };
            assert_eq!(names(&runs[0]), names(&runs[1]), "{}", tagger.name());
            for cpu in &runs[0] {
                let gpu = runs[1].iter().find(|gpu| gpu.tag.id == cpu.tag.id).unwrap();
                assert!(
                    (cpu.probability - gpu.probability).abs() < 1.0,
                    "{}: {} on the CPU, {} on the GPU",
                    cpu.tag.id,
                    cpu.probability,
                    gpu.probability
                );
            }
        }
    }

    /// Downloads RAM++ (about 873 MB) and tags a sample image. Run with
    /// `cargo test -p redseat-tagging builtin_ram_plus_smoke -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "downloads the model"]
    async fn builtin_ram_plus_smoke() {
        let names = smoke(BuiltinTagger::RamPlus).await;
        assert!(names.iter().any(|name| name == "mask"), "{names:?}");
    }
}
