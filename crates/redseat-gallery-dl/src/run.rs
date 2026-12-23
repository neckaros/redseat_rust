//! One run of gallery-dl on a link, its JSON lines read into posts and their files.
//!
//! gallery-dl runs as `-j` (its messages as JSON, one per line with
//! `output.jsonl`): a Directory message `[2, {post}]` starts each post, its files
//! follow as `[3, url, {fields}]`, a link to read instead is `[6, url, {..}]` (a
//! profile answering its media page), and a failure is `[-1, {"error", "message"}]`
//! (the exit code stays 0; 64 for a link it doesn't read). A run reading no post but
//! such links runs again on them, in order, until one reads posts (gallery-dl's own
//! `-J` fails with `output.jsonl`).
//!
//! A run that keeps the cookies the site sets ([`GalleryDlRun::keep_cookies`], a file
//! of a page: some hosts answer the file only with the cookies their page gave) runs as a
//! download instead (`--no-download`: no file is fetched, but gallery-dl writes its
//! cookies back to its cookies file, which `-j` never does: a copy of the run's own). Its post processors print each post, file and link
//! to read instead as a line `redseat:<post|file|child>\t{fields}` (a file's link in
//! `_url`), read as the messages above; its failure is its last `[site][error]` line.
//!
//! One run at a time per site: a run needs the site's [`SiteTurn`], which also guards
//! the site's cookies file. A run lasts at most [`RUN_TIMEOUT`].

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock},
    time::Duration,
};

use nanoid::nanoid;
use redseat_process::ProcessTree;
use rs_plugin_common_interfaces::request::{RsCookie, RsManifestKind, RsRequestManifest};
use serde_json::Value;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, BufReader},
    process::Command,
    sync::{Mutex as AsyncMutex, OwnedMutexGuard},
};

use super::{CHECK_REQUIRED, GalleryDlError, GalleryDlResult, binary, local_file_path};

/// The longest a run lasts, and a call waits for its site's turn.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(2 * 60);
/// Exit code of gallery-dl for a link it doesn't read.
const UNSUPPORTED_URL_EXIT: i32 = 64;
/// How many times a run follows the links it was answered instead of posts, and how
/// many of them each time.
const MAX_QUEUE_DEPTH: usize = 2;
const MAX_QUEUED: usize = 4;

static TURNS: LazyLock<std::sync::Mutex<HashMap<String, Arc<AsyncMutex<()>>>>> =
    LazyLock::new(Default::default);

fn get_mime_from_filename(path: &str) -> Option<String> {
    let mime = mime_guess::from_path(path);
    if let Some(mime) = mime.first() {
        Some(mime.to_string())
    } else if path.ends_with(".heic") {
        Some("image/heic".to_string())
    } else {
        None
    }
}

/// The turn of a site: while it is held, no other run of the site starts.
pub struct SiteTurn {
    category: String,
    _guard: OwnedMutexGuard<()>,
}

impl SiteTurn {
    pub fn category(&self) -> &str {
        &self.category
    }
}

/// Waits for the site's turn, at most `wait`: `None` when it stayed busy.
pub async fn site_turn(category: &str, wait: Duration) -> Option<SiteTurn> {
    let lock = TURNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(category.to_string())
        .or_default()
        .clone();
    let guard = tokio::time::timeout(wait, lock.lock_owned()).await.ok()?;
    Some(SiteTurn {
        category: category.to_string(),
        _guard: guard,
    })
}

/// What to run gallery-dl on.
#[derive(Debug, Clone, Default)]
pub struct GalleryDlRun {
    pub url: String,
    /// Options of the site by name (its credential's, then the run's own), written to the
    /// run's config file under `extractor.<category>`.
    pub options: Vec<(String, String)>,
    /// Only these posts, counted from 1 (`--post-range`, or the
    /// site's own).
    pub posts: Option<(usize, usize)>,
    /// Keep the cookies the site sets during the run ([`GalleryDlOutput::cookies`]): a
    /// file's link may open only with them. Run as a download (see the module's doc).
    pub keep_cookies: bool,
}

/// What a run read.
#[derive(Debug, Clone, Default)]
pub struct GalleryDlOutput {
    /// The posts with files, in the order the site lists them.
    pub posts: Vec<GalleryDlPost>,
    /// Every post started, empty ones too: whether a page was full.
    pub listed: usize,
    /// The links gallery-dl answered to read instead (Queue messages).
    pub queued: Vec<String>,
    /// What cut the list after the posts read, when the site must be left alone
    /// ([`ends_reads`]).
    pub stopped: Option<GalleryDlError>,
    /// The cookies the site set during the run ([`GalleryDlRun::keep_cookies`]), never
    /// one given to it (a credential's, a site session's).
    pub cookies: Vec<RsCookie>,
}

/// Whether nothing else is asked of the site after a failure of this code: a refused
/// credential, an anti-bot check, a rate limit or the time limit.
pub fn ends_reads(code: i32) -> bool {
    matches!(code, 401 | 428 | 429 | 504)
}

/// The run's failure with the code [`CHECK_REQUIRED`] (an anti-bot check) told as
/// plugins tell it: the message is the link that met the check, where a person passes
/// it.
fn with_check_url(
    result: GalleryDlResult<GalleryDlOutput>,
    url: &str,
) -> GalleryDlResult<GalleryDlOutput> {
    let check = |error: &mut GalleryDlError| {
        if error.code == CHECK_REQUIRED {
            error.message = url.to_string();
        }
    };
    match result {
        Ok(mut output) => {
            if let Some(stopped) = output.stopped.as_mut() {
                check(stopped);
            }
            Ok(output)
        }
        Err(mut error) => {
            check(&mut error);
            Err(error)
        }
    }
}

/// A post: the fields of its Directory message and its files.
#[derive(Debug, Clone, Default)]
pub struct GalleryDlPost {
    pub category: String,
    pub fields: Value,
    pub files: Vec<GalleryDlFile>,
}

/// A file of a post: its link and fields (the post's, with `num`, `filename`,
/// `extension`, `_http_headers`...).
#[derive(Debug, Clone, Default)]
pub struct GalleryDlFile {
    pub url: String,
    pub fields: Value,
}

impl GalleryDlPost {
    /// What tells this post from another, day after day: its link (`post_url`, `url`,
    /// `permalink`), else one the server builds for the sites it knows (Bluesky,
    /// Twitter, TikTok), else `{category}:{id}`.
    pub fn key(&self) -> Option<String> {
        let link = ["post_url", "url", "permalink"]
            .iter()
            .filter_map(|field| str_field(&self.fields, field))
            .find(|link| link.starts_with("http"));
        if let Some(link) = link {
            return Some(link.to_string());
        }
        let author = |field: &str| self.fields.get("author").and_then(|a| str_field(a, field));
        match self.category.as_str() {
            "bluesky" => {
                if let (Some(handle), Some(id)) = (author("handle"), self.id()) {
                    return Some(format!("https://bsky.app/profile/{handle}/post/{id}"));
                }
            }
            "twitter" => {
                if let (Some(name), Some(id)) = (author("name"), id_field(&self.fields, "tweet_id"))
                {
                    return Some(format!("https://x.com/{name}/status/{id}"));
                }
            }
            "tiktok" => {
                if let (Some(name), Some(id)) = (author("uniqueId"), self.id()) {
                    return Some(format!("https://www.tiktok.com/@{name}/video/{id}"));
                }
            }
            _ => {}
        }
        self.id().map(|id| format!("{}:{}", self.category, id))
    }

    fn id(&self) -> Option<String> {
        id_field(&self.fields, "post_id").or_else(|| id_field(&self.fields, "id"))
    }

    /// The post's text: its first field among `content`, `text`, `description`,
    /// `caption`, `desc`.
    pub fn text(&self) -> Option<&str> {
        ["content", "text", "description", "caption", "desc"]
            .iter()
            .filter_map(|field| str_field(&self.fields, field))
            .find(|text| !text.trim().is_empty())
    }

