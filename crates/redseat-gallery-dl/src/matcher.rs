//! Which site gallery-dl reads a link as, asked to gallery-dl itself: its list of sites
//! names one domain per site, while its own patterns take every domain of a site (a
//! site that moves from domain to domain, mirrors, old names). See `docs/GALLERY_DL.md`,
//! "The site of a link".
//!
//! gallery-dl runs in its server mode (`-S`) with `-E` (the extractor of a link, matched
//! offline: no request to the site), started on the first link asked and stopped by
//! itself after [`IDLE_TIMEOUT`] without one. A link is sent on a local port, with a
//! marker after it; gallery-dl answers on its output, in order: the link's progress
//! line, then its extractor's category, or an error for a link it doesn't read.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    path::Path,
    process::Stdio,
    sync::LazyLock,
    time::{Duration, Instant},
};

use nanoid::nanoid;
use redseat_log::{LogServiceType, log_error};
use redseat_process::ProcessTree;
use regex::Regex;
use rs_plugin_common_interfaces::{domain::gallery_dl::GalleryDlSite, url::RsLink};
use tokio::{
    io::AsyncWriteExt,
    net::TcpStream,
    process::{Child, Command},
    sync::{Mutex, mpsc},
};

use super::{GalleryDlError, GalleryDlResult, binary, sites};

/// gallery-dl stops by itself after this long without a link.
const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// A process this close to its idle stop is replaced rather than asked: a link sent as
/// it stops would get no answer.
const IDLE_MARGIN: Duration = Duration::from_secs(30);
/// How long gallery-dl may take to listen (a one-file executable unpacks itself first).
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a link may take to be answered (about 30 ms once its site's code is
/// loaded, 200 ms the first time).
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the server's stop waits for a link being asked before giving up on
/// stopping gallery-dl (it then stops by itself, idle).
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);
/// Answers kept, all forgotten past this many.
const MAX_ANSWERS: usize = 2000;
/// After gallery-dl failed (not downloaded, didn't start or answer twice), how long
/// links are no site's without asking it: each would wait for it otherwise.
const PAUSE_AFTER_FAILURE: Duration = Duration::from_secs(60);
/// The code of a link not asked: gallery-dl paused after a failure, or the server
/// stopping. Not logged (the failure was).
const UNAVAILABLE: i32 = 503;

static MATCHER: LazyLock<Mutex<Matcher>> = LazyLock::new(Default::default);

static PROGRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[server\]\[info\] \[\d+/\d+\] (.*)$").expect("progress regex"));

/// The site of the list a link is on: one of its domains, else the site gallery-dl
/// reads it as. `None` when neither, or when gallery-dl reads it as a page of no site
/// of the list (`directlink`, any link to a file).
pub async fn site_of(local_dir: &Path, url: &str) -> Option<GalleryDlSite> {
    if let Some(site) = sites::site_for_url(url) {
        return Some(site);
    }
    sites::site(&category(local_dir, url).await?)
}

/// Whether the site reads the link: one of its domains, else (on no domain of another
/// site of the list) gallery-dl reads it as this site.
pub async fn site_reads(local_dir: &Path, site: &GalleryDlSite, url: &str) -> bool {
    if sites::site_has_url(site, url) {
        return true;
    }
    sites::site_for_url(url).is_none()
        && category(local_dir, url).await.as_deref() == Some(&site.category)
}

/// The account a link is the profile of: on one of a site's domains
/// ([`sites::account_link`]), else on a domain gallery-dl reads as the site, with the
/// extractor of the site's profiles (the subcategory gallery-dl gives the site's
/// profile example: another page of the site, a file or a short link, is no account).
/// An error when gallery-dl couldn't be asked: the link may be an account all the same.
pub async fn account_link(local_dir: &Path, url: &str) -> GalleryDlResult<Option<RsLink>> {
    if sites::site_for_url(url).is_some() {
        return Ok(sites::account_link(url));
    }
    let Some(found) = try_extractor(local_dir, url).await? else {
        return Ok(None);
    };
    let Some(site) = sites::site(&found.category) else {
        return Ok(None);
    };
    let Some(example) = sites::profile_example(&site) else {
        return Ok(None);
    };
    if try_extractor(local_dir, &example).await? != Some(found) {
        return Ok(None);
    }
    Ok(sites::account_link_on(&site, url))
}

