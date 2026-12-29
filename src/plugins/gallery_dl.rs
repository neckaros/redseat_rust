//! gallery-dl sites as plugins: a plugin row whose path is `gallery-dl:<category>` is
//! run by the server, not by a wasm module ([`PluginRuntime::GalleryDl`]). Its calls
//! take and answer the JSON a wasm plugin's do:
//!
//! - `lookup` (a person's latest posts, from their links on the site), one request per
//!   post, its link to process later;
//! - `process` (a link of the site): its file, or the choice of its files.
//!
//! Anything else answers 404, like a function a wasm plugin doesn't export. A page link
//! of a gallery-dl site no plugin takes is processed the same way, without credential
//! ([`process_unclaimed`]). See `docs/GALLERY_DL.md`.
//!
//! [`PluginRuntime::GalleryDl`]: crate::domain::plugin::PluginRuntime

use std::{
    cmp::Reverse,
    collections::HashSet,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use rs_plugin_common_interfaces::{
    CredentialType, PluginCredential, PluginInformation, PluginType, RsFileType,
    domain::{
        blocker::{BlockerNeed, SiteSession},
        gallery_dl::{GalleryDlLogin, GalleryDlSite},
        plugin::PagePlugin,
    },
    lookup::{RsLookupQuery, RsLookupSourceResult, RsLookupWrapper},
    request::{RsCookie, RsRequest, RsRequestFiles, RsRequestPluginRequest, RsRequestStatus},
};
use serde::Serialize;

use super::answered_at_once;
use super::credentials::{CREDENTIAL_REFUSED, CredentialGate};
use super::sources::RsRequestHeader;
use crate::model::{
    blockers::{BlockerGate, Blockers, CHECK_REQUIRED, verify_need, waiting_for_check},
    site_sessions::SiteSessions,
};
use crate::tools::{
    file_tools::{filename_from_path, get_mime_from_filename},
    gallery_dl::{
        GalleryDlError, matcher,
        run::{self, GalleryDlFile, GalleryDlOutput, GalleryDlPost, GalleryDlRun, RUN_TIMEOUT},
        sites,
    },
    log::{LogServiceType, log_error},
    shared_runs::{SharedRuns, key_of},
};

/// The path of a gallery-dl site's plugin: `gallery-dl:<category>`.
pub const PATH_PREFIX: &str = "gallery-dl:";
/// The functions of a gallery-dl site's plugin.
pub const FUNCTIONS: [&str; 2] = ["lookup", "process"];
/// Posts in a page of a lookup.
const PAGE_SIZE: usize = 12;

pub type CallError = (extism::Error, i32);

/// The path of the site's plugin.
pub fn plugin_path(category: &str) -> String {
    format!("{PATH_PREFIX}{category}")
}

/// The site category of a gallery-dl plugin's path.
pub fn path_category(path: &str) -> Option<&str> {
    path.strip_prefix(PATH_PREFIX)
}

/// The infos of the site's plugin, as a wasm plugin's `infos` answers them.
pub fn plugin_infos(site: &GalleryDlSite) -> PluginInformation {
    let credential_kind = match site.login {
        GalleryDlLogin::Cookies => Some(CredentialType::Cookies {
            url: site.domains.first().cloned().unwrap_or_default(),
        }),
        GalleryDlLogin::Login | GalleryDlLogin::LoginRequired => Some(CredentialType::Password),
        GalleryDlLogin::ApiKey => Some(CredentialType::Token),
        GalleryDlLogin::OAuth | GalleryDlLogin::None => None,
    };
    PluginInformation {
        name: format!("{} (gallery-dl)", site.name),
        capabilities: vec![PluginType::Lookup, PluginType::Request],
        publisher: "gallery-dl".to_string(),
        description: format!(
            "{name} read by gallery-dl: the latest posts of a person, from their {name} \
             link, and the files of {name} links.",
            name = site.name
        ),
        credential_kind,
        credential_help: site.credential_help.clone(),
        version: 1,
        interface_version: 1,
        // One run at a time per site.
        max_instances: Some(1),
        ..Default::default()
    }
}

/// The site's domains as a plugin declares its own (`a.example`), with their path when
/// only the pages under it are the site's (`a.example/novel`).
pub fn page_domains(site: &GalleryDlSite) -> Vec<String> {
    let mut domains = vec![];
    for root in &site.domains {
        let Some((host, url)) = reqwest::Url::parse(root)
            .ok()
            .and_then(|url| Some((url.host_str()?.to_string(), url)))
        else {
            continue;
        };
        let host = host.strip_prefix("www.").unwrap_or(&host);
        let domain = format!("{host}{}", url.path().trim_end_matches('/'));
        if !domains.contains(&domain) {
            domains.push(domain);
        }
    }
    domains
}

/// The sites whose pages the server reads with gallery-dl though no plugin does
/// ([`process_unclaimed`]): those needing no account, without the domains of `plugins`
/// (the library's). Each is listed as its plugin would be, its path for id.
pub fn unclaimed_sites(sites: &[GalleryDlSite], plugins: &[PagePlugin]) -> Vec<PagePlugin> {
    let claimed: HashSet<&String> = plugins.iter().flat_map(|p| &p.domains).collect();
    (sites.iter())
        .filter(|site| site.login == GalleryDlLogin::None)
        .map(|site| PagePlugin {
            id: plugin_path(&site.category),
            name: plugin_infos(site).name,
            domains: (page_domains(site).into_iter())
                .filter(|domain| !claimed.contains(domain))
                .collect(),
        })
        .filter(|site| !site.domains.is_empty())
        .collect()
}

fn call_error(error: GalleryDlError) -> CallError {
    (extism::Error::msg(error.message), error.code)
}

fn not_found(message: impl Into<String>) -> CallError {
    (extism::Error::msg(message.into()), 404)
}

/// Runs the plugin's `function` on its JSON input, answering JSON, and when it
/// started running (after its turn). `gate` is the credential's and `blockers` the
/// blockers', both checked once the call has the site's turn and told of a failure
/// before it lets go of it.
pub async fn call(
    site: &GalleryDlSite,
    function: &str,
    input: &[u8],
    gate: Option<&CredentialGate>,
    blockers: Option<&BlockerGate>,
    plugin: &str,
) -> (Result<Vec<u8>, CallError>, Instant) {
    let parse_error = |error: serde_json::Error| {
        (
            Err((extism::Error::msg(error.to_string()), 400)),
            Instant::now(),
        )
    };
    match function {
        "lookup" => match serde_json::from_slice::<RsLookupWrapper>(input) {
            Ok(input) => json_answer(lookup(site, input, gate, blockers, plugin).await),
            Err(error) => parse_error(error),
        },
        "process" => match serde_json::from_slice::<RsRequestPluginRequest>(input) {
            Ok(input) => json_answer(
                process(
                    site,
                    input.request,
                    input.credential.as_ref(),
                    gate,
                    blockers,
                    plugin,
                )
                .await,
            ),
            Err(error) => parse_error(error),
        },
        _ => (
            Err(not_found(format!("gallery-dl plugins have no {function}"))),
            Instant::now(),
        ),
    }
}

fn json_answer<T: Serialize>(
    (result, started): (Result<T, CallError>, Instant),
) -> (Result<Vec<u8>, CallError>, Instant) {
    let result = result.and_then(|answer| {
        serde_json::to_vec(&answer).map_err(|error| (extism::Error::msg(error.to_string()), 500))
    });
    (result, started)
}

/// How long a run's posts answer the same run again (same site, link, posts and
/// credential): file links stay valid for hours, and a player asks for a video several
/// times.
const RUN_KEEP: Duration = Duration::from_secs(5 * 60);
/// At most this many runs' posts kept.
const RUNS_KEPT: usize = 64;

/// What a run answers (shared by its callers), with when it had its site's turn.
type RunOutput = (Arc<GalleryDlOutput>, Instant);

/// A run's failure, never kept: with when it had its site's turn, and whether a gate
/// answered it at once, gallery-dl not run (see `plugins::answered_at_once`).
#[derive(Debug, Clone)]
struct RunError {
    error: GalleryDlError,
    started: Instant,
    at_once: bool,
}

impl RunError {
    fn new(error: GalleryDlError, started: Instant) -> Self {
        Self {
            error,
            started,
            at_once: false,
        }
    }

    /// A gate's answer, `error` as it gave it.
    fn at_once((error, code): CallError, started: Instant) -> Self {
        Self {
            error: GalleryDlError::new(code, error.to_string()),
            started,
            at_once: true,
        }
    }

    fn call_error(self) -> CallError {
        if self.at_once {
            (answered_at_once(self.error.message), self.error.code)
        } else {
            call_error(self.error)
        }
    }
}

/// The runs of gallery-dl, shared: see [`run_in_turn`].
static RUNS: LazyLock<SharedRuns<String, RunOutput, RunError>> =
    LazyLock::new(|| SharedRuns::new(RUN_KEEP, RUNS_KEPT));

/// What tells a run from another: the site, the link, the posts asked, the
/// credential and the session of the link's host (their values, hashed with the rest).
fn run_key(
    site: &GalleryDlSite,
    call: &GalleryDlRun,
    credential: Option<&PluginCredential>,
    gate: Option<&CredentialGate>,
    session: Option<&SiteSession>,
) -> String {
    key_of(&serde_json::json!([
        site.category,
        call.url,
        call.posts,
        call.options,
        call.keep_cookies,
        credential,
        gate.map(|gate| (&gate.credential, gate.fingerprint)),
        session,
    ]))
}

/// Runs gallery-dl in the site's turn, with the credential. A link is read at most
/// once every few minutes: a call made while the same run (see [`run_key`]) goes on
/// waits for it, and its posts answer the same run for [`RUN_KEEP`]. A failure goes
/// only to the calls that waited for it (a 401 refuses the credential once), never
/// kept. A run stopped by an anti-bot check or a refused credential (a blocker, 428 or
/// 401) is such a failure, whatever it read before ([`stopped_by_blocker`]): its
/// partial posts are never kept, and a call once the blocker is solved runs again.
async fn run_in_turn(
    site: &GalleryDlSite,
    call: GalleryDlRun,
    credential: Option<&PluginCredential>,
    gate: Option<&CredentialGate>,
    blockers: Option<&BlockerGate>,
    plugin: &str,
) -> (Result<Arc<GalleryDlOutput>, CallError>, Instant) {
    let called = Instant::now();
    // Its site's anti-bot check is awaited: not run, it answers the check at once.
    if let Some(BlockerNeed::Verify { url, .. }) = Blockers::server().verify_blocking(&call.url) {
        return (Err((extism::Error::msg(url), CHECK_REQUIRED)), called);
    }
    // The server's session of the link's host: its cookies and user agent go with the
    // credential's (see `credentials::credential_options`).
    let session = SiteSessions::server().for_url(&call.url);
    let key = run_key(site, &call, credential, gate, session.as_ref());
    let (site, credential, gate, blockers, plugin) = (
        site.clone(),
        credential.cloned(),
        gate.cloned(),
        blockers.cloned(),
        plugin.to_string(),
    );
    let answer = RUNS
        .run(key, move || {
            run_once(site, call, credential, gate, blockers, session, plugin)
        })
        .await;
    // A kept run answers at once.
    match answer {
        Ok((output, started)) => (Ok(output), started.max(called)),
        Err(error) => {
            let started = error.started.max(called);
            (Err(error.call_error()), started)
        }
    }
}

/// What a run answers: the failure that stopped it when a person must do something
/// first (a blocker: a refused credential or an anti-bot check), a failure never kept,
/// else its posts (a run stopped otherwise keeps those it read).
fn stopped_by_blocker(
    result: Result<GalleryDlOutput, GalleryDlError>,
) -> Result<GalleryDlOutput, GalleryDlError> {
    match result {
        Ok(GalleryDlOutput {
            stopped: Some(stopped),
            ..
        }) if matches!(stopped.code, CREDENTIAL_REFUSED | CHECK_REQUIRED) => Err(stopped),
        result => result,
    }
}

async fn run_once(
    site: GalleryDlSite,
    mut call: GalleryDlRun,
    credential: Option<PluginCredential>,
    gate: Option<CredentialGate>,
    blockers: Option<BlockerGate>,
    session: Option<SiteSession>,
    plugin: String,
) -> Result<RunOutput, RunError> {
    let Some(turn) = run::site_turn(&site.category, RUN_TIMEOUT).await else {
        log_error(
            LogServiceType::Plugin,
            format!("Plugin {plugin} timed out waiting for its turn"),
        );
        return Err(RunError::new(
            GalleryDlError::new(504, "timeout"),
            Instant::now(),
        ));
    };
    let started = Instant::now();
    // A refused credential is never sent: see `credentials`.
    if let Some(refused) = gate.as_ref().and_then(|gate| gate.refused_error(&plugin)) {
        return Err(RunError::at_once(refused, started));
    }
    // Nor is a site whose check opened, or a plugin whose sign-in opened, while it waited
    // for its turn.
    if let Some(BlockerNeed::Verify { url, .. }) = Blockers::server().verify_blocking(&call.url) {
        return Err(RunError::new(
            GalleryDlError::new(CHECK_REQUIRED, url),
            started,
        ));
    }
    if let Some(blocked) = (blockers.as_ref()).and_then(|gate| gate.blocked_error(&plugin)) {
        return Err(RunError::at_once(blocked, started));
    }
    let file_id = gate
        .as_ref()
        .map(|gate| gate.credential.clone())
        .unwrap_or_else(|| site.category.clone());
    let result = async {
        // The credential's options, then the run's own.
        let mut options = crate::tools::gallery_dl::credentials::credential_options(
            &site,
            credential.as_ref(),
            &file_id,
            session.as_ref(),
        )
        .await?;
        options.append(&mut call.options);
        call.options = options;
        run::run(&turn, &call).await
    }
    .await;
    let failure = match &result {
        Ok(output) => output.stopped.as_ref(),
        Err(error) => Some(error),
    };
    // Told before the turn is let go of: a call waiting for it sees the refusal or the
    // blocker. A run stopped after a few posts too.
    if let Some(error) = failure {
        if let Some(gate) = &gate {
            gate.after_call(&plugin, &call_error(error.clone()), blockers.as_ref());
        }
        if let Some(gate) = &blockers {
            gate.after_call(&call_error(error.clone()));
        }
    }
    stopped_by_blocker(result)
        .map(|output| (Arc::new(output), started))
        .map_err(|error| RunError::new(error, started))
}

// region: lookup

/// A lookup's answer with the key of the next page, as wasm plugins answer it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LookupAnswer {
    result: RsLookupSourceResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_page_key: Option<String>,
}