    pub fn title(&self) -> Option<&str> {
        str_field(&self.fields, "title").filter(|title| !title.trim().is_empty())
    }

    /// When it was posted (ms since epoch), from `date` (`YYYY-MM-DD HH:MM:SS`, UTC).
    pub fn created(&self) -> Option<i64> {
        date_millis(str_field(&self.fields, "date")?)
    }
}

impl GalleryDlFile {
    /// `{filename}.{extension}`, the post's id in place of an empty name (TikTok's
    /// videos).
    pub fn filename(&self) -> Option<String> {
        let name = match str_field(&self.fields, "filename")? {
            "" => id_field(&self.fields, "id")?,
            name => name.to_string(),
        };
        Some(match str_field(&self.fields, "extension") {
            Some(extension) if !extension.is_empty() => format!("{name}.{extension}"),
            _ => name,
        })
    }

    /// The headers its download needs (`_http_headers`).
    pub fn headers(&self) -> Vec<(String, String)> {
        string_pairs(self.fields.get("_http_headers"))
    }

    /// The cover picture a site gives a file (`display_url`: a video's, on Instagram; a
    /// cover given as a file of its own is put there, see [`Self::is_cover`]; else
    /// `thumbnail`, as file hosts give one), when it is a link.
    pub fn cover_url(&self) -> Option<&str> {
        ["display_url", "thumbnail"]
            .into_iter()
            .filter_map(|field| str_field(&self.fields, field))
            .find(|url| url.starts_with("http"))
    }

    /// Whether this file is only the cover of the video before it (a `type` of `preview`
    /// on Twitter, `cover` on TikTok).
    fn is_cover(&self) -> bool {
        matches!(
            str_field(&self.fields, "type"),
            Some("preview") | Some("cover")
        )
    }

    fn is_video(&self) -> bool {
        self.ytdl_url().is_some()
            || (self.filename())
                .and_then(|name| get_mime_from_filename(&name))
                .is_some_and(|mime| mime.starts_with("video/"))
    }

    /// A video gallery-dl leaves to yt-dlp (`ytdl:<link>`): that link.
    pub fn ytdl_url(&self) -> Option<&str> {
        self.url.strip_prefix("ytdl:")
    }

    /// The streaming manifest of a video left to yt-dlp, when gallery-dl gives one
    /// (`_ytdl_manifest`, `dash` or `hls`): read instead of opening the link, as
    /// gallery-dl's own downloader does. Its data (`_ytdl_manifest_data`), else the link
    /// is the manifest's; the first of its `_fallback` links.
    pub fn manifest(&self) -> Option<RsRequestManifest> {
        self.ytdl_url()?;
        let kind = match str_field(&self.fields, "_ytdl_manifest")? {
            "dash" => RsManifestKind::Dash,
            "hls" => RsManifestKind::Hls,
            _ => return None,
        };
        let fallback = self
            .fields
            .get("_fallback")
            .and_then(Value::as_array)
            .and_then(|links| links.iter().filter_map(Value::as_str).next())
            .map(str::to_string);
        Some(RsRequestManifest {
            kind,
            data: str_field(&self.fields, "_ytdl_manifest_data").map(str::to_string),
            fallback,
        })
    }

    /// The headers reading its manifest needs (`_ytdl_manifest_headers`).
    pub fn manifest_headers(&self) -> Vec<(String, String)> {
        string_pairs(self.fields.get("_ytdl_manifest_headers"))
    }

    /// The cookies reading its manifest needs (`_ytdl_manifest_cookies`, an object or a
    /// list of name and value pairs), as name and value.
    pub fn manifest_cookies(&self) -> Vec<(String, String)> {
        string_pairs(self.fields.get("_ytdl_manifest_cookies"))
    }

    pub fn created(&self) -> Option<i64> {
        date_millis(str_field(&self.fields, "date")?)
    }

    pub fn description(&self) -> Option<&str> {
        str_field(&self.fields, "description").filter(|text| !text.trim().is_empty())
    }

    /// Its size in bytes, when the site gives one (`size` or `filesize`, as file hosts
    /// do): a whole number, or one written as text.
    pub fn size(&self) -> Option<u64> {
        ["size", "filesize"].into_iter().find_map(|field| {
            match self.fields.get(field)? {
                Value::Number(size) => size.as_u64(),
                Value::String(size) => size.trim().parse().ok(),
                _ => None,
            }
            .filter(|size| *size > 0)
        })
    }
}

fn str_field<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field)?.as_str()
}

/// Names and string values: of an object, or of a list of `[name, value]` pairs.
fn string_pairs(value: Option<&Value>) -> Vec<(String, String)> {
    match value {
        Some(Value::Object(pairs)) => pairs
            .iter()
            .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_string())))
            .collect(),
        Some(Value::Array(pairs)) => pairs
            .iter()
            .filter_map(|pair| match pair.as_array()?.as_slice() {
                [name, value] => Some((name.as_str()?.to_string(), value.as_str()?.to_string())),
                _ => None,
            })
            .collect(),
        _ => vec![],
    }
}