/// The category of gallery-dl's extractor for the link, `None` for a link it doesn't
/// read, not http, or when gallery-dl couldn't be asked (see [`try_extractor`]).
pub async fn category(local_dir: &Path, url: &str) -> Option<String> {
    try_extractor(local_dir, url)
        .await
        .ok()
        .flatten()
        .map(|found| found.category)
}

/// What gallery-dl reads a link with: its extractor's category (the site) and
/// subcategory (the kind of page).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extractor {
    pub category: String,
    pub subcategory: String,
}

/// gallery-dl's extractor for the link, `None` for a link it doesn't read, not http,
/// or on a platform gallery-dl has no executable for. An error when gallery-dl couldn't
/// be asked: logged, then it isn't asked for [`PAUSE_AFTER_FAILURE`] (an error too, not
/// logged); not downloaded yet: its download starts, an error at once. Answers are kept
/// until the executable changes.
pub async fn try_extractor(local_dir: &Path, url: &str) -> GalleryDlResult<Option<Extractor>> {
    let url = url.trim();
    if !is_web_link(url) || !binary::supported() {
        return Ok(None);
    }
    let mut matcher = MATCHER.lock().await;
    let answer = matcher.extractor(local_dir, url).await;
    if let Err(error) = &answer
        && error.code != UNAVAILABLE
    {
        log_error(
            LogServiceType::Plugin,
            format!("gallery-dl could not tell the site of {url}: {error}"),
        );
    }
    answer
}

/// Stops gallery-dl if no link is being asked (called once the executable is replaced;
/// otherwise the next link sees the change and starts the new one).
pub fn stop() {
    if let Ok(mut matcher) = MATCHER.try_lock() {
        matcher.process = None;
    }
}

/// Stops gallery-dl for good, the server stopping: its destructor doesn't run at exit,
/// and on unix the process is in a group of its own. Waits for a link being asked (a
/// few seconds at most).
pub async fn shutdown() {
    let Ok(mut matcher) = tokio::time::timeout(SHUTDOWN_WAIT, MATCHER.lock()).await else {
        return;
    };
    matcher.closed = true;
    matcher.process = None;
}