/// A person's latest posts on the site, [`PAGE_SIZE`] a page for each of their accounts
/// on it (see [`sites::profile_urls`]), read one after the other.
async fn lookup(
    site: &GalleryDlSite,
    input: RsLookupWrapper,
    gate: Option<&CredentialGate>,
    blockers: Option<&BlockerGate>,
    plugin: &str,
) -> (Result<LookupAnswer, CallError>, Instant) {
    let not_applicable = || LookupAnswer {
        result: RsLookupSourceResult::NotApplicable,
        next_page_key: None,
    };
    let RsLookupQuery::Person(person) = input.query else {
        return (Ok(not_applicable()), Instant::now());
    };
    let accounts = sites::profile_urls(site, person.socials.as_deref().unwrap_or_default());
    if accounts.is_empty() {
        return (Ok(not_applicable()), Instant::now());
    }
    let (posts, read) = page_of(person.page_key.as_deref(), &accounts);
    let credential = input.credential.as_ref();
    let run = |url: String, options: Vec<(String, String)>| {
        let call = GalleryDlRun {
            url,
            posts: Some(posts),
            options,
            ..Default::default()
        };
        run_in_turn(site, call, credential, gate, blockers, plugin)
    };
    let (outputs, started) = read_accounts(&read, |account| {
        let url = accounts[account].clone();
        async move {
            let (output, started) = run(url.clone(), vec![]).await;
            match (&output, all_posts_url(site, &url)) {
                (Ok(read), Some(all)) if read.listed == 0 && read.stopped.is_none() => {
                    (run(all, all_posts_options()).await.0, started)
                }
                _ => (output, started),
            }
        }
    })
    .await;
    let answer = outputs.map(|outputs| {
        let requests = posts_of(outputs.iter().map(|(_, output)| output.as_ref()));
        LookupAnswer {
            next_page_key: next_page_key(posts, &outputs, &accounts),
            result: if requests.is_empty() {
                RsLookupSourceResult::NotFound
            } else {
                RsLookupSourceResult::Requests(requests)
            },
        }
    });
    (answer, started)
}

/// The page of all the posts of an account, read when its profile listed none: on X a
/// profile is its media tab, which the site answers empty for some accounts whose posts
/// hold files. `None` for another site or a link that isn't a profile.
fn all_posts_url(site: &GalleryDlSite, profile: &str) -> Option<String> {
    let profile = profile.trim_end_matches('/');
    let (_, path) = profile.split_once("://")?.1.split_once('/')?;
    (site.category == "twitter" && !path.is_empty() && !path.contains(['/', '?', '#']))
        .then(|| format!("{profile}/tweets"))
}

/// The options of a read of all the posts: a post without files counts too (the site's
/// `text-tweets`), so a page is its 12 latest posts, whatever an account posted lately,
/// and costs a few calls to the site.
fn all_posts_options() -> Vec<(String, String)> {
    vec![("text-tweets".into(), "true".into())]
}

/// What each account answers, with its place among the person's, and when the first was
/// read. A refused credential, an anti-bot check, a rate limit or the time limit
/// ([`run::ends_reads`]) ends
/// it at once, also one met after a few posts when an account is left to read; another
/// failure (an account renamed, private) is logged and the others read. No post read: the
/// failure, rather one that isn't a 404 (nothing found, kept as such).
async fn read_accounts<F, Fut>(
    accounts: &[usize],
    mut read: F,
) -> (
    Result<Vec<(usize, Arc<GalleryDlOutput>)>, CallError>,
    Instant,
)
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = (Result<Arc<GalleryDlOutput>, CallError>, Instant)>,
{
    let mut first_started = None;
    let mut outputs = vec![];
    let mut failure: Option<CallError> = None;
    for (ix, account) in accounts.iter().enumerate() {
        let (output, started) = read(*account).await;
        let first_started = *first_started.get_or_insert(started);
        match output {
            Ok(output) => {
                if let Some(stopped) = &output.stopped
                    && ix + 1 < accounts.len()
                {
                    return (Err(call_error(stopped.clone())), first_started);
                }
                outputs.push((*account, output));
            }
            Err(error) if run::ends_reads(error.1) => return (Err(error), first_started),
            Err(error) => {
                if accounts.len() > 1 {
                    let (message, code) = &error;
                    log_error(
                        LogServiceType::Plugin,
                        format!("Reading an account of a person failed: {code} {message:#}"),
                    );
                }
                if failure.as_ref().is_none_or(|(_, code)| *code == 404) {
                    failure = Some(error);
                }
            }
        }
    }
    let read = match failure {
        Some(error) if outputs.iter().all(|(_, output)| output.posts.is_empty()) => Err(error),
        _ => Ok(outputs),
    };
    (read, first_started.unwrap_or_else(Instant::now))
}

/// The posts read of each account: as the site lists them for one; of several, newest
/// first, a post of two accounts (made together) once.
fn posts_of<'a>(outputs: impl ExactSizeIterator<Item = &'a GalleryDlOutput>) -> Vec<RsRequest> {
    let several = outputs.len() > 1;
    let mut posts: Vec<RsRequest> = outputs
        .flat_map(|output| output.posts.iter().filter_map(post_request))
        .collect();
    if several {
        let mut links = HashSet::new();
        posts.retain(|post| links.insert(post.origin_url.clone().unwrap_or(post.url.clone())));
        posts.sort_by_key(|post| Reverse(post.created));
    }
    posts
}