/// An id, a string or a number.
fn id_field(value: &Value, field: &str) -> Option<String> {
    match value.get(field)? {
        Value::String(id) if !id.is_empty() => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

fn date_millis(date: &str) -> Option<i64> {
    chrono::NaiveDateTime::parse_from_str(date, "%Y-%m-%d %H:%M:%S%.f")
        .ok()
        .map(|date| date.and_utc().timestamp_millis())
}

// region: messages

/// Reads gallery-dl's messages, line by line, into posts.
#[derive(Debug, Default)]
pub struct MessageReader {
    category: String,
    output: GalleryDlOutput,
    /// Whether the last Directory started a post with files (an empty post's files,
    /// if any, are dropped with it).
    in_post: bool,
    error: Option<GalleryDlError>,
}

impl MessageReader {
    pub fn new(category: &str) -> Self {
        Self {
            category: category.to_string(),
            ..Default::default()
        }
    }

    /// A line of a run: a message of `-j`, or a marked line of a run keeping its cookies
    /// ([`session_message`]); any other line is skipped.
    pub fn push_line(&mut self, line: &str) {
        let message = match session_message(line) {
            Some(message) => message,
            None => match serde_json::from_str::<Value>(line.trim()) {
                Ok(Value::Array(message)) => message,
                _ => return,
            },
        };
        match message.first().and_then(Value::as_i64) {
            Some(2) => {
                let fields = message.get(1).cloned().unwrap_or_default();
                self.output.listed += 1;
                self.in_post = fields.get("count").and_then(Value::as_u64) != Some(0);
                if self.in_post {
                    self.output.posts.push(GalleryDlPost {
                        category: str_field(&fields, "category")
                            .unwrap_or(&self.category)
                            .to_string(),
                        fields,
                        files: vec![],
                    });
                }
            }
            Some(3) => {
                let (Some(url), Some(post)) = (
                    message.get(1).and_then(Value::as_str),
                    self.output.posts.last_mut().filter(|_| self.in_post),
                ) else {
                    return;
                };
                let file = GalleryDlFile {
                    url: url.to_string(),
                    fields: message.get(2).cloned().unwrap_or_default(),
                };
                // A video's cover is no file of the post: it goes with its video.
                if file.is_cover()
                    && let Some(video) = post.files.last_mut().filter(|file| file.is_video())
                    && let Some(fields) = video.fields.as_object_mut()
                {
                    fields.insert("display_url".to_string(), Value::String(file.url));
                    return;
                }
                post.files.push(file);
            }
            Some(6) => {
                if let Some(url) = message.get(1).and_then(Value::as_str) {
                    self.output.queued.push(url.to_string());
                }
            }
            Some(-1) => {
                let fields = message.get(1).cloned().unwrap_or_default();
                let class = str_field(&fields, "error").unwrap_or("Error");
                let text = str_field(&fields, "message").unwrap_or_default();
                self.error = Some(GalleryDlError::new(
                    error_code(class, text),
                    format!("{class}: {text}"),
                ));
            }
            _ => {}
        }
    }

    /// What the run read: its posts when it read some (a failure after them only cuts
    /// the list, see [`GalleryDlOutput::stopped`]), else its failure.
    pub fn finish(mut self, failure: Option<GalleryDlError>) -> GalleryDlResult<GalleryDlOutput> {
        self.output.posts.retain(|post| !post.files.is_empty());
        let failure = failure.or(self.error);
        if !self.output.posts.is_empty() {
            self.output.stopped = failure.filter(|error| ends_reads(error.code));
            return Ok(self.output);
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(self.output),
        }
    }
}

/// A line a post processor of a run keeping its cookies prints (`redseat:post`, `file`
/// or `child`, a tab, the fields as JSON) as the `-j` message it stands for: a post's
/// Directory, a file (its link in `_url`), a link to read instead.
fn session_message(line: &str) -> Option<Vec<Value>> {
    let (kind, fields) = line.strip_prefix("redseat:")?.split_once('\t')?;
    let fields: Value = serde_json::from_str(fields.trim()).ok()?;
    let url = || str_field(&fields, "_url").map(|url| Value::String(url.to_string()));
    Some(match kind {
        "post" => vec![2.into(), fields],
        "file" => vec![3.into(), url()?, fields],
        "child" => vec![6.into(), url()?],
        _ => return None,
    })
}

/// The classes of gallery-dl's failures a download logs as `Class: message`; any other
/// failure (an `AbortExtraction`) logs its message only.
const ERROR_CLASSES: [&str; 13] = [
    "AuthenticationError",
    "AuthorizationError",
    "AuthRequired",
    "ChallengeError",
    "HttpError",
    "NotFoundError",
    "ExtractionError",
    "FormatError",
    "FilenameFormatError",
    "DirectoryFormatError",
    "FilterError",
    "InputFileError",
    "NoExtractorError",
];

/// The failure a line of gallery-dl's log tells (`[site][error] Class: message`, or only
/// the message for an `AbortExtraction`), as a `-j` failure is read. Lines that aren't
/// the site's are skipped: gallery-dl's own (`[gallery-dl]`, an unsupported link), its
/// downloaders' and post processors', and its cookies file's (written after the failure).
fn error_line(line: &str) -> Option<GalleryDlError> {
    let rest = line.strip_prefix('[')?;
    let (logger, message) = rest.split_once("][error] ")?;
    let not_the_site = ["gallery-dl", "download", "downloader", "postprocessor"]
        .iter()
        .any(|other| logger == *other || logger.starts_with(&format!("{other}.")));
    if not_the_site || message.trim().is_empty() || message.starts_with("cookies: ") {
        return None;
    }
    let (class, text) = match message.split_once(": ") {
        Some((class, text)) if ERROR_CLASSES.contains(&class) => (class, text),
        _ => ("AbortExtraction", message),
    };
    Some(GalleryDlError::new(
        error_code(class, text),
        format!("{class}: {text}"),
    ))
}

/// The code a plugin answers for a gallery-dl failure (its class and message).
pub fn error_code(class: &str, message: &str) -> i32 {
    let message = message.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| message.contains(word));
    if has(&["rate limit exceeded"]) {
        return 429;
    }
    match class {
        "AuthenticationError" | "AuthRequired" => 401,
        // A private or protected resource, the session valid: not a refused credential.
        "AuthorizationError" => 403,
        "NotFoundError" => 404,
        // An anti-bot check page: a person passes it (see `with_check_url`).
        "ChallengeError" => CHECK_REQUIRED,
        // 403 is not a refused credential (private or forbidden content): see
        // docs/PLUGINS.md.
        "HttpError" if has(&["'401"]) => 401,
        "HttpError" if has(&["'403"]) => 403,
        "HttpError" if has(&["'404"]) => 404,
        "HttpError" if has(&["'429"]) => 429,
        "AbortExtraction" if has(&["redirect to login", "challenge page", "home page"]) => 401,
        "AbortExtraction" if has(&["notfound", "unable to resolve handle"]) => 404,
        _ => 500,
    }
}

/// A line gallery-dl prints when it waits for a rate limit to end (`Waiting for 0:14:59
/// (429 Too Many Requests)`, `Waiting until 12:00:00 for rate limit reset`; Bluesky
/// waits as long as the site says): the run is stopped and answers 429.
pub fn is_rate_limit_wait(line: &str) -> bool {
    let line = line.to_lowercase();
    (line.contains("waiting for") || line.contains("waiting until"))
        && (line.contains("429 too many requests") || line.contains("rate limit"))
}

// endregion: messages

/// The post processors of a run keeping its cookies: each post, file and link to read
/// instead printed as a line `redseat:<kind>\t{fields}` ([`session_message`]), private
/// fields (`_url`, `_http_headers`...) too. The marks first, the fields after, on the
/// same line.
fn session_postprocessors() -> String {
    // `prepare` is a file's event.
    let marks = [("post", "post"), ("prepare", "file"), ("child", "child")];
    let mut postprocessors: Vec<Value> = marks
        .into_iter()
        .map(|(event, mark)| {
            serde_json::json!({
                "name": "metadata", "event": event, "mode": "custom", "filename": "-",
                "content-format": format!("redseat:{mark}\t"),
            })
        })
        .collect();
    postprocessors.push(serde_json::json!({
        "name": "metadata", "event": "post,prepare,child", "mode": "jsonl",
        "filename": "-", "private": true,
    }));
    Value::Array(postprocessors).to_string()
}

/// The arguments of a run: fixed flags (no secret) on the command line; the site's
/// options, when any, in the run's config file (`config_file`). A run keeping its
/// cookies (`run_dir`: its folder, where they are exported) runs as a download.
fn arguments(
    category: &str,
    run: &GalleryDlRun,
    cache_file: &str,
    config_file: Option<&str>,
    run_dir: Option<&Path>,
) -> Vec<String> {
    // Default config files are not read; the run's own is (`--config-json`).
    let mut args: Vec<String> = vec!["--config-ignore".into(), "--no-input".into()];
    match run_dir {
        None => args.extend(
            ["-j", "-o", "output.jsonl=true", "-o", "output.private=true"].map(String::from),
        ),
        Some(dir) => {
            args.extend([
                // Nothing fetched, but the hooks run and the cookies are exported.
                "--no-download".to_string(),
                "-d".to_string(),
                dir.join("files").to_string_lossy().to_string(),
                // A copy of the cookies given, where gallery-dl writes its cookies back
                // (`cookies-update`; `--cookies-export` breaks a profile's run with
                // `init`).
                "-C".to_string(),
                dir.join(COOKIES_FILE).to_string_lossy().to_string(),
                // No path printed for each file.
                "-o".to_string(),
                "output.mode=false".to_string(),
                // The hooks from the start (a link to read instead may come first), and
                // links to read instead printed, not read: `follow_queue` reads them.
                "-o".to_string(),
                "init=true".to_string(),
                "-o".to_string(),
                "children=false".to_string(),
                // No wait before each file not fetched.
                "-o".to_string(),
                "sleep=0".to_string(),
                "-o".to_string(),
                format!("postprocessors={}", session_postprocessors()),
            ]);
        }
    }
    args.extend(
        [
            // A rate limit is answered at once (429), not waited out.
            "-o",
            "retries=0",
            "-o",
            "sleep-429=0",
            "-o",
            "extractor.twitter.ratelimit=abort",
            "-o",
            "extractor.instagram.pinned=false",
            // The covers of videos, each given as a file after its video (`is_cover`).
            "-o",
            "extractor.twitter.previews=true",
            "-o",
            "extractor.tiktok.covers=true",
            // A profile is its posts: not its picture, nor the music of photos.
            "-o",
            "extractor.tiktok.include=posts",
            "-o",
            "extractor.tiktok.audio=false",
        ]
        .map(String::from),
    );
    args.extend(["--cache-file".to_string(), cache_file.to_string()]);
    if let Some(config_file) = config_file {
        args.extend(["--config-json".to_string(), config_file.to_string()]);
    }
    if let Some((first, last)) = run.posts {
        let range = format!("{first}-{last}");
        // Its own range: with the other it lists the whole profile first.
        args.extend(match category {
            "tiktok" => [
                "-o".to_string(),
                format!("extractor.tiktok.tiktok-range={range}"),
            ],
            _ => ["--post-range".to_string(), range],
        });
    }
    args.push("--".to_string());
    args.push(run.url.clone());
    args
}

/// The run's config: the site's options under `extractor.<category>`, every value a
/// string as it is (`-o` would read `123456` or `true` as JSON).
fn config_json(category: &str, options: &[(String, String)]) -> Value {
    let site: serde_json::Map<String, Value> = options
        .iter()
        .map(|(name, value)| (name.clone(), Value::String(value.clone())))
        .collect();
    serde_json::json!({ "extractor": { category: site } })
}

/// The config file of a run, in the server's gallery-dl folder (it may hold the
/// credential): readable by the server's user only on unix, deleted when dropped.
struct RunConfig(PathBuf);

impl RunConfig {
    async fn write(
        local_dir: &Path,
        category: &str,
        options: &[(String, String)],
    ) -> GalleryDlResult<Self> {
        let path = local_file_path(
            local_dir,
            &["gallery-dl", "runs", &format!("{}.json", nanoid!())],
        )
        .await?;
        let config = Self(path);
        let content = serde_json::to_vec(&config_json(category, options))?;
        super::credentials::write_private(&config.0, &content).await?;
        Ok(config)
    }
}

impl Drop for RunConfig {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The cookies file of a run keeping its cookies, in its folder ([`RunDir`]).
const COOKIES_FILE: &str = "cookies.txt";

/// The folder of a run keeping its cookies, in the server's gallery-dl folder: the
/// cookies file of the run, a copy of the cookies given to it (its `cookies` option, a
/// file: a site session's) where gallery-dl writes its cookies back (readable by the
/// server's user only on unix). Deleted with what it holds when dropped. `given`: those
/// cookies, read before the run starts (the file may be removed while it runs, a site
/// session removed); `None` when that file can't be read (the run then has none).
struct RunDir {
    path: PathBuf,
    given: Option<String>,
}

impl RunDir {
    async fn create(local_dir: &Path, run: &GalleryDlRun) -> GalleryDlResult<Self> {
        let given = match run.options.iter().find(|(name, _)| name == "cookies") {
            Some((_, file)) => tokio::fs::read_to_string(file).await.ok(),
            None => Some(String::new()),
        };
        let path = local_file_path(local_dir, &["gallery-dl", "runs", &nanoid!()]).await?;
        tokio::fs::create_dir_all(&path).await?;
        let dir = Self { path, given };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&dir.path, std::fs::Permissions::from_mode(0o700)).await?;
        }
        let copy = dir.given.as_deref().unwrap_or_default();
        tokio::fs::write(dir.path.join(COOKIES_FILE), copy).await?;
        Ok(dir)
    }

    /// The cookies the site set during the run: those of its cookies file whose name no
    /// cookie given to it has. None when the cookies given couldn't be read.
    async fn cookies_set(&self) -> Vec<RsCookie> {
        let Some(given) = &self.given else {
            return vec![];
        };
        let written = tokio::fs::read_to_string(self.path.join(COOKIES_FILE))
            .await
            .unwrap_or_default();
        cookies_set(&written, given)
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The cookies of `written` (Netscape text) whose name no cookie of `given` has, of any
/// domain: a site may give one again on its host or its parent domain.
fn cookies_set(written: &str, given: &str) -> Vec<RsCookie> {
    let given: std::collections::HashSet<String> = (netscape_cookies(given).into_iter())
        .map(|cookie| cookie.name)
        .collect();
    netscape_cookies(written)
        .into_iter()
        .filter(|cookie| !given.contains(&cookie.name))
        .collect()
}

/// The cookies of a Netscape cookies text (`#HttpOnly_` lines too); an expiry of 0 is a
/// session cookie.
fn netscape_cookies(text: &str) -> Vec<RsCookie> {
    text.lines()
        .filter_map(|line| {
            // Leading spaces are skipped, as gallery-dl does.
            let line = line.trim_start_matches(' ');
            let (line, http_only) = match line.strip_prefix("#HttpOnly_") {
                Some(line) => (line, true),
                None if line.starts_with('#') => return None,
                None => (line, false),
            };
            let fields: Vec<&str> = line.trim_end_matches('\r').splitn(7, '\t').collect();
            let [domain, _, path, secure, expiry, name, value] = fields.as_slice() else {
                return None;
            };
            Some(RsCookie {
                domain: domain.to_string(),
                http_only,
                path: path.to_string(),
                secure: secure.eq_ignore_ascii_case("TRUE"),
                expiration: expiry.parse::<f64>().ok().filter(|expiry| *expiry > 0.0),
                name: name.to_string(),
                value: value.to_string(),
            })
        })
        .filter(|cookie| !cookie.domain.is_empty() && !cookie.name.is_empty())
        .collect()
}

/// Runs gallery-dl on the link, in the site's turn, following the links it answers
/// instead of posts.
pub async fn run(
    local_dir: &Path,
    turn: &SiteTurn,
    run: &GalleryDlRun,
) -> GalleryDlResult<GalleryDlOutput> {
    let binary = binary::ensure_ready(local_dir).await?;
    let cache_file = local_file_path(
        local_dir,
        &[
            "gallery-dl",
            "cache",
            &format!("{}.sqlite3", turn.category()),
        ],
    )
    .await?;
    let cache_file = cache_file.to_string_lossy().to_string();
    // A run keeping its cookies reads a copy of its cookies file (`RunDir`), not it.
    let options: Vec<(String, String)> = (run.options.iter())
        .filter(|(name, _)| !(run.keep_cookies && name == "cookies"))
        .cloned()
        .collect();
    let config = match options.is_empty() {
        true => None,
        false => Some(RunConfig::write(local_dir, turn.category(), &options).await?),
    };
    let config_file = config
        .as_ref()
        .map(|config| config.0.to_string_lossy().to_string());
    let _execution = binary::execution_guard().await;
    let deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
    let once = |url: String| {
        let run = GalleryDlRun { url, ..run.clone() };
        let (binary, cache_file, config_file) = (&binary, &cache_file, config_file.as_deref());
        async move {
            let result = run_once(
                local_dir,
                binary,
                turn.category(),
                &run,
                cache_file,
                config_file,
                deadline,
            )
            .await;
            with_check_url(result, &run.url)
        }
    };
    let first = once(run.url.clone()).await?;
    follow_queue(first, once).await
}

/// Follows the links a run answered instead of posts ([`MAX_QUEUED`] of them a level,
/// [`MAX_QUEUE_DEPTH`] levels), in order, until one reads posts. A refused
/// credential, an anti-bot check, a rate limit or the time limit (401, 428, 429, 504)
/// ends it at once; another
/// link's failure is kept and the next link tried. Nothing read: the last failure,
/// else the empty output.
async fn follow_queue<F, Fut>(
    mut output: GalleryDlOutput,
    mut run_link: F,
) -> GalleryDlResult<GalleryDlOutput>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = GalleryDlResult<GalleryDlOutput>>,
{
    let mut failure = None;
    for _ in 0..MAX_QUEUE_DEPTH {
        if !output.posts.is_empty() || output.queued.is_empty() {
            break;
        }
        let mut next_level = GalleryDlOutput::default();
        for url in std::mem::take(&mut output.queued)
            .into_iter()
            .take(MAX_QUEUED)
        {
            match run_link(url).await {
                Ok(next) if !next.posts.is_empty() => return Ok(next),
                Ok(next) => {
                    next_level.listed += next.listed;
                    next_level.queued.extend(next.queued);
                }
                Err(error) if ends_reads(error.code) => return Err(error),
                Err(error) => failure = Some(error),
            }
        }
        output = next_level;
    }
    match failure {
        Some(error) if output.posts.is_empty() => Err(error),
        _ => Ok(output),
    }
}

/// The next line of a pipe, invalid UTF-8 replaced (a line never stops the reading).
/// `None` at the end of the pipe. Cancel safe: a line partly read stays in `buffer`
/// for the next call.
async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
) -> std::io::Result<Option<String>> {
    let read = reader.read_until(b'\n', buffer).await?;
    if read == 0 && buffer.is_empty() {
        return Ok(None);
    }
    let line = String::from_utf8_lossy(buffer)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    buffer.clear();
    Ok(Some(line))
}

/// One gallery-dl process, stopped (its whole tree) at `deadline`.
async fn run_once(
    local_dir: &Path,
    binary: &Path,
    category: &str,
    run: &GalleryDlRun,
    cache_file: &str,
    config_file: Option<&str>,
    deadline: tokio::time::Instant,
) -> GalleryDlResult<GalleryDlOutput> {
    let run_dir = match run.keep_cookies {
        true => Some(RunDir::create(local_dir, run).await?),
        false => None,
    };
    let mut command = Command::new(binary);
    command
        .args(arguments(
            category,
            run,
            cache_file,
            config_file,
            run_dir.as_ref().map(|dir| dir.path.as_path()),
        ))
        // gallery-dl's output in UTF-8 whatever the system's code page.
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if run_dir.is_some() {
        // Its post processors don't flush their lines: unbuffered, a run stopped keeps
        // the posts printed.
        command.env("PYTHONUNBUFFERED", "1");
    }
    // Declared after the child: dropped first, the tree is killed before the child.
    let (mut child, mut tree) = ProcessTree::spawn(&mut command)?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(GalleryDlError::internal(
            "gallery-dl's output is not readable",
        ));
    };
    let (mut stdout, mut stderr) = (BufReader::new(stdout), BufReader::new(stderr));
    let (mut stdout_line, mut stderr_line) = (vec![], vec![]);
    let mut reader = MessageReader::new(category);
    let mut stderr_tail: VecDeque<String> = VecDeque::new();
    let (mut stdout_done, mut stderr_done) = (false, false);
    let mut failure = None;
    // A download's failure, which it only logs (a run keeping its cookies).
    let mut logged_failure = None;
    let timeout = || {
        GalleryDlError::new(
            504,
            format!(
                "timeout: gallery-dl ran more than {} s",
                RUN_TIMEOUT.as_secs()
            ),
        )
    };
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);
    // Both pipes are read to their end (a full pipe would block gallery-dl).
    while !(stdout_done && stderr_done) {
        tokio::select! {
            line = read_line(&mut stdout, &mut stdout_line), if !stdout_done => match line {
                Ok(Some(line)) => reader.push_line(&line),
                _ => stdout_done = true,
            },
            line = read_line(&mut stderr, &mut stderr_line), if !stderr_done => match line {
                Ok(Some(line)) => {
                    if is_rate_limit_wait(&line) {
                        failure = Some(GalleryDlError::new(429, format!("rate limited: {line}")));
                        break;
                    }
                    if run_dir.is_some()
                        && let Some(error) = error_line(&line)
                    {
                        logged_failure = Some(error);
                    }
                    stderr_tail.push_back(line);
                    if stderr_tail.len() > 5 {
                        stderr_tail.pop_front();
                    }
                }
                _ => stderr_done = true,
            },
            _ = &mut sleep => {
                failure = Some(timeout());
                break;
            }
        }
    }
    let status = match failure {
        Some(_) => None,
        None => tokio::time::timeout_at(deadline, child.wait()).await.ok(),
    };
    let status = match status {
        Some(Ok(status)) => {
            tree.finished();
            status
        }
        Some(Err(error)) => return Err(error.into()),
        None => {
            failure.get_or_insert_with(timeout);
            tree.kill();
            let _ = child.kill().await;
            return reader.finish(failure);
        }
    };
    if !status.success() {
        let stderr = Vec::from(stderr_tail).join("\n");
        failure = Some(match (status.code(), logged_failure) {
            (Some(UNSUPPORTED_URL_EXIT), _) => {
                GalleryDlError::new(404, format!("gallery-dl doesn't read this link: {stderr}"))
            }
            (_, Some(error)) => error,
            (code, None) => {
                GalleryDlError::internal(format!("gallery-dl exited with {code:?}: {stderr}"))
            }
        });
    }
    let mut output = reader.finish(failure)?;
    if let Some(dir) = &run_dir {
        output.cookies = dir.cookies_set().await;
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_challenge_page_is_a_check_at_the_link_that_met_it() {
        assert_eq!(
            error_code("ChallengeError", "anti-bot challenge"),
            CHECK_REQUIRED
        );
        assert!(ends_reads(CHECK_REQUIRED));
        let url = "https://a.example/user/1";
        let error = with_check_url(
            Err(GalleryDlError::new(CHECK_REQUIRED, "ChallengeError: page")),
            url,
        )
        .unwrap_err();
        assert_eq!(error, GalleryDlError::new(CHECK_REQUIRED, url));
        // Posts read before the check: the list is cut there, at the link.
        let output = GalleryDlOutput {
            stopped: Some(GalleryDlError::new(CHECK_REQUIRED, "ChallengeError: page")),
            ..Default::default()
        };
        let output = with_check_url(Ok(output), url).unwrap();
        assert_eq!(output.stopped.unwrap().message, url);
        // Another failure keeps its message.
        let other = with_check_url(Err(GalleryDlError::new(404, "nothing")), url).unwrap_err();
        assert_eq!(other.message, "nothing");
    }

    /// A trimmed Bluesky answer: a post with two files, then an empty post.
    const BLUESKY: &str = r#"[2,{"category":"bluesky","subcategory":"media","author":{"handle":"bsky.app","displayName":"Bluesky"},"post_id":"3n4pwhcnzok2b","count":2,"date":"2026-12-15 17:01:04","text":"Post editing is here in beta!\n\nTry it out."}]
[3,"https://bsky.network/xrpc/com.atproto.sync.getBlob?cid=a",{"category":"bluesky","post_id":"3n4pwhcnzok2b","num":1,"count":2,"filename":"bafkreia","extension":"jpg","width":1080,"height":1620,"description":"An edit button","date":"2026-12-15 17:01:04","_http_headers":null}]
[3,"ytdl:https://bsky.network/video/b.m3u8",{"category":"bluesky","post_id":"3n4pwhcnzok2b","num":2,"count":2,"filename":"bafkreib","extension":"mp4","_http_headers":{"Referer":"https://bsky.app/"}}]
[2,{"category":"bluesky","author":{"handle":"bsky.app"},"post_id":"3n4empty","count":0}]
"#;

    fn read(lines: &str) -> MessageReader {
        let mut reader = MessageReader::new("bluesky");
        for line in lines.lines() {
            reader.push_line(line);
        }
        reader
    }

    #[test]
    fn a_cover_given_as_a_file_goes_with_its_video() {
        let output = read(
            r#"[2,{"category":"twitter","tweet_id":1,"count":5}]
[3,"https://video.example/a.mp4?tag=14",{"type":"video","filename":"a","extension":"mp4"}]
[3,"https://img.example/a?format=jpg",{"type":"preview","filename":"a","extension":"jpg"}]
[3,"https://img.example/b?format=jpg",{"type":"photo","filename":"b","extension":"jpg"}]
[3,"https://video.example/c.mp4",{"type":"animated_gif","filename":"c","extension":"mp4"}]
[3,"https://img.example/c?format=jpg",{"type":"preview","filename":"c","extension":"jpg"}]
[2,{"category":"tiktok","id":2}]
[3,"https://img.example/d.jpg",{"type":"cover","filename":"d","extension":"jpg"}]
[2,{"category":"tiktok","id":"3"}]
[3,"https://video.example/e/?a=1",{"type":"video","id":"3","filename":"","extension":"mp4"}]
[3,"https://img.example/e.jpg",{"type":"cover","id":"3","filename":"e","extension":"jpg"}]
[2,{"category":"filehost","id":"4"}]
[3,"https://cdn.example/f.mp4",{"filename":"f","extension":"mp4","thumbnail":"https://img.example/f.png"}]
[3,"https://cdn.example/g.mp4",{"filename":"g","extension":"mp4","thumbnail":"/f.png"}]
"#,
        )
        .finish(None)
        .unwrap();
        let files: Vec<_> = (output.posts[0].files.iter())
            .map(|file| (file.filename().unwrap(), file.cover_url()))
            .collect();
        assert_eq!(
            files,
            vec![
                ("a.mp4".into(), Some("https://img.example/a?format=jpg")),
                ("b.jpg".into(), None),
                ("c.mp4".into(), Some("https://img.example/c?format=jpg")),
            ]
        );
        // Without its video, the cover is all there is.
        assert_eq!(output.posts[1].files.len(), 1);
        // A video without a name takes the post's id.
        let files = &output.posts[2].files;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename().as_deref(), Some("3.mp4"));
        assert_eq!(files[0].cover_url(), Some("https://img.example/e.jpg"));
        // A file host's thumbnail, when it is a link.
        let files = &output.posts[3].files;
        assert_eq!(files[0].cover_url(), Some("https://img.example/f.png"));
        assert_eq!(files[1].cover_url(), None);
    }

    #[test]
    fn reads_posts_and_their_files() {
        let output = read(BLUESKY).finish(None).unwrap();
        assert_eq!(output.listed, 2);
        assert_eq!(output.posts.len(), 1);
        let post = &output.posts[0];
        assert_eq!(
            post.key().as_deref(),
            Some("https://bsky.app/profile/bsky.app/post/3n4pwhcnzok2b")
        );
        assert_eq!(
            post.text(),
            Some("Post editing is here in beta!\n\nTry it out.")
        );
        assert_eq!(post.created(), Some(1_797_354_064_000));
        assert_eq!(post.files.len(), 2);
        let first = &post.files[0];
        assert_eq!(first.filename().as_deref(), Some("bafkreia.jpg"));
        assert!(first.headers().is_empty());
        assert_eq!(first.description(), Some("An edit button"));
        let second = &post.files[1];
        assert_eq!(second.ytdl_url(), Some("https://bsky.network/video/b.m3u8"));
        assert_eq!(
            second.headers(),
            [("Referer".to_string(), "https://bsky.app/".to_string())]
        );
        assert_eq!(second.manifest(), None);
    }

    /// Videos with a streaming manifest: its data (an MPD naming the CDN's files) with a
    /// fallback file, as Instagram gives; its link only, with cookies as pairs.
    const MANIFESTS: &str = r#"[2,{"category":"instagram","post_id":"1","count":2}]