/// An http or https link, as gallery-dl gets it on a line of its own and prints it back:
/// no control character, no space.
fn is_web_link(url: &str) -> bool {
    !url.chars().any(|c| c.is_control() || c.is_whitespace())
        && reqwest::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

#[derive(Default)]
struct Matcher {
    process: Option<MatcherProcess>,
    /// By link: its extractor, `None` for a link gallery-dl doesn't read.
    answers: HashMap<String, Option<Extractor>>,
    /// The executable the answers come from ([`binary::generation`]).
    generation: u64,
    markers: u64,
    /// Until when gallery-dl isn't asked, after it failed.
    paused_until: Option<Instant>,
    /// The server is stopping: gallery-dl isn't started again.
    closed: bool,
}

impl Matcher {
    async fn extractor(
        &mut self,
        local_dir: &Path,
        url: &str,
    ) -> GalleryDlResult<Option<Extractor>> {
        let generation = binary::generation();
        if generation != self.generation {
            self.answers.clear();
            self.process = None;
            self.paused_until = None;
            self.generation = generation;
        }
        if let Some(answer) = self.answers.get(url) {
            return Ok(answer.clone());
        }
        if self.closed {
            return Err(GalleryDlError::new(UNAVAILABLE, "the server is stopping"));
        }
        if self
            .paused_until
            .is_some_and(|until| Instant::now() < until)
        {
            return Err(GalleryDlError::new(
                UNAVAILABLE,
                "gallery-dl failed a moment ago: not asked for a minute",
            ));
        }
        let answer = self.ask(local_dir, url).await;
        if answer.is_err() {
            self.paused_until = Some(Instant::now() + PAUSE_AFTER_FAILURE);
        }
        answer
    }

    async fn ask(&mut self, local_dir: &Path, url: &str) -> GalleryDlResult<Option<Extractor>> {
        // A process that stopped (idle, killed) or is about to is started again, and
        // so is one that didn't answer: once. One that doesn't start isn't tried again.
        let mut last_error = None;
        for _ in 0..2 {
            if self
                .process
                .as_mut()
                .is_none_or(|process| !process.usable())
            {
                self.process = None;
                self.process = Some(MatcherProcess::start(local_dir).await?);
            }
            let Some(process) = self.process.as_mut() else {
                continue;
            };
            self.markers += 1;
            let marker = format!("redseat-match-end-{}", self.markers);
            match process.ask(url, &marker).await {
                Ok(found) => {
                    if self.answers.len() >= MAX_ANSWERS {
                        self.answers.clear();
                    }
                    self.answers.insert(url.to_string(), found.clone());
                    return Ok(found);
                }
                Err(error) => {
                    self.process = None;
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| GalleryDlError::internal("gallery-dl did not start")))
    }
}

/// gallery-dl in server mode, killed (its whole tree) when dropped.
struct MatcherProcess {
    // Dropped first: the tree is killed before the child.
    tree: ProcessTree,
    child: Child,
    port: u16,
    key: String,
    /// Its output (stdout and stderr in one pipe, in the order written), line by line.
    lines: mpsc::UnboundedReceiver<String>,
    last_used: Instant,
}

impl MatcherProcess {
    async fn start(local_dir: &Path) -> GalleryDlResult<Self> {
        // Not waiting for a download: a link would wait minutes, and every link after it.
        let binary = binary::ready_now(local_dir).await?;
        // The executable isn't replaced while it starts.
        let _execution = binary::execution_guard().await;
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))?
            .local_addr()?
            .port();
        let key = nanoid!();
        let (reader, writer) = std::io::pipe()?;
        let mut command = Command::new(binary);
        command
            .args(arguments(port, &key))
            .env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .kill_on_drop(true);
        let (child, tree) = ProcessTree::spawn(&mut command)?;
        // The command holds the pipe's writing end: dropped, the pipe ends with the
        // process.
        drop(command);
        let (sender, lines) = mpsc::unbounded_channel();
        // A pipe of the standard library: read on a thread of its own, until it ends
        // (the process stopped) or nobody reads (the process dropped).
        std::thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            let mut line = vec![];
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&line)
                            .trim_end_matches(['\r', '\n'])
                            .to_string();
                        if sender.send(text).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let mut process = Self {
            tree,
            child,
            port,
            key,
            lines,
            last_used: Instant::now(),
        };
        process.wait_listening().await?;
        Ok(process)
    }

    async fn wait_listening(&mut self) -> GalleryDlResult<()> {
        let listening = format!("Listening on 127.0.0.1:{}", self.port);
        let deadline = tokio::time::Instant::now() + START_TIMEOUT;
        let mut last = String::new();
        loop {
            match tokio::time::timeout_at(deadline, self.lines.recv()).await {
                Ok(Some(line)) if line.contains(&listening) => return Ok(()),
                Ok(Some(line)) => last = line,
                Ok(None) => {
                    return Err(GalleryDlError::internal(format!(
                        "gallery-dl stopped before listening: {last}"
                    )));
                }
                Err(_) => {
                    return Err(GalleryDlError::internal(
                        "gallery-dl did not listen in time",
                    ));
                }
            }
        }
    }

    /// Still running, and not about to stop for being idle.
    fn usable(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => self.last_used.elapsed() < IDLE_TIMEOUT - IDLE_MARGIN,
            Ok(Some(_)) => {
                // Reaped: its group id may be reused, nothing is left to kill.
                self.tree.finished();
                false
            }
            Err(_) => false,
        }
    }

    async fn ask(&mut self, url: &str, marker: &str) -> GalleryDlResult<Option<Extractor>> {
        // Lines of an earlier link that wasn't answered in time.
        while self.lines.try_recv().is_ok() {}
        self.last_used = Instant::now();
        let message = message(&self.key, &[url, marker])?;
        let send = async {
            let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await?;
            // At once: gallery-dl reads the key and the length in one read.
            stream.write_all(&message).await?;
            stream.shutdown().await
        };
        tokio::time::timeout(ANSWER_TIMEOUT, send)
            .await
            .map_err(|_| GalleryDlError::internal("gallery-dl took no link"))??;
        let deadline = tokio::time::Instant::now() + ANSWER_TIMEOUT;
        let mut answers = Answers::new(marker);
        while !answers.done {
            match tokio::time::timeout_at(deadline, self.lines.recv()).await {
                Ok(Some(line)) => answers.push(&line),
                Ok(None) => return Err(GalleryDlError::internal("gallery-dl stopped")),
                Err(_) => return Err(GalleryDlError::internal("gallery-dl did not answer")),
            }
        }
        self.last_used = Instant::now();
        Ok(answers.extractors.remove(url))
    }
}