/// The key of the page after `posts`: its first post (`13`), then, when some of the
/// `accounts` have no more, the ids of those that do (`13:5f3a9c01,c2d47e80`). `None`
/// when no account filled its page.
fn next_page_key(
    posts: (usize, usize),
    outputs: &[(usize, Arc<GalleryDlOutput>)],
    accounts: &[String],
) -> Option<String> {
    let more: Vec<String> = (outputs.iter())
        .filter(|(_, output)| output.listed >= PAGE_SIZE)
        .map(|(account, _)| account_id(&accounts[*account]))
        .collect();
    let first = posts.1.checked_add(1).filter(|_| !more.is_empty())?;
    Some(match more.len() == accounts.len() {
        true => first.to_string(),
        false => format!("{first}:{}", more.join(",")),
    })
}

/// An account in a page key, whatever its place among the person's links.
fn account_id(url: &str) -> String {
    let mut id = key_of(&url);
    id.truncate(8);
    id
}

/// The posts of a page and the places of the `accounts` to read for it, from its key
/// ([`next_page_key`]): all of them for a first page or a key that names none, those
/// the person still has otherwise.
fn page_of(key: Option<&str>, accounts: &[String]) -> ((usize, usize), Vec<usize>) {
    let (first, named) = match key.and_then(|key| key.split_once(':')) {
        Some((first, named)) => (Some(first), Some(named)),
        None => (key, None),
    };
    let posts = page_range(first);
    let named = named.filter(|_| posts.0 > 1);
    let read = (accounts.iter().enumerate())
        .filter(|(_, url)| {
            let id = account_id(url);
            named.is_none_or(|named| named.split(',').any(|name| name.trim() == id))
        })
        .map(|(account, _)| account)
        .collect();
    (posts, read)
}

/// The posts of a page (counted from 1, both included) from its first post: an invalid
/// one (not a number, 0, too large) is the first page.
fn page_range(key: Option<&str>) -> (usize, usize) {
    key.and_then(|key| key.trim().parse::<usize>().ok())
        .filter(|first| *first >= 1)
        .and_then(|first| Some((first, first.checked_add(PAGE_SIZE - 1)?)))
        .unwrap_or((1, PAGE_SIZE))
}

/// A post of a lookup: its link (the post key) to process when added, kept (a page
/// link stays valid), with its first photo as thumbnail, else a video's cover
/// ([`file_picture`]). A post without a link is its
/// first file (with the headers it needs), not kept.
pub fn post_request(post: &GalleryDlPost) -> Option<RsRequest> {
    let first = post.files.first()?;
    let key = post.key();
    let (url, headers, permanent) = match key.as_deref().filter(|key| key.starts_with("http")) {
        Some(link) => (link.to_string(), None, true),
        None => {
            let link = file_link(first);
            (link.url, link.headers, false)
        }
    };
    let single = (post.files.len() == 1).then_some(first);
    Some(RsRequest {
        url,
        headers,
        permanent,
        status: RsRequestStatus::Unprocessed,
        origin_url: key,
        kind: Some(match single {
            Some(file) => file_kind(file),
            None => RsFileType::Album,
        }),
        // Without a page, only the first file is added.
        file_count: Some(if permanent {
            post.files.len() as u32
        } else {
            1
        }),
        filename: single.and_then(GalleryDlFile::filename),
        mime: single.and_then(file_mime),
        thumbnail: post
            .files
            .iter()
            .find(|file| file_kind(file) == RsFileType::Photo)
            .or(post.files.iter().find(|file| file.cover_url().is_some()))
            .and_then(file_picture)
            .map(Box::new),
        created: post.created().or_else(|| first.created()),
        title: post_title(post),
        description: post.text().map(str::to_string),
        ..Default::default()
    })
}

/// A short title: the post's, else the first line of its text, at most 80 characters.
fn post_title(post: &GalleryDlPost) -> Option<String> {
    if let Some(title) = post.title() {
        return Some(title.to_string());
    }
    let line = post
        .text()?
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let mut title: String = line.chars().take(80).collect();
    if line.chars().count() > 80 {
        title.push('…');
    }
    Some(title)
}

// endregion: lookup

// region: process

/// The file of a link of the site, or the choice of its files (unless `selected_file`
/// names one). A link the site doesn't read (none of its domains, nor read as the site
/// by gallery-dl, see `matcher`) answers 404 at once; one off its listed domains is read
/// without the credential.
async fn process(
    site: &GalleryDlSite,
    request: RsRequest,
    credential: Option<&PluginCredential>,
    gate: Option<&CredentialGate>,
    blockers: Option<&BlockerGate>,
    plugin: &str,
) -> (Result<RsRequest, CallError>, Instant) {
    if !matcher::site_reads(site, &request.url).await {
        return (
            Err(not_found(format!("Not a {} link", site.name))),
            Instant::now(),
        );
    }
    // Off the site's listed domains (read as the site by gallery-dl), without the
    // credential: a login or an API key isn't tied to a domain as cookies are, and a
    // refusal there says nothing of the credential on the site.
    let (credential, gate) = match sites::site_has_url(site, &request.url) {
        true => (credential, gate),
        false => (None, None),
    };
    // The cookies the site sets go with the file (some hosts answer it only with those
    // of its page), unless the run is signed in: its cookies are then the account's.
    let call = GalleryDlRun {
        url: request.url.clone(),
        keep_cookies: credential.is_none(),
        ..Default::default()
    };
    let page = request.url.clone();
    let (output, started) = run_in_turn(site, call, credential, gate, blockers, plugin).await;
    let result = output.and_then(|output| {
        resolve(request, &output.posts, &output.cookies)
            .ok_or_else(|| not_found("No such file in this link"))
    });
    let result = match result {
        Ok(mut read) => {
            add_needed_referer(&mut read, &page).await;
            Ok(read)
        }
        Err(error) => Err(error),
    };
    (result, started)
}

/// How long the host of a file may take to answer whether it wants a referer.
const REFERER_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// A file its host refuses without a referer (401 or 403) and answers with its page's
/// site (`page`) as one gets that referer, as gallery-dl reads its files: some image
/// hosts refuse any other. It is then read through the server only (`finalPrivate`): a
/// client can't send it. Its thumbnail the same. A file that already has a referer, or
/// that answers without one, is left as it is (still a redirect when it was one).
async fn add_needed_referer(request: &mut RsRequest, page: &str) {
    if !matches!(
        request.status,
        RsRequestStatus::FinalPublic | RsRequestStatus::FinalPrivate
    ) {
        return;
    }
    let Some(referer) = page_site(page) else {
        return;
    };
    let file = refused_without_referer(request, &referer).await;
    let thumbnail = match request.thumbnail.as_deref() {
        Some(thumbnail) if thumbnail.url == request.url => file,
        Some(thumbnail) => refused_without_referer(thumbnail, &referer).await,
        None => false,
    };
    if file {
        request.referer = Some(referer.clone());
        request.status = RsRequestStatus::FinalPrivate;
    }
    if thumbnail && let Some(thumbnail) = request.thumbnail.as_mut() {
        thumbnail.referer = Some(referer);
    }
}

/// Whether the host refuses the file without a referer (401 or 403) and answers it with
/// `referer` (a quick `HEAD` each, with the request's headers and the server's session
/// of the host). A file with a referer of its own, or a manifest, is not asked.
async fn refused_without_referer(request: &RsRequest, referer: &str) -> bool {
    if request.manifest.is_some() || has_referer(request) {
        return false;
    }
    async fn status(request: &RsRequest, referer: Option<&str>) -> Option<u16> {
        let asked = RsRequest {
            referer: referer.map(str::to_string),
            ..request.clone()
        };
        let answer = reqwest::Client::new()
            .head(&asked.url)
            .timeout(REFERER_CHECK_TIMEOUT)
            .add_request_headers(&asked, &None)
            .ok()?
            .send()
            .await
            .ok()?;
        Some(answer.status().as_u16())
    }
    matches!(status(request, None).await, Some(401 | 403))
        && status(request, Some(referer))
            .await
            .is_some_and(|status| (200..300).contains(&status))
}

/// Whether the request names a referer: its own, or in its headers.
fn has_referer(request: &RsRequest) -> bool {
    request.referer.is_some()
        || (request.headers.iter().flatten()).any(|(name, _)| name.eq_ignore_ascii_case("referer"))
}

/// The site of a page (`https://host/`), as a referer: `None` for a page not http.
fn page_site(page: &str) -> Option<String> {
    reqwest::Url::parse(page)
        .ok()
        .filter(|page| matches!(page.scheme(), "http" | "https"))
        .map(|page| format!("{}/", page.origin().ascii_serialization()))
}

/// A page link of a gallery-dl site no plugin took (one of its domains, else read as
/// the site by gallery-dl, see `matcher`), processed without credential;
/// `None` when it isn't one, `allowed` refuses its site (see
/// `PluginManager::request`) or gallery-dl can't read it (the usual fallback then).
/// An anti-bot check it meets opens its blocker in `blockers` before the site's turn is
/// let go of, as a plugin's call does: a run waiting for the turn doesn't ask the site.
pub async fn process_unclaimed(
    request: &RsRequest,
    allowed: impl Fn(&GalleryDlSite) -> bool,
    blockers: &Blockers,
) -> Option<RsRequest> {
    let site = matcher::site_of(&request.url)
        .await
        .filter(|site| allowed(site))?;
    let name = format!("{} (gallery-dl)", site.name);
    let gate = BlockerGate::checks(blockers);
    match process(&site, request.clone(), None, None, Some(&gate), &name)
        .await
        .0
    {
        Ok(processed) => Some(processed),
        // The site wants an anti-bot check: the request waits for it.
        Err((error, CHECK_REQUIRED)) if verify_need(&error.to_string()).is_some() => {
            Some(waiting_for_check(request.clone(), &error.to_string()))
        }
        Err((error, code)) => {
            if code != 404 {
                log_error(
                    LogServiceType::Plugin,
                    format!("gallery-dl could not read {}: {code} {error}", request.url),
                );
            }
            None
        }
    }
}

