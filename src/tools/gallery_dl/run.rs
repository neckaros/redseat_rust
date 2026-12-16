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
//! One run at a time per site: a run needs the site's [`SiteTurn`], which also guards
//! the site's cookies file. A run lasts at most [`RUN_TIMEOUT`].

use std::{
    collections::{HashMap, VecDeque},
    process::Stdio,
    sync::{Arc, LazyLock},
    time::Duration,
};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::{Mutex as AsyncMutex, OwnedMutexGuard},
};

use super::{GalleryDlError, GalleryDlResult, binary};
use crate::server::get_server_file_path_array;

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
    /// `-o key=value` options (the site's credential), keys under `extractor.<category>`.
    pub options: Vec<(String, String)>,
    /// Only these posts, counted from 1 (`--post-range`).
    pub posts: Option<(usize, usize)>,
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
    /// Twitter), else `{category}:{id}`.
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
            _ => {}
        }
        self.id().map(|id| format!("{}:{}", self.category, id))
    }

    fn id(&self) -> Option<String> {
        id_field(&self.fields, "post_id").or_else(|| id_field(&self.fields, "id"))
    }

    /// The post's text: its first field among `content`, `text`, `description`,
    /// `caption`.
    pub fn text(&self) -> Option<&str> {
        ["content", "text", "description", "caption"]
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
    /// `{filename}.{extension}`.
    pub fn filename(&self) -> Option<String> {
        let name = str_field(&self.fields, "filename")?;
        Some(match str_field(&self.fields, "extension") {
            Some(extension) if !extension.is_empty() => format!("{name}.{extension}"),
            _ => name.to_string(),
        })
    }

    /// The headers its download needs (`_http_headers`).
    pub fn headers(&self) -> Vec<(String, String)> {
        self.fields
            .get("_http_headers")
            .and_then(Value::as_object)
            .map(|headers| {
                headers
                    .iter()
                    .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A video gallery-dl leaves to yt-dlp (`ytdl:<link>`): that link.
    pub fn ytdl_url(&self) -> Option<&str> {
        self.url.strip_prefix("ytdl:")
    }

    pub fn created(&self) -> Option<i64> {
        date_millis(str_field(&self.fields, "date")?)
    }

    pub fn description(&self) -> Option<&str> {
        str_field(&self.fields, "description").filter(|text| !text.trim().is_empty())
    }
}

fn str_field<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field)?.as_str()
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
    chrono::NaiveDateTime::parse_from_str(date, "%Y-%m-%d %H:%M:%S")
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

    pub fn push_line(&mut self, line: &str) {
        let Ok(Value::Array(message)) = serde_json::from_str::<Value>(line.trim()) else {
            return;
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
                post.files.push(GalleryDlFile {
                    url: url.to_string(),
                    fields: message.get(2).cloned().unwrap_or_default(),
                });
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
    /// the list), else its failure.
    pub fn finish(mut self, failure: Option<GalleryDlError>) -> GalleryDlResult<GalleryDlOutput> {
        self.output.posts.retain(|post| !post.files.is_empty());
        if !self.output.posts.is_empty() {
            return Ok(self.output);
        }
        match failure.or(self.error) {
            Some(error) => Err(error),
            None => Ok(self.output),
        }
    }
}

/// The code a plugin answers for a gallery-dl failure (its class and message).
pub fn error_code(class: &str, message: &str) -> i32 {
    let message = message.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| message.contains(word));
    if has(&["rate limit exceeded"]) {
        return 429;
    }
    match class {
        "AuthenticationError" | "AuthorizationError" | "AuthRequired" => 401,
        "NotFoundError" => 404,
        "ChallengeError" => 403,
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

/// A line gallery-dl prints when it waits for a rate limit to end (Bluesky waits as
/// long as the site says): the run is stopped and answers 429.
pub fn is_rate_limit_wait(line: &str) -> bool {
    let line = line.to_lowercase();
    line.contains("waiting for")
        && (line.contains("429 too many requests") || line.contains("rate limit"))
}

// endregion: messages

/// The arguments of a run, `-o` values given as they are (gallery-dl reads them as
/// JSON when they parse, else as a string).
fn arguments(run: &GalleryDlRun, cache_file: &str) -> Vec<String> {
    let mut args: Vec<String> = [
        "--config-ignore",
        "--no-input",
        "-j",
        "-o",
        "output.jsonl=true",
        "-o",
        "output.private=true",
        // A rate limit is answered at once (429), not waited out.
        "-o",
        "retries=0",
        "-o",
        "sleep-429=0",
        "-o",
        "extractor.twitter.ratelimit=abort",
        "-o",
        "extractor.instagram.pinned=false",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    args.extend(["--cache-file".to_string(), cache_file.to_string()]);
    if let Some((first, last)) = run.posts {
        args.extend(["--post-range".to_string(), format!("{first}-{last}")]);
    }
    for (key, value) in &run.options {
        args.extend(["-o".to_string(), format!("{key}={value}")]);
    }
    args.push("--".to_string());
    args.push(run.url.clone());
    args
}

/// Runs gallery-dl on the link, in the site's turn, following the links it answers
/// instead of posts.
pub async fn run(turn: &SiteTurn, run: &GalleryDlRun) -> GalleryDlResult<GalleryDlOutput> {
    let binary = binary::ensure_ready().await?;
    let cache_file = get_server_file_path_array(vec![
        "gallery-dl",
        "cache",
        &format!("{}.sqlite3", turn.category()),
    ])
    .await?;
    let cache_file = cache_file.to_string_lossy().to_string();
    let _execution = binary::execution_guard().await;
    let deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
    let mut output = run_once(&binary, turn.category(), run, &cache_file, deadline).await?;
    for _ in 0..MAX_QUEUE_DEPTH {
        if !output.posts.is_empty() || output.queued.is_empty() {
            break;
        }
        let queued = std::mem::take(&mut output.queued);
        for url in queued.into_iter().take(MAX_QUEUED) {
            let next = GalleryDlRun { url, ..run.clone() };
            output = run_once(&binary, turn.category(), &next, &cache_file, deadline).await?;
            if !output.posts.is_empty() {
                break;
            }
        }
    }
    Ok(output)
}

/// One gallery-dl process, stopped at `deadline`.
async fn run_once(
    binary: &std::path::Path,
    category: &str,
    run: &GalleryDlRun,
    cache_file: &str,
    deadline: tokio::time::Instant,
) -> GalleryDlResult<GalleryDlOutput> {
    let mut child = Command::new(binary)
        .args(arguments(run, cache_file))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(GalleryDlError::internal(
            "gallery-dl's output is not readable",
        ));
    };
    let mut stdout = BufReader::new(stdout).lines();
    let mut stderr = BufReader::new(stderr).lines();
    let mut reader = MessageReader::new(category);
    let mut stderr_tail: VecDeque<String> = VecDeque::new();
    let (mut stdout_done, mut stderr_done) = (false, false);
    let mut failure = None;
    let deadline = tokio::time::sleep_until(deadline);
    tokio::pin!(deadline);
    while !(stdout_done && stderr_done) {
        tokio::select! {
            line = stdout.next_line(), if !stdout_done => match line {
                Ok(Some(line)) => reader.push_line(&line),
                _ => stdout_done = true,
            },
            line = stderr.next_line(), if !stderr_done => match line {
                Ok(Some(line)) => {
                    if is_rate_limit_wait(&line) {
                        failure = Some(GalleryDlError::new(429, format!("rate limited: {line}")));
                        break;
                    }
                    stderr_tail.push_back(line);
                    if stderr_tail.len() > 5 {
                        stderr_tail.pop_front();
                    }
                }
                _ => stderr_done = true,
            },
            _ = &mut deadline => {
                failure = Some(GalleryDlError::new(
                    504,
                    format!("timeout: gallery-dl ran more than {} s", RUN_TIMEOUT.as_secs()),
                ));
                break;
            }
        }
    }
    if failure.is_some() {
        let _ = child.kill().await;
    }
    let status = child.wait().await?;
    if failure.is_none() && !status.success() {
        let stderr = Vec::from(stderr_tail).join(
            "
",
        );
        failure = Some(match status.code() {
            Some(UNSUPPORTED_URL_EXIT) => {
                GalleryDlError::new(404, format!("gallery-dl doesn't read this link: {stderr}"))
            }
            code => GalleryDlError::internal(format!("gallery-dl exited with {code:?}: {stderr}")),
        });
    }
    reader.finish(failure)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(reader.finish(None).unwrap().posts.len(), 1);

        // A stopped run (rate limit, timeout) that read nothing.
        let error = read("")
            .finish(Some(GalleryDlError::new(429, "rate limited")))
            .unwrap_err();
        assert_eq!(error.code, 429);
        // Nothing and no failure: nothing found.
        assert!(read("").finish(None).unwrap().posts.is_empty());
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
            ("AuthorizationError", "", 401),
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
            ("ChallengeError", "Cloudflare challenge", 403),
            ("HttpError", "'500 Internal Server Error'", 500),
            ("KeyError", "'data'", 500),
        ];
        for (class, message, code) in cases {
            assert_eq!(error_code(class, message), code, "{class}: {message}");
        }
        assert!(is_rate_limit_wait(
            "[bluesky][info] Waiting for 0:14:59 (429 Too Many Requests)"
        ));
        assert!(!is_rate_limit_wait(
            "[twitter][info] Waiting until 12:00 (rate limit)"
        ));
        assert!(is_rate_limit_wait(
            "[twitter][info] Waiting for 12 minutes (rate limit)"
        ));
    }

    #[test]
    fn arguments_put_options_and_the_range_before_the_link() {
        let args = arguments(
            &GalleryDlRun {
                url: "https://bsky.app/profile/bsky.app".into(),
                options: vec![("extractor.bluesky.username".into(), "me".into())],
                posts: Some((13, 24)),
            },
            "cache.sqlite3",
        );
        let joined = args.join(" ");
        assert!(joined.contains("--post-range 13-24"));
        assert!(joined.contains("-o extractor.bluesky.username=me"));
        assert!(joined.contains("--cache-file cache.sqlite3"));
        assert_eq!(args.last().unwrap(), "https://bsky.app/profile/bsky.app");
    }
}