/// gallery-dl's arguments: server mode on `port` (local only), the extractor of each
/// link received, stopped after [`IDLE_TIMEOUT`] without one. `-o` values are JSON: the
/// key is quoted (a key of digits would be a number).
fn arguments(port: u16, key: &str) -> Vec<String> {
    let options = [
        "server.host=\"127.0.0.1\"".to_string(),
        format!("server.port={port}"),
        format!("server.key={}", serde_json::Value::from(key)),
        format!("server.timeout={}", IDLE_TIMEOUT.as_secs()),
    ];
    let mut arguments = vec!["--config-ignore".to_string(), "--no-input".to_string()];
    for option in options {
        arguments.push("-o".to_string());
        arguments.push(option);
    }
    arguments.extend(["-S".to_string(), "-E".to_string()]);
    arguments
}

/// What gallery-dl's server reads: the key, the length of the JSON (4 bytes, big
/// endian), the JSON list of links.
fn message(key: &str, urls: &[&str]) -> GalleryDlResult<Vec<u8>> {
    let payload = serde_json::to_vec(urls)?;
    let length = u32::try_from(payload.len())
        .map_err(|_| GalleryDlError::internal("too many links for gallery-dl"))?;
    let mut message = key.as_bytes().to_vec();
    message.extend(length.to_be_bytes());
    message.extend(payload);
    Ok(message)
}

/// Reads gallery-dl's answers for links sent before `marker`: each link's progress line
/// (`[server][info] [1/2] <link>`), then for a link it reads a `Category / Subcategory`
/// line followed by the values (`  "twitter" / "user"`); an error line otherwise. The
/// marker's progress line ends them.
struct Answers {
    marker: String,
    current: Option<String>,
    after_header: bool,
    extractors: HashMap<String, Extractor>,
    done: bool,
}

impl Answers {
    fn new(marker: &str) -> Self {
        Self {
            marker: marker.to_string(),
            current: None,
            after_header: false,
            extractors: HashMap::new(),
            done: false,
        }
    }

    fn push(&mut self, line: &str) {
        let after_header = std::mem::take(&mut self.after_header);
        if let Some(progress) = PROGRESS.captures(line) {
            let url = progress[1].to_string();
            self.done = url == self.marker;
            self.current = Some(url);
        } else if line.starts_with("Category / Subcategory") {
            self.after_header = true;
        } else if after_header
            && let Some(current) = &self.current
            && let Some(found) = extractor_of(line)
        {
            self.extractors.insert(current.clone(), found);
        }
    }
}