/// The request for one of the posts' files: the only one, else the one `selected_file`
/// names, else the choice of them all (`NeedFileSelection`). `None`: no file, or no
/// file of that name. `cookies`: those the site set during the run, given to the file
/// with its page as referer ([`add_run_cookies`]).
pub fn resolve(
    mut request: RsRequest,
    posts: &[GalleryDlPost],
    cookies: &[RsCookie],
) -> Option<RsRequest> {
    let files: Vec<(&GalleryDlPost, &GalleryDlFile)> = posts
        .iter()
        .flat_map(|post| post.files.iter().map(move |file| (post, file)))
        .collect();
    let names = file_names(&files);
    let index = match (files.len(), request.selected_file.as_deref()) {
        (0, _) => return None,
        (1, _) => 0,
        (_, Some(selected)) => names.iter().position(|name| name == selected)?,
        (_, None) => {
            request.files = Some(
                files
                    .iter()
                    .zip(&names)
                    .map(|((post, file), name)| RsRequestFiles {
                        name: name.clone(),
                        size: file.size().unwrap_or_default(),
                        mime: file_mime(file),
                        description: file.description().or(post.text()).map(str::to_string),
                        ..Default::default()
                    })
                    .collect(),
            );
            request.status = RsRequestStatus::NeedFileSelection;
            return Some(request);
        }
    };
    let (post, file) = files[index];
    let link = file_link(file);
    let page = std::mem::take(&mut request.url);
    // The file's own request: the page's referer and cookies don't go with it.
    request.url = link.url;
    request.headers = link.headers;
    request.referer = None;
    request.cookies = link.cookies;
    request.manifest = link.manifest;
    add_run_cookies(&mut request, cookies, &page);
    request.status = if file.ytdl_url().is_some() || request.needs_headers() {
        RsRequestStatus::FinalPrivate
    } else {
        RsRequestStatus::FinalPublic
    };
    // The size read was the page's, not the file's: the file's, when the site gives it.
    request.size = file.size();
    // A file's link is often signed and expires.
    request.permanent = false;
    request.filename = Some(names[index].clone());
    request.mime = file_mime(file);
    request.kind = Some(file_kind(file));
    request.created = file.created().or(post.created()).or(request.created);
    if request.title.is_none() {
        request.title = post_title(post);
    }
    if request.description.is_none() {
        request.description = post.text().or(file.description()).map(str::to_string);
    }
    if request.origin_url.is_none() {
        request.origin_url = post.key().filter(|key| key.starts_with("http"));
    }
    if request.thumbnail.is_none() {
        request.thumbnail = file_picture(file).map(|mut picture| {
            add_run_cookies(&mut picture, cookies, &page);
            Box::new(picture)
        });
    }
    Some(request)
}

/// The cookies the site set during the run (`cookies`, see `GalleryDlRun::keep_cookies`)
/// of the file's host (or one of its parents; a secure one only over https) and of its
/// path (or a parent) added to its request, but a name it has,
/// and when some were, its page's site (`page`) as referer unless its headers name one:
/// some hosts answer a file only with the cookies and the referer of its page.
fn add_run_cookies(request: &mut RsRequest, cookies: &[RsCookie], page: &str) {
    let Some(url) = reqwest::Url::parse(&request.url).ok() else {
        return;
    };
    let mut own = request.cookies.take().unwrap_or_default();
    let before = own.len();
    for cookie in cookies {
        // A cookie of no domain is not one a site set.
        if !cookie.domain.trim().trim_matches('.').is_empty()
            && crate::plugins::sources::cookie_goes_to(cookie, Some(&url))
            && path_matches(&cookie.path, url.path())
            && !own.iter().any(|existing| existing.name == cookie.name)
        {
            own.push(cookie.clone());
        }
    }
    let added = own.len() > before;
    request.cookies = (!own.is_empty()).then_some(own);
    let has_referer =
        (request.headers.iter().flatten()).any(|(name, _)| name.eq_ignore_ascii_case("referer"));
    if added && !has_referer {
        request.referer = page_site(page);
    }
}

/// Whether a cookie of `path` goes with a request of `request_path` (RFC 6265, 5.1.4):
/// the same path, or one under it.
fn path_matches(path: &str, request_path: &str) -> bool {
    let path = match path.trim() {
        "" => "/",
        path => path,
    };
    request_path == path
        || (request_path.starts_with(path)
            && (path.ends_with('/') || request_path[path.len()..].starts_with('/')))
}

/// A file's picture: a photo itself, else its cover (a video's), with the headers the
/// file needs.
fn file_picture(file: &GalleryDlFile) -> Option<RsRequest> {
    if file_kind(file) == RsFileType::Photo {
        return Some(file_link(file));
    }
    let headers = file.headers();
    Some(RsRequest {
        url: file.cover_url()?.to_string(),
        headers: (!headers.is_empty()).then_some(headers),
        ..Default::default()
    })
}

/// The file's link with the headers it needs; a video left to yt-dlp, its link (a
/// page, or the manifest's link). A video with a streaming manifest carries it
/// ([`GalleryDlFile::manifest`]) with the manifest's headers (over the file's of the
/// same name) and cookies (for the link's host): yt-dlp reads the manifest, never the
/// link when the manifest's data is there (the link is then only a name).
fn file_link(file: &GalleryDlFile) -> RsRequest {
    let link = file.ytdl_url().unwrap_or(&file.url).to_string();
    let mut headers = file.headers();
    let manifest = file.manifest();
    let mut cookies = vec![];
    if manifest.is_some() {
        for (name, value) in file.manifest_headers() {
            headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(&name));
            headers.push((name, value));
        }
        let host = reqwest::Url::parse(&link)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string));
        if let Some(host) = host {
            cookies = file
                .manifest_cookies()
                .into_iter()
                .map(|(name, value)| RsCookie {
                    domain: host.clone(),
                    path: "/".into(),
                    name,
                    value,
                    ..Default::default()
                })
                .collect();
        }
    }
    RsRequest {
        url: link,
        headers: (!headers.is_empty()).then_some(headers),
        cookies: (!cookies.is_empty()).then_some(cookies),
        manifest,
        ..Default::default()
    }
}

/// A name for each file, unique (`2_` and so on before a repeated one).
fn file_names(files: &[(&GalleryDlPost, &GalleryDlFile)]) -> Vec<String> {
    let mut names: Vec<String> = vec![];
    for (index, (_, file)) in files.iter().enumerate() {
        let name = file
            .filename()
            .or_else(|| filename_from_path(file.ytdl_url().unwrap_or(&file.url)))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("{}", index + 1));
        // Prefixed until unused: a prefixed name may itself be a file's name.
        let mut unique = name.clone();
        let mut prefix = index + 1;
        while names.contains(&unique) {
            unique = format!("{prefix}_{name}");
            prefix += 1;
        }
        names.push(unique);
    }
    names
}

fn file_mime(file: &GalleryDlFile) -> Option<String> {
    file.filename()
        .and_then(|name| get_mime_from_filename(&name))
        .or_else(|| file.ytdl_url().map(|_| "video/mp4".to_string()))
}

fn file_kind(file: &GalleryDlFile) -> RsFileType {
    match file_mime(file) {
        Some(mime) if mime.starts_with("image/") => RsFileType::Photo,
        Some(mime) if mime.starts_with("video/") => RsFileType::Video,
        _ if file.ytdl_url().is_some() => RsFileType::Video,
        _ => RsFileType::Other,
    }
}

// endregion: process

#[cfg(test)]
mod tests {
    use rs_plugin_common_interfaces::{lookup::RsLookupPerson, url::RsLink};
    use serde_json::json;

    use super::*;