[3,"ytdl:https://www.site.example/p/abc/1.mp4",{"filename":"1","extension":"mp4","_ytdl_manifest":"dash","_ytdl_manifest_data":"<MPD><Period><AdaptationSet><Representation id=\"v\"><BaseURL>https://cdn.site.example/v.mp4</BaseURL></Representation></AdaptationSet></Period></MPD>","_fallback":["https://cdn.site.example/720.mp4"],"_http_headers":{"User-Agent":"Mozilla/5.0"}}]
[3,"ytdl:https://cdn.site.example/v/master.m3u8",{"filename":"2","extension":"mp4","_ytdl_manifest":"hls","_ytdl_manifest_headers":{"Referer":"https://site.example/"},"_ytdl_manifest_cookies":[["Key-Pair-Id","k"],["Signature","s"]]}]
"#;

    #[test]
    fn reads_the_streaming_manifest_of_a_video() {
        let output = read(MANIFESTS).finish(None).unwrap();
        let files = &output.posts[0].files;
        assert_eq!(
            files[0].manifest(),
            Some(RsRequestManifest {
                kind: RsManifestKind::Dash,
                data: Some("<MPD><Period><AdaptationSet><Representation id=\"v\"><BaseURL>https://cdn.site.example/v.mp4</BaseURL></Representation></AdaptationSet></Period></MPD>".into()),
                fallback: Some("https://cdn.site.example/720.mp4".into()),
            })
        );
        assert!(files[0].manifest_headers().is_empty());
        assert_eq!(
            files[1].manifest(),
            Some(RsRequestManifest {
                kind: RsManifestKind::Hls,
                data: None,
                fallback: None,
            })
        );
        assert_eq!(
            files[1].manifest_headers(),
            [("Referer".to_string(), "https://site.example/".to_string())]
        );
        assert_eq!(
            files[1].manifest_cookies(),
            [
                ("Key-Pair-Id".to_string(), "k".to_string()),
                ("Signature".to_string(), "s".to_string())
            ]
        );

        // Only a link left to yt-dlp, of a kind yt-dlp's manifests have.
        let plain = GalleryDlFile {
            url: "https://cdn.site.example/v.mp4".into(),
            fields: serde_json::json!({"_ytdl_manifest": "dash"}),
        };
        assert_eq!(plain.manifest(), None);
        let other = GalleryDlFile {
            url: "ytdl:https://cdn.site.example/v.ism".into(),
            fields: serde_json::json!({"_ytdl_manifest": "ism"}),
        };
        assert_eq!(other.manifest(), None);
    }

    #[test]
    fn a_failure_is_the_answer_of_a_run_that_read_nothing() {
        let error = read(
            r#"[-1,{"error":"AbortExtraction","message":"API request failed ('InvalidRequest: Unable to resolve handle')"}]"#,
        )
        .finish(None)
        .unwrap_err();
        assert_eq!(error.code, 404);
        assert!(error.message.starts_with("AbortExtraction: "));

        // Posts read before a failure are kept.
        let mut reader = read(BLUESKY);
        reader.push_line(
            r#"[-1,{"error":"HttpError","message":"'429 Too Many Requests' for 'https://x'"}]"#,
        );
        let output = reader.finish(None).unwrap();
        assert_eq!(output.posts.len(), 1);
        assert_eq!(output.stopped.unwrap().code, 429);
        let broken = Some(GalleryDlError::new(500, "broken"));
        assert!(read(BLUESKY).finish(broken).unwrap().stopped.is_none());

        // A stopped run (rate limit, timeout) that read nothing.
        let error = read("")
            .finish(Some(GalleryDlError::new(429, "rate limited")))
            .unwrap_err();
        assert_eq!(error.code, 429);
        // Nothing and no failure: nothing found.
        assert!(read("").finish(None).unwrap().posts.is_empty());
    }

    /// A run keeping its cookies, as its post processors print it: a post, its file, a
    /// file's path gallery-dl prints anyway, a link to read instead.
    const SESSION: &str = "redseat:post\t{\"category\": \"filehost\", \"id\": \"abc\", \"name\": \"clip.mp4\"}