/// The category and subcategory of a values line (`  "twitter" / "user"`, a base
/// category may follow).
fn extractor_of(line: &str) -> Option<Extractor> {
    let mut values = (line.trim().split(" / ")).map(|value| serde_json::from_str::<String>(value));
    Some(Extractor {
        category: values.next()?.ok()?,
        subcategory: values.next()?.ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// gallery-dl's output for four links and the marker (recorded).
    const OUTPUT: &str = r#"[server][info] Starting IPC Server
[server][info] Listening on 127.0.0.1:64798
[server][info] Received 5 URLs:
  https://site.example/f/abc
  https://video.example/watch?v=x
  https://example.com/a.mp4
  https://x.com/someone
  redseat-match-end-1
[server][info] [1/5] https://site.example/f/abc
Category / Subcategory / Basecategory
  "somesite" / "media" / "basesite"

Filename format (default):
  "{filename}.{extension}"

Directory format (default):
  ["{category}"]

[server][info] [2/5] https://video.example/watch?v=x
[gallery-dl][error] Unsupported URL 'https://video.example/watch?v=x'
[server][info] [3/5] https://example.com/a.mp4
Category / Subcategory
  "directlink" / "example.com"

Filename format (default):
  "{domain}/{path}/{filename}.{extension}"

[server][info] [4/5] https://x.com/someone
Category / Subcategory
  "twitter" / "user"

Directory format (default):
  ["{category}","{user[name]}"]

[server][info] [5/5] redseat-match-end-1
[gallery-dl][error] Unsupported URL 'redseat-match-end-1'"#;

    #[test]
    fn reads_the_category_of_each_link_until_the_marker() {
        let mut answers = Answers::new("redseat-match-end-1");
        let mut lines = OUTPUT.lines();
        for line in lines.by_ref() {
            answers.push(line);
            if answers.done {
                break;
            }
        }
        // Done at the marker's progress line: only its error follows.
        assert!(answers.done);
        assert_eq!(lines.count(), 1);
        let found = |url: &str| {
            (answers.extractors.get(url))
                .map(|found| (found.category.as_str(), found.subcategory.as_str()))
        };
        assert_eq!(
            found("https://site.example/f/abc"),
            Some(("somesite", "media"))
        );
        assert_eq!(found("https://video.example/watch?v=x"), None);
        assert_eq!(
            found("https://example.com/a.mp4"),
            Some(("directlink", "example.com"))
        );
        assert_eq!(found("https://x.com/someone"), Some(("twitter", "user")));
        // The list of links received is no answer.
        assert_eq!(answers.extractors.len(), 3);
    }

    #[test]
    fn another_marker_does_not_end_the_answers() {
        let mut answers = Answers::new("redseat-match-end-2");
        for line in OUTPUT.lines() {
            answers.push(line);
        }
        assert!(!answers.done);
    }

    #[test]
    fn the_message_is_the_key_the_length_and_the_links() {
        let message = message("k1", &["https://a.example/", "end"]).unwrap();
        let payload = br#"["https://a.example/","end"]"#;
        assert_eq!(&message[..2], b"k1");
        assert_eq!(&message[2..6], &(payload.len() as u32).to_be_bytes());
        assert_eq!(&message[6..], payload);
    }

    #[test]
    fn the_key_is_a_json_string() {
        let arguments = arguments(4000, "123");
        assert!(arguments.contains(&"server.key=\"123\"".to_string()));
        assert!(arguments.contains(&"server.port=4000".to_string()));
        assert_eq!(arguments.last().map(String::as_str), Some("-E"));
    }

    #[test]
    fn only_web_links_are_asked() {
        assert!(is_web_link("https://site.example/a"));
        assert!(!is_web_link("ftp://site.example/a"));
        assert!(!is_web_link("https://site.example/a\nhttps://b.example/"));
        assert!(!is_web_link("not a link"));
        assert!(!is_web_link("https://site.example/a b"));
    }

    /// Asks the gallery-dl the server downloaded (run by hand:
    /// `cargo test -p redseat-gallery-dl matcher -- --ignored`).
    #[tokio::test]
    #[ignore]
    async fn asks_the_downloaded_gallery_dl() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let local_dir = std::env::var("REDSEAT_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| dir.path().to_path_buf());
        binary::load_saved_sites(&local_dir).await;
        let twitter = category(&local_dir, "https://mobile.twitter.com/someone/status/1").await;
        assert_eq!(twitter.as_deref(), Some("twitter"));
        assert_eq!(
            category(&local_dir, "https://video.example/watch?v=x").await,
            None
        );
        let started = Instant::now();
        assert_eq!(
            category(&local_dir, "https://x.com/someone")
                .await
                .as_deref(),
            Some("twitter")
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        // A profile on another domain of a site is its account; a post there is none.
        let account = account_link(&local_dir, "https://fxtwitter.com/someone")
            .await
            .unwrap();
        let account = account.map(|link| (link.platform, link.id));
        assert_eq!(account, Some(("twitter".into(), "someone".into())));
        let post = account_link(&local_dir, "https://fxtwitter.com/someone/status/1").await;
        assert_eq!(post.unwrap(), None);
        // A link of a site on another domain than its list's, and its site's category
        // (`GALLERY_DL_LINK=<link> GALLERY_DL_SITE=<category>`).
        if let (Ok(link), Ok(expected)) = (
            std::env::var("GALLERY_DL_LINK"),
            std::env::var("GALLERY_DL_SITE"),
        ) {
            assert!(
                sites::site_for_url(&link).is_none(),
                "on the list's domains"
            );
            let site = site_of(&local_dir, &link).await.map(|site| site.category);
            assert_eq!(site.as_deref(), Some(expected.as_str()));
        }
    }
}