    /// A host serving `/open` to anyone, `/guarded` only with the site's referer, and
    /// refusing `/closed` whatever the referer.
    async fn image_host() -> String {
        use axum::{Router, http::HeaderMap, http::StatusCode, routing::get};
        let router = Router::new()
            .route("/open", get(|| async { (StatusCode::OK, "image") }))
            .route(
                "/guarded",
                get(|headers: HeaderMap| async move {
                    let referer = headers.get("referer").and_then(|v| v.to_str().ok());
                    match referer {
                        Some("https://site.example/") => (StatusCode::OK, "image"),
                        _ => (StatusCode::FORBIDDEN, "no"),
                    }
                }),
            )
            .route("/closed", get(|| async { (StatusCode::FORBIDDEN, "no") }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        base
    }

    #[tokio::test]
    async fn a_file_refused_without_its_page_as_referer_gets_it() {
        let base = image_host().await;
        let page = "https://site.example/img/1";
        let read = |path: &str, thumbnail: Option<&str>| RsRequest {
            url: format!("{base}{path}"),
            status: RsRequestStatus::FinalPublic,
            thumbnail: thumbnail.map(|path| {
                Box::new(RsRequest {
                    url: format!("{base}{path}"),
                    ..Default::default()
                })
            }),
            ..Default::default()
        };

        // Refused without a referer, answered with the page's site: it gets it, and is
        // read through the server. Its thumbnail on the same host too.
        let mut guarded = read("/guarded", Some("/guarded?thumb"));
        add_needed_referer(&mut guarded, page).await;
        assert_eq!(guarded.referer.as_deref(), Some("https://site.example/"));
        assert_eq!(guarded.status, RsRequestStatus::FinalPrivate);
        let thumbnail = guarded.thumbnail.unwrap();
        assert_eq!(thumbnail.referer.as_deref(), Some("https://site.example/"));

        // Answered without one: left as it is, still a redirect; a thumbnail that
        // wants one gets it alone.
        let mut open = read("/open", Some("/guarded"));
        add_needed_referer(&mut open, page).await;
        assert_eq!(open.referer, None);
        assert_eq!(open.status, RsRequestStatus::FinalPublic);
        let thumbnail = open.thumbnail.unwrap();
        assert_eq!(thumbnail.referer.as_deref(), Some("https://site.example/"));

        // Refused with the referer too: nothing to gain, left as it is.
        let mut closed = read("/closed", None);
        add_needed_referer(&mut closed, page).await;
        assert_eq!(closed.referer, None);
        assert_eq!(closed.status, RsRequestStatus::FinalPublic);

        // A referer of its own is kept, the host not asked.
        let mut own = read("/guarded", None);
        own.referer = Some("https://other.example/".into());
        add_needed_referer(&mut own, page).await;
        assert_eq!(own.referer.as_deref(), Some("https://other.example/"));
        assert_eq!(own.status, RsRequestStatus::FinalPublic);

        // A choice of files is no file to read yet.
        let mut choice = read("/guarded", None);
        choice.status = RsRequestStatus::NeedFileSelection;
        add_needed_referer(&mut choice, page).await;
        assert_eq!(choice.referer, None);
    }

    fn file(name: &str, extension: &str) -> GalleryDlFile {
        GalleryDlFile {
            url: format!("https://cdn.example/{name}.{extension}?sig=1"),
            fields: json!({"filename": name, "extension": extension}),
        }
    }

    fn post(files: Vec<GalleryDlFile>) -> GalleryDlPost {
        GalleryDlPost {
            category: "bluesky".into(),
            fields: json!({
                "post_id": "3abc",
                "author": {"handle": "bsky.app"},
                "date": "2026-12-15 17:01:04",
                "text": "A first line\nmore text"
            }),
            files,
        }
    }

    #[test]
    fn a_post_is_its_link_to_process_later() {
        let request = post_request(&post(vec![file("a", "jpg"), file("b", "mp4")])).unwrap();
        assert_eq!(request.url, "https://bsky.app/profile/bsky.app/post/3abc");
        assert_eq!(request.origin_url.as_deref(), Some(request.url.as_str()));
        assert!(request.permanent);
        assert_eq!(request.status, RsRequestStatus::Unprocessed);
        assert_eq!(request.kind, Some(RsFileType::Album));
        assert_eq!(request.file_count, Some(2));
        assert_eq!(request.filename, None);
        assert_eq!(request.title.as_deref(), Some("A first line"));
        assert_eq!(request.created, Some(1_797_354_064_000));
        assert_eq!(
            request.thumbnail.unwrap().url,
            "https://cdn.example/a.jpg?sig=1"
        );

        let single = post_request(&post(vec![file("b", "mp4")])).unwrap();
        assert_eq!(single.kind, Some(RsFileType::Video));
        assert_eq!(single.filename.as_deref(), Some("b.mp4"));
        assert_eq!(single.mime.as_deref(), Some("video/mp4"));
        assert!(single.thumbnail.is_none());
        assert!(post_request(&post(vec![])).is_none());

        // Without a page: its first file only.
        let mut pageless = post(vec![file("a", "jpg"), file("b", "mp4")]);
        pageless.category = "unknown".into();
        pageless.fields = json!({});
        let request = post_request(&pageless).unwrap();
        assert_eq!(request.url, "https://cdn.example/a.jpg?sig=1");
        assert!(!request.permanent);
        assert_eq!(request.file_count, Some(1));
    }

    #[test]
    fn a_video_s_cover_is_its_thumbnail() {
        let video = GalleryDlFile {
            url: "ytdl:https://www.site.example/p/abc/1.mp4".into(),
            fields: json!({
                "filename": "1",
                "extension": "mp4",
                "display_url": "https://cdn.site.example/cover.jpg",
                "_http_headers": {"User-Agent": "Mozilla/5.0"}
            }),
        };
        let request = post_request(&post(vec![video.clone()])).unwrap();
        let thumbnail = request.thumbnail.unwrap();
        assert_eq!(thumbnail.url, "https://cdn.site.example/cover.jpg");
        assert_eq!(
            thumbnail.headers,
            Some(vec![("User-Agent".into(), "Mozilla/5.0".into())])
        );
        // A photo of the post comes first.
        let request = post_request(&post(vec![video.clone(), file("a", "jpg")])).unwrap();
        assert_eq!(
            request.thumbnail.unwrap().url,
            "https://cdn.example/a.jpg?sig=1"
        );
        // The video resolved: its cover too.
        let posts = vec![post(vec![video])];
        let resolved = resolve(RsRequest::default(), &posts, &[]).unwrap();
        assert_eq!(
            resolved.thumbnail.unwrap().url,
            "https://cdn.site.example/cover.jpg"
        );
    }

    #[test]
    fn several_files_ask_which_one() {
        let posts = vec![post(vec![file("a", "jpg"), file("b", "mp4")])];
        let request = RsRequest {
            url: "https://bsky.app/profile/bsky.app/post/3abc".into(),
            permanent: true,
            ..Default::default()
        };
        let choice = resolve(request.clone(), &posts, &[]).unwrap();
        assert_eq!(choice.status, RsRequestStatus::NeedFileSelection);
        let names: Vec<_> = choice.files.unwrap().into_iter().map(|f| f.name).collect();
        assert_eq!(names, ["a.jpg", "b.mp4"]);

        let chosen = resolve(
            RsRequest {
                selected_file: Some("b.mp4".into()),
                ..request.clone()
            },
            &posts,
            &[],
        )
        .unwrap();
        assert_eq!(chosen.url, "https://cdn.example/b.mp4?sig=1");
        assert_eq!(chosen.status, RsRequestStatus::FinalPublic);
        assert!(!chosen.permanent);
        assert_eq!(chosen.kind, Some(RsFileType::Video));
        assert_eq!(
            chosen.origin_url.as_deref(),
            Some("https://bsky.app/profile/bsky.app/post/3abc")
        );
        assert!(
            resolve(
                RsRequest {
                    selected_file: Some("c.jpg".into()),
                    ..request
                },
                &posts,
                &[]
            )
            .is_none()
        );
    }

    #[test]
    fn file_names_stay_unique_and_the_page_size_is_dropped() {
        let posts = vec![post(vec![
            file("3_a", "jpg"),
            file("a", "jpg"),
            file("a", "jpg"),
        ])];
        let request = RsRequest {
            size: Some(1234),
            ..Default::default()
        };
        let choice = resolve(request.clone(), &posts, &[]).unwrap();
        let names: Vec<_> = choice.files.unwrap().into_iter().map(|f| f.name).collect();
        assert_eq!(names, ["3_a.jpg", "a.jpg", "4_a.jpg"]);

        let chosen = resolve(
            RsRequest {
                selected_file: Some("4_a.jpg".into()),
                ..request
            },
            &posts,
            &[],
        )
        .unwrap();
        assert_eq!(chosen.filename.as_deref(), Some("4_a.jpg"));
        assert_eq!(chosen.size, None);
    }

    #[test]
    fn a_files_size_the_site_gives_is_listed_and_kept() {
        let sized = |size: serde_json::Value, name: &str| GalleryDlFile {
            url: format!("https://cdn.example/{name}.mp4"),
            fields: json!({"filename": name, "extension": "mp4", "size": size}),
        };
        let mut texted = file("c", "mp4");
        texted.fields["filesize"] = json!("2048");
        let posts = vec![post(vec![
            sized(json!(1514635173u64), "a"),
            sized(json!("large"), "b"),
            texted,
        ])];
        let request = RsRequest {
            size: Some(1234),
            ..Default::default()
        };
        let choice = resolve(request.clone(), &posts, &[]).unwrap();
        let sizes: Vec<_> = choice.files.unwrap().into_iter().map(|f| f.size).collect();
        assert_eq!(sizes, [1514635173, 0, 2048]);

        let chosen = |name: &str| {
            let request = RsRequest {
                selected_file: Some(name.into()),
                ..request.clone()
            };
            resolve(request, &posts, &[]).unwrap().size
        };
        assert_eq!(chosen("a.mp4"), Some(1514635173));
        assert_eq!(chosen("b.mp4"), None);
    }

    #[test]
    fn a_resolved_file_drops_the_page_request() {
        let page = RsRequest {
            url: "https://site.example/p/1".into(),
            referer: Some("https://site.example/".into()),
            cookies: Some(vec![]),
            headers: Some(vec![("Cookie".into(), "a=b".into())]),
            ..Default::default()
        };
        let read = resolve(page, &[post(vec![file("a", "jpg")])], &[]).unwrap();
        assert_eq!(read.url, "https://cdn.example/a.jpg?sig=1");
        assert_eq!(read.referer, None);
        assert_eq!(read.cookies, None);
        assert_eq!(read.headers, None);
        assert_eq!(read.status, RsRequestStatus::FinalPublic);
    }

    #[test]
    fn a_post_without_a_link_keeps_its_file_headers() {
        let mut first = file("a", "jpg");
        first.fields["_http_headers"] = json!({"Referer": "https://site.example/"});
        let request = post_request(&GalleryDlPost {
            category: "site".into(),
            fields: json!({}),
            files: vec![first],
        })
        .unwrap();
        assert_eq!(request.url, "https://cdn.example/a.jpg?sig=1");
        assert!(!request.permanent);
        assert_eq!(
            request.headers.unwrap(),
            [("Referer".to_string(), "https://site.example/".to_string())]
        );
    }

    #[test]
    fn page_keys_never_overflow() {
        assert_eq!(page_range(None), (1, 12));
        assert_eq!(page_range(Some("13")), (13, 24));
        assert_eq!(page_range(Some("0")), (1, 12));
        assert_eq!(page_range(Some("x")), (1, 12));
        assert_eq!(page_range(Some(&usize::MAX.to_string())), (1, 12));
        assert_eq!(page_range(Some("99999999999999999999999")), (1, 12));
    }

    /// `count` posts listed, the first ones with a file, each made a day before the
    /// one before from `day`.
    fn listed(name: &str, day: usize, posts: usize, count: usize) -> Arc<GalleryDlOutput> {
        let posts = (0..posts).map(|ix| GalleryDlPost {
            fields: json!({
                "post_id": format!("{name}{ix}"),
                "author": {"handle": "bsky.app"},
                "date": format!("2026-12-{:02} 12:00:00", day - ix),
            }),
            ..post(vec![file("a", "jpg")])
        });
        Arc::new(GalleryDlOutput {
            posts: posts.collect(),
            listed: count,
            ..Default::default()
        })
    }

    fn post_ids(requests: &[RsRequest]) -> Vec<&str> {
        (requests.iter())
            .map(|request| request.url.rsplit('/').next().unwrap())
            .collect()
    }

    #[test]
    fn the_posts_of_several_accounts_are_one_list_newest_first() {
        let (a, b) = (listed("a", 20, 2, 2), listed("b", 25, 1, 1));
        let both = posts_of([a.as_ref(), b.as_ref(), a.as_ref()].into_iter());
        assert_eq!(post_ids(&both), ["b0", "a0", "a1"]);
        // Of one account, the site's order.
        let mut pinned = (*a).clone();
        pinned.posts.reverse();
        let one = posts_of([&pinned].into_iter());
        assert_eq!(post_ids(&one), ["a1", "a0"]);
    }

    #[test]
    fn the_next_page_is_of_the_accounts_that_have_more() {
        let (full, over) = (listed("a", 20, 1, 12), listed("b", 20, 1, 3));
        let links = ["a", "b", "c"].map(|id| format!("https://bsky.app/profile/{id}"));
        let ids = links.each_ref().map(|link| account_id(link));
        let key = |outputs: &[&Arc<GalleryDlOutput>]| {
            let outputs: Vec<_> = (outputs.iter().enumerate())
                .map(|(account, output)| (account, Arc::clone(output)))
                .collect();
            next_page_key((1, 12), &outputs, &links[..outputs.len()])
        };
        let of_b = format!("13:{}", ids[1]);
        assert_eq!(key(&[&full]).as_deref(), Some("13"));
        assert_eq!(key(&[&full, &full]).as_deref(), Some("13"));
        assert_eq!(key(&[&over, &full]), Some(of_b.clone()));
        assert_eq!(key(&[&over, &over]), None);

        let [a, b, c] = links;
        let two = [a.clone(), b.clone()];
        assert_eq!(page_of(None, &two), ((1, 12), vec![0, 1]));
        assert_eq!(page_of(Some("13"), &two), ((13, 24), vec![0, 1]));
        assert_eq!(page_of(Some(&of_b), &two), ((13, 24), vec![1]));
        let two_ids = format!(" 13:{}, {} ", ids[0], ids[2]);
        let all = [a.clone(), b.clone(), c.clone()];
        assert_eq!(page_of(Some(&two_ids), &all), ((13, 24), vec![0, 2]));
        // Her links changed since: the same account, or none.
        assert_eq!(page_of(Some(&of_b), &[b, c.clone(), a.clone()]).1, [0]);
        assert!(page_of(Some(&of_b), &[a, c]).1.is_empty());
        // No such page: the first one, of every account.
        let wrong = format!("x:{}", ids[1]);
        assert_eq!(page_of(Some(&wrong), &two), ((1, 12), vec![0, 1]));
    }

    #[tokio::test]
    async fn an_account_that_fails_leaves_the_others_but_for_a_refusal() {
        /// What is read, and the accounts asked.
        async fn read(
            answers: Vec<Result<Arc<GalleryDlOutput>, i32>>,
        ) -> (Result<usize, i32>, Vec<usize>) {
            let mut asked = vec![];
            let accounts: Vec<usize> = (0..answers.len()).collect();
            let (outputs, _) = read_accounts(&accounts, |account| {
                asked.push(account);
                let output =
                    (answers[account].clone()).map_err(|code| (extism::Error::msg("failed"), code));
                std::future::ready((output, Instant::now()))
            })
            .await;
            let outputs = outputs.map(|outputs| outputs.len());
            (outputs.map_err(|(_, code)| code), asked)
        }
        let (some, none) = (listed("b", 20, 1, 1), listed("b", 20, 0, 0));
        let both = vec![0, 1];
        let answers = vec![Err(404), Ok(some.clone())];
        assert_eq!(read(answers).await, (Ok(1), both.clone()));
        let answers = vec![Err(404), Ok(none)];
        assert_eq!(read(answers).await, (Err(404), both.clone()));
        // A 404 is kept as nothing found: never in place of another failure.
        for answers in [vec![Err(500), Err(404)], vec![Err(404), Err(500)]] {
            assert_eq!(read(answers).await, (Err(500), both.clone()));
        }
        for code in [401, 428, 429, 504] {
            let answers = vec![Err(code), Ok(some.clone())];
            assert_eq!(read(answers).await, (Err(code), vec![0]));
            // Met after a post: no other account is asked.
            let mut cut = (*some).clone();
            cut.stopped = Some(GalleryDlError::new(code, "stop"));
            let cut = Arc::new(cut);
            let answers = vec![Ok(cut.clone()), Ok(some.clone())];
            assert_eq!(read(answers).await, (Err(code), vec![0]));
            let answers = vec![Ok(some.clone()), Ok(cut)];
            assert_eq!(read(answers).await, (Ok(2), both.clone()));
        }
    }

    #[test]
    fn a_file_gets_the_cookies_the_site_set_for_its_host() {
        let cookie = |domain: &str, name: &str| RsCookie {
            domain: domain.into(),
            path: "/".into(),
            name: name.into(),
            value: "v".into(),
            ..Default::default()
        };
        let cookies = [
            cookie(".files.example", "accountToken"),
            cookie("other.example", "elsewhere"),
            cookie("store1.files.example", "store"),
        ];
        let page = RsRequest {
            url: "https://files.example/d/abc".into(),
            ..Default::default()
        };
        let mut clip = file("clip", "mp4");
        clip.url = "https://store1.files.example/download/clip.mp4".into();
        let read = resolve(page.clone(), &[post(vec![clip.clone()])], &cookies).unwrap();
        let names: Vec<_> = (read.cookies.iter().flatten())
            .map(|cookie| cookie.name.as_str())
            .collect();
        assert_eq!(names, ["accountToken", "store"]);
        assert_eq!(read.referer.as_deref(), Some("https://files.example/"));
        assert_eq!(read.status, RsRequestStatus::FinalPrivate);

        // A referer of its own stays; no cookie of its host, nothing added.
        clip.fields["_http_headers"] = serde_json::json!({"Referer": "https://r.example/"});
        let read = resolve(page.clone(), &[post(vec![clip])], &cookies).unwrap();
        assert_eq!(read.referer, None);
        let read = resolve(page.clone(), &[post(vec![file("a", "jpg")])], &cookies).unwrap();
        assert_eq!((read.cookies, read.referer), (None, None));
        assert_eq!(read.status, RsRequestStatus::FinalPublic);

        // A photo's picture, itself, gets them too; a secure one only over https.
        let secure = RsCookie {
            secure: true,
            ..cookie(".files.example", "secure")
        };
        let cookies = [cookie(".files.example", "accountToken"), secure];
        let mut photo = file("photo", "jpg");
        photo.url = "http://store1.files.example/photo.jpg".into();
        let read = resolve(page, &[post(vec![photo])], &cookies).unwrap();
        let thumbnail = read.thumbnail.unwrap();
        for request in [&read.cookies, &thumbnail.cookies] {
            let names: Vec<_> = (request.iter().flatten())
                .map(|cookie| cookie.name.as_str())
                .collect();
            assert_eq!(names, ["accountToken"]);
        }
        assert_eq!(thumbnail.referer.as_deref(), Some("https://files.example/"));

        // Only one of its path: another path's cookie of the same name doesn't hide it.
        let api = RsCookie {
            path: "/api".into(),
            ..cookie(".files.example", "token")
        };
        let download = RsCookie {
            value: "download".into(),
            path: "/download".into(),
            ..cookie(".files.example", "token")
        };
        let mut clip = file("clip", "mp4");
        clip.url = "https://store1.files.example/download/clip.mp4".into();
        let page = RsRequest {
            url: "https://files.example/d/abc".into(),
            ..Default::default()
        };
        let read = resolve(page, &[post(vec![clip])], &[api, download]).unwrap();
        let cookies = read.cookies.unwrap();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].value, "download");
        assert!(path_matches("/download/", "/download/clip.mp4"));
        assert!(!path_matches("/down", "/download/clip.mp4"));
    }