redseat:file\t{\"category\": \"filehost\", \"id\": \"abc\", \"filename\": \"clip\", \"extension\": \"mp4\", \"_url\": \"https://store1.files.example/download/abc/clip.mp4\", \"_http_headers\": null}
C:\\runs\\files\\filehost\\clip.mp4
redseat:child\t{\"category\": \"filehost\", \"subcategory\": \"user\", \"_url\": \"https://files.example/u/someone/media\"}
redseat:file\t{\"filename\": \"no-link\"}
redseat:other\t{\"_url\": \"https://files.example/x\"}
";

    #[test]
    fn reads_the_lines_of_a_run_keeping_its_cookies() {
        let output = read(SESSION).finish(None).unwrap();
        assert_eq!(output.listed, 1);
        let files = &output.posts[0].files;
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].url,
            "https://store1.files.example/download/abc/clip.mp4"
        );
        assert_eq!(files[0].filename().as_deref(), Some("clip.mp4"));
        assert_eq!(output.queued, ["https://files.example/u/someone/media"]);
    }

    #[test]
    fn a_logged_error_is_read_as_a_failure() {
        let error =
            error_line("[filehost][error] NotFoundError: Requested content could not be found")
                .unwrap();
        assert_eq!(error.code, 404);
        assert_eq!(
            error.message,
            "NotFoundError: Requested content could not be found"
        );
        // An AbortExtraction logs its message only.
        let error = error_line("[site][error] Redirect to login page").unwrap();
        assert_eq!(error.code, 401);
        assert_eq!(error.message, "AbortExtraction: Redirect to login page");
        let error =
            error_line("[site][error] Unable to download data:  ConnectionError: refused").unwrap();
        assert_eq!(error.code, 500);
        // A message of an AbortExtraction that looks like a class is still its message.
        let error = error_line("[site][error] NotFound: Profile").unwrap();
        assert_eq!(error.code, 404);
        assert_eq!(error.message, "AbortExtraction: NotFound: Profile");
        // Not the site's failure: its cookies file, a post processor, a downloader.
        assert!(
            error_line("[site][error] cookies: Failed to write to 'x' (OSError: no)").is_none()
        );
        assert!(error_line("[postprocessor.metadata][error] broken").is_none());
        assert!(error_line("[downloader.http][error] broken").is_none());
        // gallery-dl's own lines and other levels are not the site's failure.
        assert!(error_line("[gallery-dl][error] Unsupported URL 'https://a.example'").is_none());
        assert!(error_line("[site][info] Requesting guest token").is_none());
        assert!(error_line("[site][warning] API responded with 429").is_none());
    }

    #[test]
    fn keeps_only_the_cookies_the_site_set() {
        let given = "# Netscape HTTP Cookie File
.site.example\tTRUE\t/\tTRUE\t2145916800\tsession\tmine
";
        let exported = "# Netscape HTTP Cookie File

site.example\tFALSE\t/\tTRUE\t2145916800\tSESSION\tother-name
.SITE.example\tTRUE\t/\tTRUE\t2145916800\tsession\trefreshed
www.site.example\tFALSE\t/\tTRUE\t2145916800\tsession\ton-its-host
  .site.example\tTRUE\t/\tTRUE\t2145916800\tsession\tindented
.files.example\tTRUE\t/\tFALSE\t0\taccountToken\ttoken
#HttpOnly_.site.example\tTRUE\t/\tTRUE\t2145916800\tchain\tvalue\twith tab
broken line
";
        let cookies = cookies_set(exported, given);
        let names: Vec<_> = cookies.iter().map(|c| c.name.as_str()).collect();
        // The given cookie, refreshed, given again on a host, is still the given one.
        assert_eq!(names, ["SESSION", "accountToken", "chain"]);
        assert_eq!(cookies[1].domain, ".files.example");
        assert_eq!(cookies[1].expiration, None);
        assert!(!cookies[1].secure);
        assert!(cookies[2].http_only);
        assert_eq!(cookies[2].value, "value\twith tab");
        assert_eq!(cookies[2].expiration, Some(2145916800.0));
        assert!(cookies_set("", given).is_empty());
    }

    #[tokio::test]
    async fn no_cookie_is_kept_when_those_given_could_not_be_read() {
        let local = tempfile::tempdir().unwrap();
        let path = local.path().join("unread");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join(COOKIES_FILE),
            ".site.example\tTRUE\t/\tTRUE\t0\tsession\tmine\n",
        )
        .unwrap();
        let unread = RunDir {
            path: path.clone(),
            given: None,
        };
        assert!(unread.cookies_set().await.is_empty());
        drop(unread);
        assert!(!path.exists());

        // A cookies file that is gone before the run: unread too.
        let run = GalleryDlRun {
            options: vec![(
                "cookies".into(),
                path.join("gone.txt").to_string_lossy().into(),
            )],
            ..Default::default()
        };
        let dir = RunDir::create(local.path(), &run).await.unwrap();
        assert_eq!(dir.given, None);
        // The run has none then.
        assert_eq!(
            std::fs::read_to_string(dir.path.join(COOKIES_FILE)).unwrap(),
            ""
        );

        // Its copy of the cookies given, where gallery-dl writes them back.
        let given = local.path().join("given.txt");
        let text = ".site.example\tTRUE\t/\tTRUE\t0\tsession\tmine\n";
        std::fs::write(&given, text).unwrap();
        let run = GalleryDlRun {
            options: vec![("cookies".into(), given.to_string_lossy().into())],
            ..Default::default()
        };
        let dir = RunDir::create(local.path(), &run).await.unwrap();
        std::fs::remove_file(&given).unwrap();
        let copy = dir.path.join(COOKIES_FILE);
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), text);
        std::fs::write(
            &copy,
            format!("{text}.files.example\tTRUE\t/\tFALSE\t0\ttoken\tt\n"),
        )
        .unwrap();
        let names: Vec<_> = (dir.cookies_set().await.into_iter())
            .map(|cookie| cookie.name)
            .collect();
        assert_eq!(names, ["token"]);
    }

    #[test]
    fn a_run_keeping_its_cookies_runs_as_a_download() {
        let run = GalleryDlRun {
            url: "https://files.example/d/abc".into(),
            keep_cookies: true,
            ..Default::default()
        };
        let dir = Path::new("runs").join("one");
        let args = arguments("filehost", &run, "cache.sqlite3", None, Some(&dir));
        let joined = args.join(" ");
        assert!(!args.contains(&"-j".to_string()));
        assert!(joined.contains("--no-download"));
        assert!(joined.contains("children=false"));
        assert!(joined.contains("init=true"));
        assert!(joined.contains("output.mode=false"));
        assert!(!joined.contains("--cookies-export"));
        let export = args.iter().position(|arg| arg == "-C").unwrap();
        assert_eq!(args[export + 1], dir.join(COOKIES_FILE).to_string_lossy());
        let postprocessors = (args.iter())
            .find_map(|arg| arg.strip_prefix("postprocessors="))
            .unwrap();
        let postprocessors: Value = serde_json::from_str(postprocessors).unwrap();
        let formats: Vec<_> = (postprocessors.as_array().unwrap().iter())
            .filter_map(|pp| pp["content-format"].as_str())
            .collect();
        assert_eq!(
            formats,
            ["redseat:post\t", "redseat:file\t", "redseat:child\t"]
        );
        assert_eq!(args.last().unwrap(), "https://files.example/d/abc");
        // Otherwise, gallery-dl's messages.
        let args = arguments("filehost", &run, "cache.sqlite3", None, None);
        assert!(args.contains(&"-j".to_string()));
        assert!(!args.join(" ").contains("--no-download"));
    }

    #[test]
    fn reads_a_date_with_or_without_a_fraction() {
        let date = date_millis("2026-12-15 17:01:04").unwrap();
        assert_eq!(date_millis("2026-12-15 17:01:04.250000"), Some(date + 250));
        assert_eq!(date_millis("yesterday"), None);
    }

    #[test]
    fn keeps_the_links_to_read_instead() {
        let output = read(
            r#"[6,"https://bsky.app/profile/bsky.app/media",{"category":"bluesky","subcategory":"user"}]"#,
        )
        .finish(None)
        .unwrap();
        assert!(output.posts.is_empty());
        assert_eq!(output.queued, ["https://bsky.app/profile/bsky.app/media"]);
    }

    #[test]
    fn post_keys() {
        let post = |category: &str, fields: Value| GalleryDlPost {
            category: category.into(),
            fields,
            files: vec![],
        };
        assert_eq!(
            post(
                "instagram",
                serde_json::json!({"post_url": "https://www.instagram.com/p/ABC/", "post_id": "1"})
            )
            .key()
            .as_deref(),
            Some("https://www.instagram.com/p/ABC/")
        );
        assert_eq!(
            post(
                "twitter",
                serde_json::json!({"tweet_id": 123, "author": {"name": "someone"}})
            )
            .key()
            .as_deref(),
            Some("https://x.com/someone/status/123")
        );
        assert_eq!(
            post(
                "reddit",
                serde_json::json!({"id": "abc", "url": "not a link"})
            )
            .key()
            .as_deref(),
            Some("reddit:abc")
        );
        assert_eq!(post("reddit", serde_json::json!({})).key(), None);
    }

    #[test]
    fn maps_failures_to_codes() {
        let cases = [
            ("AuthenticationError", "Invalid username or password", 401),
            ("AuthorizationError", "Insufficient privileges", 403),
            ("AuthRequired", "cookies needed", 401),
            ("AbortExtraction", "Redirect to login page", 401),
            ("AbortExtraction", "HTTP redirect to challenge page", 401),
            ("AbortExtraction", "Redirect to home page", 401),
            ("HttpError", "'401 Unauthorized' for 'https://x'", 401),
            ("HttpError", "'403 Forbidden' for 'https://x'", 403),
            ("NotFoundError", "Requested user could not be found", 404),
            ("HttpError", "'404 Not Found' for 'https://x'", 404),
            (
                "AbortExtraction",
                "API request failed ('NotFound: Profile')",
                404,
            ),
            ("AbortExtraction", "Unable to resolve handle", 404),
            ("HttpError", "'429 Too Many Requests' for 'https://x'", 429),
            ("AbortExtraction", "Rate limit exceeded", 429),
            ("ChallengeError", "anti-bot challenge", 428),
            ("HttpError", "'500 Internal Server Error'", 500),
            ("KeyError", "'data'", 500),
        ];
        for (class, message, code) in cases {
            assert_eq!(error_code(class, message), code, "{class}: {message}");
        }
        assert!(is_rate_limit_wait(
            "[bluesky][info] Waiting for 0:14:59 (429 Too Many Requests)"
        ));
        assert!(is_rate_limit_wait(
            "[twitter][info] Waiting until 12:00:00 for rate limit reset."
        ));
        assert!(!is_rate_limit_wait(
            "[twitter][info] Waiting for 6.2 seconds"
        ));
        assert!(is_rate_limit_wait(
            "[twitter][info] Waiting for 12 minutes (rate limit)"
        ));
    }

    #[test]
    fn arguments_put_the_config_and_the_range_before_the_link() {
        let run = GalleryDlRun {
            url: "https://bsky.app/profile/bsky.app".into(),
            options: vec![("password".into(), "secret".into())],
            posts: Some((13, 24)),
            keep_cookies: false,
        };
        let args = arguments("bluesky", &run, "cache.sqlite3", Some("run.json"), None);
        let joined = args.join(" ");
        assert!(joined.contains("--post-range 13-24"));
        assert!(joined.contains("--config-json run.json"));
        assert!(joined.contains("--cache-file cache.sqlite3"));
        // Options (secrets) never on the command line.
        assert!(!joined.contains("secret"));
        assert_eq!(args.last().unwrap(), "https://bsky.app/profile/bsky.app");

        let joined = arguments("tiktok", &run, "cache.sqlite3", None, None).join(" ");
        assert!(joined.contains("-o extractor.tiktok.tiktok-range=13-24"));
        assert!(!joined.contains("--post-range"));
    }

    #[test]
    fn a_tiktok_post_has_its_link_and_text() {
        let post = GalleryDlPost {
            category: "tiktok".into(),
            fields: serde_json::json!({
                "id": "123", "author": {"uniqueId": "some.one"}, "desc": "Some text"
            }),
            files: vec![],
        };
        let link = "https://www.tiktok.com/@some.one/video/123";
        assert_eq!(post.key().as_deref(), Some(link));
        assert_eq!(post.text(), Some("Some text"));
    }

    #[test]
    fn the_config_keeps_option_values_as_strings_under_the_site() {
        let config = config_json(
            "mastodon.social",
            &[
                ("password".into(), "123456".into()),
                ("username".into(), "true".into()),
                ("api-key".into(), "null".into()),
            ],
        );
        assert_eq!(
            config,
            serde_json::json!({"extractor": {"mastodon.social": {
                "password": "123456", "username": "true", "api-key": "null"
            }}})
        );
    }

    #[tokio::test]
    async fn lines_are_read_past_invalid_utf8() {
        let mut pipe: &[u8] = b"[2,{\"a\":\"\xff\"}]\r\nsecond\nlast";
        let mut buffer = vec![];
        let mut lines = vec![];
        while let Some(line) = read_line(&mut pipe, &mut buffer).await.unwrap() {
            lines.push(line);
        }
        assert_eq!(lines, ["[2,{\"a\":\"\u{fffd}\"}]", "second", "last"]);
    }

    fn queued(urls: &[&str]) -> GalleryDlOutput {
        GalleryDlOutput {
            queued: urls.iter().map(|url| url.to_string()).collect(),
            ..Default::default()
        }
    }

    fn with_post() -> GalleryDlOutput {
        GalleryDlOutput {
            posts: vec![GalleryDlPost {
                files: vec![GalleryDlFile::default()],
                ..Default::default()
            }],
            listed: 1,
            ..Default::default()
        }
    }

    /// Follows the queue with answers by link, giving the links run.
    async fn follow(
        first: GalleryDlOutput,
        answers: &[(&str, GalleryDlResult<GalleryDlOutput>)],
    ) -> (GalleryDlResult<GalleryDlOutput>, Vec<String>) {
        let answers: HashMap<String, GalleryDlResult<GalleryDlOutput>> = answers
            .iter()
            .map(|(url, answer)| (url.to_string(), answer.clone()))
            .collect();
        let run = std::sync::Mutex::new(vec![]);
        let result = follow_queue(first, |url: String| {
            run.lock().unwrap().push(url.clone());
            let answer = answers
                .get(&url)
                .cloned()
                .unwrap_or_else(|| Ok(queued(&[])));
            async move { answer }
        })
        .await;
        (result, run.into_inner().unwrap())
    }

    #[tokio::test]
    async fn a_failed_queued_link_lets_the_next_one_run() {
        let (result, run) = follow(
            queued(&["a", "b"]),
            &[
                ("a", Err(GalleryDlError::new(404, "gone"))),
                ("b", Ok(with_post())),
            ],
        )
        .await;
        assert_eq!(result.unwrap().posts.len(), 1);
        assert_eq!(run, ["a", "b"]);

        // Nothing read: the failure.
        let (result, _) = follow(
            queued(&["a"]),
            &[("a", Err(GalleryDlError::new(500, "broken")))],
        )
        .await;
        assert_eq!(result.unwrap_err().code, 500);
    }

    #[tokio::test]
    async fn a_refusal_or_a_rate_limit_ends_the_queue() {
        for code in [401, 428, 429, 504] {
            let (result, run) = follow(
                queued(&["a", "b"]),
                &[
                    ("a", Err(GalleryDlError::new(code, "stop"))),
                    ("b", Ok(with_post())),
                ],
            )
            .await;
            assert_eq!(result.unwrap_err().code, code);
            assert_eq!(run, ["a"]);
        }
    }

    #[tokio::test]
    async fn the_links_of_every_sibling_are_followed() {
        let (result, run) = follow(
            queued(&["a", "b"]),
            &[
                ("a", Ok(queued(&["a1"]))),
                ("b", Ok(queued(&["b1"]))),
                ("b1", Ok(with_post())),
            ],
        )
        .await;
        assert_eq!(result.unwrap().posts.len(), 1);
        assert_eq!(run, ["a", "b", "a1", "b1"]);
    }
}