    #[test]
    fn a_file_needing_headers_or_yt_dlp_is_read_by_the_server() {
        let mut with_headers = file("a", "jpg");
        with_headers.fields["_http_headers"] = json!({"Referer": "https://site.example/"});
        let read = resolve(RsRequest::default(), &[post(vec![with_headers])], &[]).unwrap();
        assert_eq!(read.status, RsRequestStatus::FinalPrivate);
        assert_eq!(
            read.headers.unwrap(),
            [("Referer".to_string(), "https://site.example/".to_string())]
        );

        let video = GalleryDlFile {
            url: "ytdl:https://video.example/watch/1".into(),
            fields: json!({"filename": "1", "extension": "mp4"}),
        };
        let read = resolve(RsRequest::default(), &[post(vec![video])], &[]).unwrap();
        assert_eq!(read.url, "https://video.example/watch/1");
        assert_eq!(read.status, RsRequestStatus::FinalPrivate);
        assert_eq!(read.manifest, None);
    }

    #[test]
    fn a_video_with_a_manifest_carries_it_with_its_headers_and_cookies() {
        use rs_plugin_common_interfaces::request::{RsManifestKind, RsRequestManifest};
        // Its data: the link is only a name, the fallback the plain file.
        let video = GalleryDlFile {
            url: "ytdl:https://www.site.example/p/abc/1.mp4".into(),
            fields: json!({
                "filename": "abc", "extension": "mp4",
                "_ytdl_manifest": "dash",
                "_ytdl_manifest_data": "<MPD/>",
                "_fallback": ["https://cdn.site.example/720.mp4"],
                "_http_headers": {"User-Agent": "Mozilla/5.0"}
            }),
        };
        let page = RsRequest {
            url: "https://www.site.example/p/abc/".into(),
            cookies: Some(vec![RsCookie {
                name: "session".into(),
                ..Default::default()
            }]),
            // A client's manifest never stays.
            manifest: Some(RsRequestManifest {
                kind: RsManifestKind::Hls,
                data: Some("#EXTM3U".into()),
                fallback: None,
            }),
            ..Default::default()
        };
        let read = resolve(page.clone(), &[post(vec![video])], &[]).unwrap();
        assert_eq!(read.url, "https://www.site.example/p/abc/1.mp4");
        assert_eq!(read.status, RsRequestStatus::FinalPrivate);
        assert_eq!(read.filename.as_deref(), Some("abc.mp4"));
        assert_eq!(read.kind, Some(RsFileType::Video));
        assert_eq!(
            read.manifest,
            Some(RsRequestManifest {
                kind: RsManifestKind::Dash,
                data: Some("<MPD/>".into()),
                fallback: Some("https://cdn.site.example/720.mp4".into()),
            })
        );
        assert_eq!(
            read.headers.as_deref(),
            Some(&[("User-Agent".to_string(), "Mozilla/5.0".to_string())][..])
        );
        // The page's cookies don't go with the file.
        assert_eq!(read.cookies, None);
        let fallback = read.manifest_fallback().unwrap();
        assert_eq!(fallback.url, "https://cdn.site.example/720.mp4");
        assert_eq!(fallback.headers, read.headers);

        // Its link only: the manifest's headers over the file's, its cookies for the
        // link's host.
        let video = GalleryDlFile {
            url: "ytdl:https://cdn.site.example/v/master.m3u8".into(),
            fields: json!({
                "filename": "v", "extension": "mp4",
                "_ytdl_manifest": "hls",
                "_http_headers": {"referer": "https://other.example/", "Accept": "*/*"},
                "_ytdl_manifest_headers": {"Referer": "https://site.example/"},
                "_ytdl_manifest_cookies": {"Signature": "s"}
            }),
        };
        let read = resolve(page, &[post(vec![video])], &[]).unwrap();
        assert_eq!(read.url, "https://cdn.site.example/v/master.m3u8");
        let manifest = read.manifest.unwrap();
        assert_eq!(manifest.kind, RsManifestKind::Hls);
        assert_eq!((manifest.data, manifest.fallback), (None, None));
        assert_eq!(
            read.headers.unwrap(),
            [
                ("Accept".to_string(), "*/*".to_string()),
                ("Referer".to_string(), "https://site.example/".to_string())
            ]
        );
        let cookies = read.cookies.unwrap();
        assert_eq!(cookies.len(), 1);
        assert_eq!(
            (cookies[0].domain.as_str(), cookies[0].name.as_str()),
            ("cdn.site.example", "Signature")
        );
    }

    fn bluesky() -> GalleryDlSite {
        GalleryDlSite {
            category: "bluesky".into(),
            name: "Bluesky".into(),
            domains: vec!["https://bsky.app/".into()],
            login: GalleryDlLogin::Login,
            ..Default::default()
        }
    }

    #[test]
    fn the_domains_of_a_site_as_a_plugin_declares_them() {
        let site = GalleryDlSite {
            domains: vec![
                "https://www.a.example/".into(),
                "https://a.example/".into(),
                "https://b.example/novel/".into(),
                "not a link".into(),
            ],
            ..bluesky()
        };
        assert_eq!(page_domains(&site), ["a.example", "b.example/novel"]);
    }

    #[test]
    fn the_sites_no_plugin_reads_are_listed_when_they_need_no_account() {
        let site = |category: &str, domains: &[&str], login| GalleryDlSite {
            category: category.into(),
            name: category.to_uppercase(),
            domains: domains.iter().map(|domain| domain.to_string()).collect(),
            login,
            ..Default::default()
        };
        let none = GalleryDlLogin::None;
        let sites = [
            site("open", &["https://www.open.example/"], none),
            site(
                "account",
                &["https://account.example/"],
                GalleryDlLogin::Cookies,
            ),
            site("added", &["https://added.example/"], none),
            site("both", &["https://b.example/", "https://c.example/"], none),
            site("nowhere", &[], none),
        ];
        let plugins = [PagePlugin {
            id: "p1".into(),
            name: "Added".into(),
            domains: vec!["added.example".into(), "b.example".into()],
        }];
        let listed = unclaimed_sites(&sites, &plugins);
        let open = PagePlugin {
            id: "gallery-dl:open".into(),
            name: "OPEN (gallery-dl)".into(),
            domains: vec!["open.example".into()],
        };
        assert_eq!(listed[0], open);
        // Only the domain the plugin reads is left to it.
        assert_eq!(listed[1].domains, ["c.example"]);
        assert_eq!(listed.len(), 2);
    }

    #[test]
    fn a_profile_on_x_that_lists_nothing_is_read_from_all_its_posts() {
        let twitter = GalleryDlSite {
            category: "twitter".into(),
            domains: vec!["https://x.com/".into()],
            ..Default::default()
        };
        let all = |url| all_posts_url(&twitter, url);
        assert_eq!(
            all("https://x.com/someone").as_deref(),
            Some("https://x.com/someone/tweets")
        );
        assert_eq!(
            all("https://twitter.com/Someone/").as_deref(),
            Some("https://twitter.com/Someone/tweets")
        );
        assert_eq!(all("https://x.com/someone/status/1"), None);
        assert_eq!(all("https://x.com/"), None);
        assert_eq!(all_posts_url(&bluesky(), "https://bsky.app/profile"), None);
    }

    fn stopped_output(code: i32) -> GalleryDlOutput {
        GalleryDlOutput {
            posts: vec![GalleryDlPost::default()],
            stopped: Some(GalleryDlError::new(code, "https://a.example/user/1")),
            ..Default::default()
        }
    }

    #[test]
    fn a_run_stopped_by_a_blocker_answers_it_not_its_partial_posts() {
        for code in [401, 428] {
            let error = stopped_by_blocker(Ok(stopped_output(code))).unwrap_err();
            assert_eq!(error.code, code);
            assert_eq!(error.message, "https://a.example/user/1");
        }
        // A rate limit or the time limit keeps what was read.
        for code in [429, 504] {
            assert_eq!(
                stopped_by_blocker(Ok(stopped_output(code)))
                    .unwrap()
                    .posts
                    .len(),
                1
            );
        }
        assert!(stopped_by_blocker(Ok(GalleryDlOutput::default())).is_ok());
    }

    #[tokio::test]
    async fn a_run_stopped_by_a_blocker_is_never_kept() {
        // As `run_once` answers a run: once solved, the same run (same key) runs again.
        let runs: SharedRuns<String, RunOutput, RunError> = SharedRuns::new(RUN_KEEP, RUNS_KEPT);
        let run = |code: i32| {
            runs.run("key".to_string(), move || async move {
                let started = Instant::now();
                stopped_by_blocker(Ok(stopped_output(code)))
                    .map(|output| (Arc::new(output), started))
                    .map_err(|error| RunError::new(error, started))
            })
        };
        for code in [401, 428] {
            let error = run(code).await.unwrap_err().call_error();
            assert_eq!(error.1, code);
            assert!(super::super::plugin_ran(&error));
        }
        // A run stopped otherwise is kept, its posts answer the next call.
        assert_eq!(run(429).await.unwrap().0.posts.len(), 1);
        assert_eq!(run(401).await.unwrap().0.posts.len(), 1);
    }

    #[test]
    fn a_gate_s_answer_says_gallery_dl_did_not_run() {
        let refused = (answered_at_once("sign in again".into()), 401);
        let error = RunError::at_once(refused, Instant::now()).call_error();
        assert_eq!(error.1, 401);
        assert_eq!(error.0.to_string(), "sign in again");
        assert!(!super::super::plugin_ran(&error));
        let ran = RunError::new(GalleryDlError::new(401, "refused"), Instant::now());
        assert!(super::super::plugin_ran(&ran.call_error()));
    }

    #[tokio::test]
    async fn a_link_waiting_for_its_check_is_never_run() {
        let site = GalleryDlSite {
            category: "checked".into(),
            name: "Checked".into(),
            domains: vec!["https://gallery-waiting.example/".into()],
            login: GalleryDlLogin::Login,
            ..Default::default()
        };
        Blockers::server().open(
            verify_need("https://gallery-waiting.example/check").unwrap(),
            Blockers::server().seen(),
        );
        let input = serde_json::to_vec(&RsRequestPluginRequest {
            request: RsRequest::from_url("https://gallery-waiting.example/p/1"),
            credential: None,
            params: None,
        })
        .unwrap();
        let started = Instant::now();
        let (result, _) = call(&site, "process", &input, None, None, "Checked").await;
        let (error, code) = result.unwrap_err();
        assert_eq!(code, CHECK_REQUIRED);
        assert_eq!(error.to_string(), "https://gallery-waiting.example/check");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn calls_without_a_run() {
        let site = bluesky();
        // A function gallery-dl plugins don't have.
        let (result, _) = call(&site, "lookup_metadata", b"{}", None, None, "Bluesky").await;
        assert_eq!(result.unwrap_err().1, 404);
        // A link of another site: no run.
        let input = serde_json::to_vec(&RsRequestPluginRequest {
            request: RsRequest::from_url("https://x.com/someone/status/1"),
            credential: None,
            params: None,
        })
        .unwrap();
        let (result, _) = call(&site, "process", &input, None, None, "Bluesky").await;
        assert_eq!(result.unwrap_err().1, 404);
        // A person without a Bluesky link.
        let input = serde_json::to_vec(&RsLookupWrapper {
            query: RsLookupQuery::Person(RsLookupPerson {
                socials: Some(vec![RsLink {
                    platform: "instagram".into(),
                    id: "someone".into(),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            credential: None,
            params: None,
        })
        .unwrap();
        let (result, _) = call(&site, "lookup", &input, None, None, "Bluesky").await;
        let answer: serde_json::Value = serde_json::from_slice(&result.unwrap()).unwrap();
        assert_eq!(answer["result"], json!("notApplicable"));
    }

    #[tokio::test]
    async fn a_refused_credential_is_never_sent() {
        use crate::{
            domain::{
                credential::Credential,
                plugin::{LoadedPlugin, PluginRuntime},
            },
            plugins::credentials::{CredentialRefusals, fingerprint},
        };
        use std::sync::Arc;

        let credential = Credential {
            id: "c".into(),
            name: "c".into(),
            source: "plugin".into(),
            kind: CredentialType::Password,
            login: Some("me".into()),
            password: Some("secret".into()),
            settings: serde_json::Value::Null,
            user_ref: None,
            refresh_token: None,
            expires: None,
            refused: None,
            refused_reason: None,
        };
        let refusals = Arc::new(CredentialRefusals::default());
        refusals.set_refused("c", fingerprint(&credential));
        let site = bluesky();
        let plugin = LoadedPlugin {
            filename: plugin_path("bluesky"),
            path: plugin_path("bluesky").into(),
            infos: plugin_infos(&site),
            runtime: PluginRuntime::GalleryDl(Arc::new(site)),
            credential: None,
            blockers: None,
        }
        .with_credential(&refusals, Some(&credential));
        let request = RsRequestPluginRequest {
            request: RsRequest::from_url("https://bsky.app/profile/bsky.app/post/3abc"),
            credential: Some(credential.into()),
            params: None,
        };
        let (error, code) = plugin
            .call_get_error_code::<extism::convert::Json<RsRequestPluginRequest>, extism::convert::Json<RsRequest>>(
                "process",
                extism::convert::Json(request),
            )
            .await
            .unwrap_err();
        assert_eq!(code, 401);
        assert!(error.to_string().starts_with("sign in again"));
    }

    #[test]
    fn a_run_is_shared_only_with_the_same_link_posts_and_credential() {
        let site = bluesky();
        let call = |url: &str, posts| GalleryDlRun {
            url: url.into(),
            posts,
            ..Default::default()
        };
        let post = "https://bsky.app/profile/bsky.app/post/3abc";
        let credential = |password: &str| PluginCredential {
            kind: CredentialType::Password,
            login: Some("me".into()),
            password: Some(password.into()),
            ..Default::default()
        };
        let key = run_key(&site, &call(post, None), Some(&credential("a")), None, None);
        assert_eq!(
            key,
            run_key(&site, &call(post, None), Some(&credential("a")), None, None)
        );
        // Its value is not in the key.
        assert!(!key.contains("me"));
        for other in [
            run_key(&site, &call(post, None), Some(&credential("b")), None, None),
            run_key(&site, &call(post, None), None, None, None),
            run_key(
                &site,
                &call(post, Some((1, 12))),
                Some(&credential("a")),
                None,
                None,
            ),
            run_key(
                &site,
                &call("https://bsky.app/profile/bsky.app/post/3abd", None),
                Some(&credential("a")),
                None,
                None,
            ),
            run_key(
                &GalleryDlSite {
                    category: "other".into(),
                    ..bluesky()
                },
                &call(post, None),
                Some(&credential("a")),
                None,
                None,
            ),
            run_key(
                &site,
                &call(post, None),
                Some(&credential("a")),
                None,
                Some(&SiteSession {
                    domain: "a.example".into(),
                    user_agent: "Browser/1".into(),
                    ..Default::default()
                }),
            ),
        ] {
            assert_ne!(key, other);
        }
    }

    #[test]
    fn infos_follow_the_site_credential() {
        let mut site = bluesky();
        let infos = plugin_infos(&site);
        assert_eq!(infos.name, "Bluesky (gallery-dl)");
        assert_eq!(
            infos.capabilities,
            [PluginType::Lookup, PluginType::Request]
        );
        assert_eq!(infos.credential_kind, Some(CredentialType::Password));
        site.login = GalleryDlLogin::Cookies;
        assert_eq!(
            plugin_infos(&site).credential_kind,
            Some(CredentialType::Cookies {
                url: "https://bsky.app/".into()
            })
        );
        site.login = GalleryDlLogin::OAuth;
        assert_eq!(plugin_infos(&site).credential_kind, None);
        assert_eq!(path_category(&plugin_path("bluesky")), Some("bluesky"));
    }

    /// Two public Bluesky accounts of a person, two pages: `cargo test -- --ignored
    /// live`.
    #[tokio::test]
    #[ignore]
    async fn live_two_accounts_of_a_person() {
        let site = bluesky();
        let accounts = ["bsky.app", "atproto.com"];
        let page = async |page_key: Option<String>| {
            let socials = accounts.map(|id| RsLink {
                platform: "bluesky".into(),
                id: format!("https://bsky.app/profile/{id}"),
                ..Default::default()
            });
            let input = RsLookupWrapper {
                query: RsLookupQuery::Person(RsLookupPerson {
                    socials: Some(socials.into()),
                    page_key,
                    ..Default::default()
                }),
                credential: None,
                params: None,
            };
            let (answer, _) = lookup(&site, input, None, None, "Bluesky").await;
            let answer = answer.unwrap();
            let RsLookupSourceResult::Requests(posts) = answer.result else {
                panic!("no post");
            };
            println!(
                "{} posts, next page {:?}",
                posts.len(),
                answer.next_page_key
            );
            assert!(posts.is_sorted_by_key(|post| Reverse(post.created)));
            for id in accounts {
                let of_account = |post: &&RsRequest| post.url.contains(&format!("/profile/{id}/"));
                println!("{id}: {}", posts.iter().filter(of_account).count());
            }
            (posts, answer.next_page_key)
        };
        let (posts, next) = page(None).await;
        for id in accounts {
            let profile = format!("/profile/{id}/");
            assert!(posts.iter().any(|post| post.url.contains(&profile)), "{id}");
        }
        page(Some(next.expect("a second page"))).await;
    }

    /// Live runs on a public video of Twitter and of TikTok: one file, with its cover.
    #[tokio::test]
    #[ignore]
    async fn live_video_covers() {
        for (category, url) in [
            ("twitter", "https://x.com/SpaceX/status/1732824684683784516"),
            (
                "tiktok",
                "https://www.tiktok.com/@tiktok/video/7106594312292453675",
            ),
        ] {
            let turn = run::site_turn(category, RUN_TIMEOUT).await.unwrap();
            let call = GalleryDlRun {
                url: url.into(),
                ..Default::default()
            };
            let output = run::run(&turn, &call).await.unwrap();
            let request = post_request(&output.posts[0]).unwrap();
            assert_eq!(request.kind, Some(RsFileType::Video), "{category}");
            let cover = reqwest::get(request.thumbnail.expect("a cover").url).await;
            let cover = cover.unwrap().error_for_status().unwrap();
            let mime = cover.headers()["content-type"].to_str().unwrap();
            assert!(mime.starts_with("image/"), "{category}: {mime}");
        }
    }

    /// Live runs on a public TikTok profile, two pages of its posts, with their links.
    /// A file that opens only with the cookies and referer of its page, its run keeping
    /// them: a TikTok video, else `GALLERY_DL_COOKIES_LINK` of the site
    /// `GALLERY_DL_COOKIES_SITE` (a category).
    #[tokio::test]
    #[ignore]
    async fn live_file_with_the_cookies_of_its_run() {
        let url = std::env::var("GALLERY_DL_COOKIES_LINK")
            .unwrap_or("https://www.tiktok.com/@tiktok/video/7106594312292453675".into());
        let category = std::env::var("GALLERY_DL_COOKIES_SITE").unwrap_or("tiktok".into());
        let turn = run::site_turn(&category, RUN_TIMEOUT).await.unwrap();
        let call = GalleryDlRun {
            url: url.clone(),
            keep_cookies: true,
            ..Default::default()
        };
        let output = run::run(&turn, &call).await.unwrap();
        assert!(!output.cookies.is_empty(), "the run kept no cookie");
        let request = RsRequest {
            url,
            ..Default::default()
        };
        let read = resolve(request, &output.posts, &output.cookies).unwrap();
        let cookies = read.cookies.clone().expect("cookies for the file");
        let header = (cookies.iter())
            .map(|cookie| format!("{}={}", cookie.name, cookie.value))
            .collect::<Vec<_>>()
            .join("; ");
        let mut file = reqwest::Client::new()
            .get(&read.url)
            .header("Cookie", header)
            .header("Range", "bytes=0-1023");
        if let Some(referer) = &read.referer {
            file = file.header("Referer", referer);
        }
        for (name, value) in read.headers.iter().flatten() {
            file = file.header(name, value);
        }
        let answer = file.send().await.unwrap().error_for_status().unwrap();
        let mime = answer
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(!mime.starts_with("text/html"), "{mime}");
    }

    #[tokio::test]
    #[ignore]
    async fn live_tiktok_profile() {
        let turn = run::site_turn("tiktok", RUN_TIMEOUT).await.unwrap();
        let mut links = std::collections::HashSet::new();
        for posts in [(1, 3), (4, 6)] {
            let call = GalleryDlRun {
                url: "https://www.tiktok.com/@tiktok".into(),
                posts: Some(posts),
                ..Default::default()
            };
            let output = run::run(&turn, &call).await.unwrap();
            assert_eq!(output.listed, 3);
            for post in &output.posts {
                let request = post_request(post).unwrap();
                assert!(request.permanent && request.thumbnail.is_some());
                assert!(
                    request
                        .url
                        .starts_with("https://www.tiktok.com/@tiktok/video/")
                );
                links.insert(request.url);
            }
        }
        assert_eq!(links.len(), 6);
    }

    /// A live run on public Bluesky (a few requests): `cargo test -- --ignored live`.
    #[tokio::test]
    #[ignore]
    async fn live_bluesky_profile() {
        let site = bluesky();
        let turn = run::site_turn("bluesky", RUN_TIMEOUT).await.unwrap();
        let output = run::run(
            &turn,
            &GalleryDlRun {
                url: sites::profile_url(
                    &GalleryDlSite {
                        capabilities: vec![
                            rs_plugin_common_interfaces::domain::gallery_dl::GalleryDlCapability {
                                label: "User Profiles".into(),
                                example: "https://bsky.app/profile/HANDLE".into(),
                            },
                        ],
                        ..site
                    },
                    "bsky.app",
                )
                .unwrap(),
                posts: Some((1, 3)),
                // An option: the run's config file, deleted after it.
                options: vec![("videos".into(), "true".into())],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(!output.posts.is_empty());
        let runs = crate::server::get_server_folder_path_array(vec!["gallery-dl", "runs"])
            .await
            .unwrap();
        assert_eq!(std::fs::read_dir(runs).unwrap().count(), 0);
        let request = post_request(&output.posts[0]).unwrap();
        assert!(
            request
                .url
                .starts_with("https://bsky.app/profile/bsky.app/post/")
        );
        drop(turn);

        // The post's link, processed: its file or the choice of its files.
        let (processed, _) = process(&bluesky(), request, None, None, None, "Bluesky").await;
        let processed = processed.unwrap();
        assert!(matches!(
            processed.status,
            RsRequestStatus::FinalPublic
                | RsRequestStatus::FinalPrivate
                | RsRequestStatus::NeedFileSelection
        ));
    }
}
