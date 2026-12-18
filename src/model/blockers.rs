//! Blockers: what only a person can do before some of the server's work can go on, an
//! anti-bot check on a site ([`BlockerNeed::Verify`]) or a sign-in for a plugin
//! ([`BlockerNeed::SignIn`]), with the work waiting on it. See `docs/PLUGINS.md`
//! "Blockers" and `docs/SSE.md` "Blockers".
//!
//! One signal says work met one: an error carrying its need ([`Error::Blocked`]), or a
//! request waiting for a person to pass a check ([`blocker_need`] reads both). It comes
//! from few places: request processing answering `requireUser` + `verify` (or a request
//! plugin claiming the link answering 401), a plugin call answering 401 (a sign-in) or
//! 428 (a check, its URL as message, gallery-dl's challenge pages too), and the reads and
//! calls stopped at once while a blocker is open ([`Blockers::verify_blocking`],
//! [`Blockers::sign_in_blocking`]).
//!
//! The open blockers ([`Blockers`]) are kept in memory, read by every request the
//! server makes, and in the server database (`Blockers` table), written by one task in
//! the order of the changes, which also tells the admins (`blockers` event) and drops
//! the site session a check came back on. Each waiting entry holds what people see of
//! the work ([`BlockedWork`]) and what runs it again ([`BlockedJob`]): solving a
//! blocker (a session stored for its domain, its credential changed, a credential
//! given to its plugin, a session stored for a domain its plugin declares,
//! [`Blockers::session_signed_in`]) closes it and runs its jobs again in the
//! background, in order; dismissing it fails them as they failed before blockers.
//!
//! **Stale signals.** A call or a work (each request, search or item of it) notes when it
//! starts ([`Blockers::seen`]). What it met is stale when its need was closed or solved
//! since: its blocker closed (solved or dismissed), its plugin's credential changed or
//! given, the credential it was met with changed, a session stored for its domain (or a
//! parent of it), a session signing its plugin in; the latest of them says how. A stale
//! signal opens nothing and drops no session: the work runs again at once (solved) or
//! fails at once (dismissed), see [`Blockers::join`]. A stale 401 refuses no credential
//! either ([`BlockerGate::unless_signed_in_since`]).

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, OnceLock, RwLock},
};

use nanoid::nanoid;
use rs_plugin_common_interfaces::{
    RsRequest,
    domain::request_processing::MediaReadiness,
    request::{RsGroupDownload, RsRequestStatus, RsRequireUser, RsUserAction},
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{self, UnboundedSender};

use crate::{
    domain::{
        ElementAction,
        blocker::{BlockedWork, Blocker, BlockerNeed, BlockerWithAction, BlockersMessage},
        library::LibraryRole,
    },
    error::RsError,
    routes::sse::SseEvent,
    tools::{
        clock::now,
        log::{LogServiceType, log_error, log_info},
    },
};

use super::{
    ModelController,
    error::{Error, Result},
    site_sessions::normalize_domain,
    users::{ConnectedUser, UserRole},
};

/// The code a plugin answers when the site wants an anti-bot check, the check's URL as
/// its message.
pub const CHECK_REQUIRED: i32 = 428;

/// Who a download runs as when it runs again: looked up again then (it must still
/// exist, an upload key not be expired, and be allowed to add to the library).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum JobPrincipal {
    ServerAdmin,
    User { id: String },
    UploadKey { id: String },
}

impl JobPrincipal {
    /// Who `user` is, for a job: none for a share token, a guest or an anonymous user
    /// (their download doesn't wait, it fails as before blockers).
    pub fn of(user: &ConnectedUser) -> Option<Self> {
        match user {
            ConnectedUser::ServerAdmin => Some(Self::ServerAdmin),
            ConnectedUser::Server(user) => Some(Self::User {
                id: user.id.clone(),
            }),
            ConnectedUser::UploadKey(key) => Some(Self::UploadKey { id: key.id.clone() }),
            _ => None,
        }
    }
}

/// What runs a waiting work again, through the same code as the first time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum BlockedJob {
    /// Nothing: the client asks again (a person's search, told by the blocker's close).
    None,
    /// A download into a library, its medias' ids given already
    /// (`ModelController::download_given`), as `principal`.
    Download {
        library: String,
        download: RsGroupDownload,
        principal: JobPrincipal,
    },
    /// An import of the people import queue.
    QueueImport { library: String, item: String },
    /// A follow's check, with what it auto imports.
    CheckFollow { library: String, follow: String },
}

/// A work waiting on a blocker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Waiting {
    pub work: BlockedWork,
    pub job: BlockedJob,
}

/// A blocker as the server keeps it: its waiting work with their jobs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredBlocker {
    pub id: String,
    pub need: BlockerNeed,
    pub opened: i64,
    pub waiting: Vec<Waiting>,
}

impl StoredBlocker {
    /// What people see of it.
    pub fn public(&self) -> Blocker {
        Blocker {
            id: self.id.clone(),
            need: self.need.clone(),
            opened: self.opened,
            waiting: self.waiting.iter().map(|w| w.work.clone()).collect(),
        }
    }
}

/// When a call or a work started, as the blockers count time: see the module.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Seen(u64);

/// How a need was last closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closed {
    /// By a person doing it: the work runs again.
    Solved,
    /// By an admin dismissing it: the work fails.
    Dismissed,
}

/// What became of a work meeting a blocker ([`Blockers::join`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Joined {
    /// It waits on the open blocker of this id.
    Waiting(String),
    /// Its need was closed since it started: nothing opened.
    Closed(Closed),
}

/// What one need is: one open blocker each.
pub fn need_key(need: &BlockerNeed) -> String {
    match need {
        BlockerNeed::Verify { domain, .. } => format!("verify:{domain}"),
        BlockerNeed::SignIn { plugin, .. } => format!("signIn:{plugin}"),
    }
}

/// The key of a plugin's sign-in.
pub fn sign_in_key(plugin: &str) -> String {
    format!("signIn:{plugin}")
}

/// The domain of a check at `url`: an http(s) URL without user info, its host without a
/// leading `www.`, a domain a session can be stored for ([`normalize_domain`]: never a
/// single label, an IP address or `localhost`). None otherwise.
pub fn check_domain(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    normalize_domain(host.strip_prefix("www.").unwrap_or(host)).ok()
}

/// Whether `host` is `domain` or one of its subdomains.
pub fn covers(domain: &str, host: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// Whether a session of `session_domain` solves a check of `domain`: the session the
/// server's reads of the domain would use (`SiteSessions::for_url`), its domain being
/// it or a parent of it.
pub fn session_solves(session_domain: &str, domain: &str) -> bool {
    covers(session_domain, domain)
}

/// Whether a session of `session_domain` reaches the calls of a plugin declaring
/// `declared` (its infos' `domains`, normalized as `rs_http_request` does them, the
/// invalid ones ignored): a declared domain covers the session's (the plugin's calls to
/// the session's domain carry it), or the session's covers a declared one (its calls to
/// that domain take the session of its parent, `SiteSessions::for_url`).
pub fn session_reaches(session_domain: &str, declared: &[String]) -> bool {
    declared
        .iter()
        .filter_map(|domain| normalize_domain(domain).ok())
        .any(|domain| covers(&domain, session_domain) || covers(session_domain, &domain))
}

/// The check at `url`, as a need: None when it can't open a blocker ([`check_domain`]).
pub fn verify_need(url: &str) -> Option<BlockerNeed> {
    let url = url.trim();
    Some(BlockerNeed::Verify {
        domain: check_domain(url)?,
        url: url.to_string(),
    })
}

/// What a plugin's failure (its `code` and `message`) needs a person for: 401 a
/// sign-in for `plugin` (with `credential`, the one the call was made with), 428 the
/// check whose URL is the message. None for any other.
pub fn plugin_need(
    plugin: &str,
    credential: Option<&str>,
    code: i32,
    message: &str,
) -> Option<BlockerNeed> {
    match code {
        crate::plugins::credentials::CREDENTIAL_REFUSED => Some(BlockerNeed::SignIn {
            plugin: plugin.to_string(),
            credential: credential.map(str::to_string),
            reason: Some(message.trim().to_string()).filter(|reason| !reason.is_empty()),
        }),
        CHECK_REQUIRED => verify_need(message),
        _ => None,
    }
}

/// The request as a plugin answers it when its site wants the check at `url`: waiting
/// for a person (`requireUser` + `verify`). Processed again once the check is passed.
pub fn waiting_for_check(request: RsRequest, url: &str) -> RsRequest {
    RsRequest {
        status: RsRequestStatus::RequireUser,
        require_user: Some(RsRequireUser {
            action: RsUserAction::Verify,
            url: url.to_string(),
        }),
        ..request
    }
}

/// The check a request waits for, when it waits for one.
pub fn request_check(request: &RsRequest) -> Option<BlockerNeed> {
    if request.status != RsRequestStatus::RequireUser {
        return None;
    }
    match &request.require_user {
        Some(RsRequireUser {
            action: RsUserAction::Verify,
            url,
        }) => verify_need(url),
        _ => None,
    }
}

/// The need of a blocker the error says its work met: [`Error::Blocked`], or a request
/// not ready because it waits for a check.
pub fn blocker_need(error: &RsError) -> Option<BlockerNeed> {
    match error {
        RsError::Model(Error::Blocked(need)) => Some(need.clone()),
        RsError::Model(Error::NotReady(MediaReadiness::RequireUser { request })) => {
            request_check(request)
        }
        _ => None,
    }
}

/// What a need says to the people waiting on it.
pub fn need_text(need: &BlockerNeed) -> String {
    match need {
        BlockerNeed::Verify { domain, .. } => format!("an anti-bot check on {domain}"),
        BlockerNeed::SignIn { plugin, .. } => format!("a sign-in for the plugin {plugin}"),
    }
}

/// What a work waiting on `need` says instead of a failure.
pub fn waiting_message(need: &BlockerNeed) -> String {
    format!("Waiting for {}", need_text(need))
}

/// What a work whose blocker was dismissed fails with.
pub fn dismissed_message(need: &BlockerNeed) -> String {
    format!("Dismissed: {}", waiting_message(need))
}

/// A change of the open blockers, for the task writing them (see the module).
#[derive(Debug)]
pub enum BlockerChange {
    /// The blocker changed, and when the call or work that opened or changed it started.
    Changed(ElementAction, StoredBlocker, Seen),
    /// Answered once every change before it is written. For tests.
    #[cfg(test)]
    Flush(tokio::sync::oneshot::Sender<()>),
}

/// The blockers' state, under one lock.
#[derive(Debug, Default)]
struct State {
    /// The open blockers, by need key.
    open: HashMap<String, StoredBlocker>,
    /// Raised by every close and every solve: what [`Seen`] counts.
    epoch: u64,
    /// By need key, its last close (or solve with no blocker open): when, and how.
    closed: HashMap<String, (u64, Closed)>,
    /// By need key, its last solve: a dismissal after it doesn't hide it from a call
    /// started before it ([`State::solved_since`]).
    solved: HashMap<String, u64>,
    /// By session domain, when a session was last stored for it.
    sessions: HashMap<String, u64>,
    /// By credential id, when it was last changed.
    credentials: HashMap<String, u64>,
}

impl State {
    /// How the need was closed since `seen`, when it was: by the latest of its last
    /// close, a session stored since for its domain or a parent of it, and a change
    /// since of the credential it was met with (both solve it).
    fn closed_since(&self, need: &BlockerNeed, seen: Seen) -> Option<Closed> {
        let closed = self.closed.get(&need_key(need)).copied();
        let solved = match need {
            BlockerNeed::Verify { domain, .. } => self.session_stored_at(domain),
            BlockerNeed::SignIn {
                credential: Some(credential),
                ..
            } => self.credentials.get(credential).copied(),
            BlockerNeed::SignIn {
                credential: None, ..
            } => None,
        };
        let latest = match (closed, solved) {
            (Some((closed_at, _)), Some(solved_at)) if solved_at > closed_at => {
                Some((solved_at, Closed::Solved))
            }
            (Some(closed), _) => Some(closed),
            (None, solved) => solved.map(|solved_at| (solved_at, Closed::Solved)),
        };
        latest
            .filter(|(epoch, _)| *epoch > seen.0)
            .map(|(_, closed)| closed)
    }

    /// Whether the need was solved since `seen`, whatever closed it after: its own
    /// solve, a session stored for its domain, a change of its credential.
    fn solved_since(&self, need: &BlockerNeed, seen: Seen) -> bool {
        let done = match need {
            BlockerNeed::Verify { domain, .. } => self.session_stored_at(domain),
            BlockerNeed::SignIn {
                credential: Some(credential),
                ..
            } => self.credentials.get(credential).copied(),
            BlockerNeed::SignIn {
                credential: None, ..
            } => None,
        };
        [self.solved.get(&need_key(need)).copied(), done]
            .into_iter()
            .flatten()
            .any(|epoch| epoch > seen.0)
    }

    /// When a session solving checks of `domain` was last stored.
    fn session_stored_at(&self, domain: &str) -> Option<u64> {
        (self.sessions.iter())
            .filter(|(session, _)| session_solves(session, domain))
            .map(|(_, epoch)| *epoch)
            .max()
    }

    fn session_stored_since(&self, domain: &str, seen: Seen) -> bool {
        self.session_stored_at(domain)
            .is_some_and(|epoch| epoch > seen.0)
    }
}

/// What a person did that solves needs, open or not.
#[derive(Debug, Clone, Copy)]
enum Done<'a> {
    /// A session stored for this domain.
    Session(&'a str),
    /// This credential changed.
    Credential(&'a str),
}

/// The open blockers, by need, shared by every clone.
#[derive(Debug, Clone, Default)]
pub struct Blockers {
    state: Arc<RwLock<State>>,
    /// Who writes and tells each change (the `ModelController`).
    listener: Arc<OnceLock<UnboundedSender<BlockerChange>>>,
    /// The jobs run again, recorded. For tests.
    #[cfg(test)]
    pub(crate) runs: Arc<std::sync::Mutex<Vec<BlockedJob>>>,
}

/// The server's blockers: those of the plugins and of the reads that have no
/// `ModelController` at hand.
static SERVER_BLOCKERS: LazyLock<Blockers> = LazyLock::new(Blockers::default);

impl Blockers {
    pub fn server() -> Blockers {
        SERVER_BLOCKERS.clone()
    }

    /// Sends each change to `listener`. Only the first listener is kept.
    pub fn listen(&self, listener: UnboundedSender<BlockerChange>) {
        let _ = self.listener.set(listener);
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Told with the lock held: the listener gets the changes in their order.
    fn notify(&self, action: ElementAction, blocker: &StoredBlocker, seen: Seen) {
        if let Some(listener) = self.listener.get() {
            let _ = listener.send(BlockerChange::Changed(action, blocker.clone(), seen));
        }
    }

    /// Now, for a call or a work starting: see the module.
    pub fn seen(&self) -> Seen {
        Seen(self.read().epoch)
    }

    /// The open blockers, oldest first.
    pub fn list(&self) -> Vec<Blocker> {
        let state = self.read();
        let mut blockers: Vec<Blocker> = state.open.values().map(StoredBlocker::public).collect();
        blockers.sort_by(|a, b| a.opened.cmp(&b.opened).then(a.id.cmp(&b.id)));
        blockers
    }

    /// The blocker of the need, opened when there is none, met by a call started at
    /// `seen`: its id. None when the need was closed since (a stale signal).
    pub fn open(&self, need: BlockerNeed, seen: Seen) -> Option<String> {
        match self.change(need, None, seen) {
            Joined::Waiting(id) => Some(id),
            Joined::Closed(_) => None,
        }
    }

    /// Adds the work, started at `seen`, to the blocker of the need (opened when there
    /// is none), unless the same job (the same work, for one without job) waits
    /// already. When the need was closed since `seen`, nothing is opened nor joined:
    /// how it was closed.
    pub fn join(
        &self,
        need: BlockerNeed,
        seen: Seen,
        work: BlockedWork,
        job: BlockedJob,
    ) -> Joined {
        self.change(need, Some(Waiting { work, job }), seen)
    }

    fn change(&self, need: BlockerNeed, waiting: Option<Waiting>, seen: Seen) -> Joined {
        let mut state = self.write();
        if let Some(closed) = state.closed_since(&need, seen) {
            return Joined::Closed(closed);
        }
        let key = need_key(&need);
        match state.open.get_mut(&key) {
            Some(blocker) => {
                if let Some(waiting) = waiting {
                    let known = blocker.waiting.iter().any(|known| match &waiting.job {
                        BlockedJob::None => {
                            known.job == BlockedJob::None && known.work == waiting.work
                        }
                        job => &known.job == job,
                    });
                    if !known {
                        blocker.waiting.push(waiting);
                        self.notify(ElementAction::Updated, blocker, seen);
                    }
                }
                Joined::Waiting(blocker.id.clone())
            }
            None => {
                let blocker = StoredBlocker {
                    id: nanoid!(),
                    need,
                    opened: now().timestamp_millis(),
                    waiting: waiting.into_iter().collect(),
                };
                log_info(
                    LogServiceType::Plugin,
                    format!("Waiting for {}", need_text(&blocker.need)),
                );
                self.notify(ElementAction::Added, &blocker, seen);
                let id = blocker.id.clone();
                state.open.insert(key, blocker);
                Joined::Waiting(id)
            }
        }
    }

    /// The open check covering the host of `url`: reads and calls to it wait for it.
    pub fn verify_blocking(&self, url: &str) -> Option<BlockerNeed> {
        let host = super::site_sessions::host_of(url)?;
        let state = self.read();
        state
            .open
            .values()
            .map(|blocker| &blocker.need)
            .find(
                |need| matches!(need, BlockerNeed::Verify { domain, .. } if covers(domain, &host)),
            )
            .cloned()
    }

    /// The open sign-in of the plugin.
    pub fn sign_in_blocking(&self, plugin: &str) -> Option<BlockerNeed> {
        let state = self.read();
        state
            .open
            .get(&sign_in_key(plugin))
            .map(|blocker| blocker.need.clone())
    }

    /// Whether the job waits on an open blocker: it isn't started again meanwhile.
    pub fn is_waiting(&self, job: &BlockedJob) -> bool {
        let state = self.read();
        state
            .open
            .values()
            .any(|blocker| blocker.waiting.iter().any(|waiting| &waiting.job == job))
    }

    /// Closes, as `how`, the open blockers `closes` picks and those of `keys`, and
    /// records the close of every one of them and of `keys` (none open too), and what
    /// a person did (`done`): the blockers closed, oldest first.
    fn close_with(
        &self,
        keys: &[String],
        closes: impl Fn(&StoredBlocker) -> bool,
        how: Closed,
        done: &[Done],
    ) -> Vec<StoredBlocker> {
        self.close_then(keys, closes, how, done, || {})
    }

    /// [`Self::close_with`], running `then` once it is recorded, the lock still held: no
    /// call starts ([`Self::seen`]) nor meets a need ([`Self::unless_solved_since`])
    /// between the two.
    fn close_then(
        &self,
        keys: &[String],
        closes: impl Fn(&StoredBlocker) -> bool,
        how: Closed,
        done: &[Done],
        then: impl FnOnce(),
    ) -> Vec<StoredBlocker> {
        let mut state = self.write();
        state.epoch += 1;
        let epoch = state.epoch;
        for done in done {
            match done {
                Done::Session(domain) => {
                    state.sessions.insert(domain.to_string(), epoch);
                }
                Done::Credential(credential) => {
                    state.credentials.insert(credential.to_string(), epoch);
                }
            }
        }
        let mut closing: Vec<String> = (state.open.iter())
            .filter(|(key, blocker)| keys.contains(key) || closes(blocker))
            .map(|(key, _)| key.clone())
            .collect();
        closing.extend(keys.iter().cloned());
        for key in &closing {
            state.closed.insert(key.clone(), (epoch, how));
            if how == Closed::Solved {
                state.solved.insert(key.clone(), epoch);
            }
        }
        let mut closed: Vec<StoredBlocker> = (closing.iter())
            .filter_map(|key| state.open.remove(key))
            .collect();
        closed.sort_by(|a, b| a.opened.cmp(&b.opened));
        for blocker in &closed {
            self.notify(ElementAction::Deleted, blocker, Seen(epoch));
        }
        then();
        closed
    }

    /// Dismisses the open blocker of this id: it, when it was open.
    pub fn dismiss(&self, id: &str) -> Option<StoredBlocker> {
        let closed = self.close_with(&[], |blocker| blocker.id == id, Closed::Dismissed, &[]);
        closed.into_iter().next()
    }

    /// Solves the needs of `keys` (open or not) and the open blockers `closes` picks:
    /// those closed.
    pub fn solve(
        &self,
        keys: &[String],
        closes: impl Fn(&StoredBlocker) -> bool,
    ) -> Vec<StoredBlocker> {
        self.close_with(keys, closes, Closed::Solved, &[])
    }

    /// A session was stored for `domain`: the checks it solves (those of its domain and
    /// subdomains) are closed, and the signals met before it are stale. Those closed.
    pub fn session_stored(&self, domain: &str) -> Vec<StoredBlocker> {
        self.session_signed_in(domain, &[], &[], || {})
    }

    /// A session was stored for `domain` ([`Self::session_stored`]), and it signs in
    /// `plugins` (plugin row ids: those declaring a domain it reaches,
    /// [`session_reaches`]): their sign-ins are solved, open or not, as when their
    /// credentials (`credentials`) change ([`Self::credential_changed`]), so a 401 met
    /// before by a call made with one of them is stale. `signed_in` (the refusals of
    /// those credentials cleared) runs with the lock held: a call either started after
    /// it, or meets its 401 as stale ([`BlockerGate::unless_signed_in_since`]). Those
    /// closed.
    pub fn session_signed_in(
        &self,
        domain: &str,
        plugins: &[String],
        credentials: &[String],
        signed_in: impl FnOnce(),
    ) -> Vec<StoredBlocker> {
        let keys: Vec<String> = plugins.iter().map(|plugin| sign_in_key(plugin)).collect();
        let mut done = vec![Done::Session(domain)];
        done.extend(
            credentials
                .iter()
                .map(|credential| Done::Credential(credential)),
        );
        self.close_then(
            &keys,
            |blocker| match &blocker.need {
                BlockerNeed::Verify {
                    domain: checked, ..
                } => session_solves(domain, checked),
                BlockerNeed::SignIn {
                    credential: Some(used),
                    ..
                } => credentials.contains(used),
                BlockerNeed::SignIn { .. } => false,
            },
            Closed::Solved,
            &done,
            signed_in,
        )
    }

    /// A credential was changed: the sign-ins met with it are closed, those of `keys`
    /// (the plugins using it) too, open or not, and the signals met with it before are
    /// stale, whichever plugin used it (a library's or a backup's credential too).
    /// Those closed.
    pub fn credential_changed(&self, credential: &str, keys: &[String]) -> Vec<StoredBlocker> {
        self.close_with(
            keys,
            |blocker| {
                matches!(&blocker.need, BlockerNeed::SignIn { credential: Some(used), .. } if used == credential)
            },
            Closed::Solved,
            &[Done::Credential(credential)],
        )
    }

    /// Whether a session solving checks of `domain` was stored since `seen`.
    pub fn session_stored_since(&self, domain: &str, seen: Seen) -> bool {
        self.read().session_stored_since(domain, seen)
    }

    /// Runs `met` (what a call meeting `need` does) unless the need was solved since the
    /// call started at `seen`, the lock held: a solve running something with the lock
    /// ([`Self::session_signed_in`]) comes wholly before or after it.
    pub fn unless_solved_since(&self, need: &BlockerNeed, seen: Seen, met: impl FnOnce()) {
        let state = self.read();
        if !state.solved_since(need, seen) {
            met();
        }
    }

    fn replace_all(&self, blockers: Vec<StoredBlocker>) {
        self.write().open = blockers
            .into_iter()
            .map(|blocker| (need_key(&blocker.need), blocker))
            .collect();
    }

    /// Records a job run again. For tests.
    #[cfg(test)]
    fn record_run(&self, job: &BlockedJob) {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(job.clone());
    }
}

/// What a plugin call resolved for a work (`PluginManager::for_call`) knows to open and
/// honor blockers: a 401 opens the plugin's sign-in, a 428 a check; while the plugin's
/// sign-in is open and it has no credential, its calls answer 401 at once (one with a
/// credential refused is stopped by its refusal, see `plugins::credentials`). A call of
/// no plugin (gallery-dl's fallback, [`Self::checks`]) opens only checks.
#[derive(Debug, Clone)]
pub struct BlockerGate {
    pub blockers: Blockers,
    /// The plugin's id (its plugin row), none for a call of no plugin.
    pub plugin: Option<String>,
    /// The id of the credential the call is made with.
    pub credential: Option<String>,
    /// When the call started ([`Self::started`]): a need closed since is stale, its
    /// failure opens nothing (a 401 of a call made with a credential changed since).
    pub seen: Seen,
}

impl BlockerGate {
    /// The gate of a call of no plugin starting now: its 428 opens the check, a 401
    /// opens nothing (it has no sign-in).
    pub fn checks(blockers: &Blockers) -> Self {
        Self {
            blockers: blockers.clone(),
            plugin: None,
            credential: None,
            seen: blockers.seen(),
        }
    }

    /// The gate of a call starting now.
    pub fn started(&self) -> Self {
        Self {
            seen: self.blockers.seen(),
            ..self.clone()
        }
    }

    /// The answer of a call blocked at once, the plugin not run
    /// (`plugins::answered_at_once`).
    pub fn blocked_error(&self, plugin_name: &str) -> Option<(extism::Error, i32)> {
        if self.credential.is_some() {
            return None;
        }
        self.blockers
            .sign_in_blocking(self.plugin.as_deref()?)
            .map(|_| {
                (
                    crate::plugins::answered_at_once(format!(
                        "sign in: {plugin_name} has no credential"
                    )),
                    crate::plugins::credentials::CREDENTIAL_REFUSED,
                )
            })
    }

    /// The need of a failed call, when it needs a person.
    pub fn need(&self, error: &(extism::Error, i32)) -> Option<BlockerNeed> {
        match &self.plugin {
            Some(plugin) => plugin_need(
                plugin,
                self.credential.as_deref(),
                error.1,
                &error.0.to_string(),
            ),
            None if error.1 == CHECK_REQUIRED => verify_need(&error.0.to_string()),
            None => None,
        }
    }

    /// Runs `refuse` (a 401 refusing the call's credential, `plugins::credentials`)
    /// unless the call is stale: its plugin's sign-in or its credential solved since it
    /// started (a session signing it in, the credential changed). Checked and run with
    /// the blockers' lock: a session signing the plugin in clears the refusals with it
    /// held, so a 401 met before never refuses the credential again after that.
    pub fn unless_signed_in_since(&self, refuse: impl FnOnce()) {
        let Some(plugin) = &self.plugin else {
            return refuse();
        };
        let need = BlockerNeed::SignIn {
            plugin: plugin.clone(),
            credential: self.credential.clone(),
            reason: None,
        };
        self.blockers.unless_solved_since(&need, self.seen, refuse);
    }

    /// Opens the blocker a failed call needs a person for, unless it is stale.
    pub fn after_call(&self, error: &(extism::Error, i32)) {
        if let Some(need) = self.need(error) {
            self.blockers.open(need, self.seen);
        }
    }
}

/// Only an admin (a share token of a file isn't one).
fn check_admin(user: &ConnectedUser) -> Result<()> {
    if user.is_admin() {
        Ok(())
    } else {
        Err(Error::InsufficientUserRole {
            user: user.clone(),
            role: UserRole::Admin,
        })
    }
}

impl ModelController {
    /// Loads the stored blockers in memory and starts the task writing their changes
    /// (at startup).
    pub(super) async fn start_blockers(&self) -> Result<()> {
        self.blockers.replace_all(self.store.get_blockers().await?);
        let (sender, mut changes) = mpsc::unbounded_channel();
        self.blockers.listen(sender);
        let mc = self.clone();
        tokio::spawn(async move {
            while let Some(change) = changes.recv().await {
                mc.apply_blocker_change(change).await;
            }
        });
        Ok(())
    }

    /// Writes a change, tells the admins, and drops the session a check came back on.
    async fn apply_blocker_change(&self, change: BlockerChange) {
        let (action, blocker, seen) = match change {
            BlockerChange::Changed(action, blocker, seen) => (action, blocker, seen),
            #[cfg(test)]
            BlockerChange::Flush(done) => {
                let _ = done.send(());
                return;
            }
        };
        let written = match action {
            ElementAction::Deleted => self.store.remove_blocker(&blocker.id).await.map(|_| ()),
            _ => self.store.upsert_blocker(&blocker).await,
        };
        if let Err(error) = written {
            log_error(
                LogServiceType::Plugin,
                format!("Unable to store the blocker {}: {error:#}", blocker.id),
            );
        }
        if let (ElementAction::Added, BlockerNeed::Verify { domain, .. }) = (&action, &blocker.need)
        {
            self.drop_site_session_for(domain, seen).await;
        }
        self.broadcast_sse(SseEvent::Blockers(BlockersMessage {
            blockers: vec![BlockerWithAction {
                action,
                blocker: blocker.public(),
            }],
        }));
    }

    /// Waits until every change made so far is written. For tests.
    #[cfg(test)]
    pub(crate) async fn blockers_written(&self) {
        let (done, written) = tokio::sync::oneshot::channel();
        if let Some(listener) = self.blockers.listener.get() {
            let _ = listener.send(BlockerChange::Flush(done));
            let _ = written.await;
        }
    }

    /// The work, started at `seen`, joins the blocker of the need (opened when there is
    /// none). When the need was closed since (see the module), its job runs again at
    /// once (solved) or fails at once (dismissed), in the background. What became of
    /// it: a work telling people it waits says so only when it joined
    /// ([`Joined::Waiting`]); otherwise its run again or its failure tells, and a
    /// waiting message sent after it would come last.
    pub fn wait_on(
        &self,
        seen: Seen,
        need: BlockerNeed,
        work: BlockedWork,
        job: BlockedJob,
    ) -> Joined {
        let joined = self.blockers.join(need.clone(), seen, work, job.clone());
        if let Joined::Closed(closed) = joined {
            let mc = self.clone();
            tokio::spawn(async move {
                match closed {
                    Closed::Solved => mc.run_blocked_job(job).await,
                    Closed::Dismissed => mc.fail_blocked_job(job, &dismissed_message(&need)).await,
                }
            });
        }
        joined
    }

    /// The open blockers (admins only).
    pub async fn get_blockers(&self, user: &ConnectedUser) -> Result<Vec<Blocker>> {
        check_admin(user)?;
        Ok(self.blockers.list())
    }

    /// Closes the blocker without solving it (admins only): its waiting work fails as
    /// it did before blockers. The blocker closed.
    pub async fn dismiss_blocker(&self, id: &str, user: &ConnectedUser) -> Result<Blocker> {
        check_admin(user)?;
        let Some(blocker) = self.blockers.dismiss(id) else {
            return Err(Error::NotFound(format!("No blocker {id}")));
        };
        let mc = self.clone();
        let dismissed = blocker.clone();
        tokio::spawn(async move {
            let message = dismissed_message(&dismissed.need);
            for waiting in dismissed.waiting {
                mc.fail_blocked_job(waiting.job, &message).await;
            }
        });
        Ok(blocker.public())
    }

    /// Runs the waiting jobs of blockers just closed by a person again, in the
    /// background: in order, one at a time for each blocker.
    pub(super) fn restart_solved(&self, solved: Vec<StoredBlocker>) {
        for blocker in solved {
            log_info(
                LogServiceType::Plugin,
                format!(
                    "Done: {}, {} works restarted",
                    need_text(&blocker.need),
                    blocker.waiting.len()
                ),
            );
            if blocker.waiting.is_empty() {
                continue;
            }
            let mc = self.clone();
            tokio::spawn(async move {
                for waiting in blocker.waiting {
                    mc.run_blocked_job(waiting.job).await;
                }
            });
        }
    }

    /// Solves the needs of `keys` and the open blockers `closes` picks (done by a
    /// person), and runs their waiting jobs again ([`Self::restart_solved`]).
    pub(super) fn solve_blockers(&self, keys: &[String], closes: impl Fn(&StoredBlocker) -> bool) {
        let solved = self.blockers.solve(keys, closes);
        self.restart_solved(solved);
    }

    /// Who a download job runs as now: its principal looked up again, still existing,
    /// an upload key not expired, allowed to add to `library`. None otherwise.
    async fn job_user(&self, library: &str, principal: &JobPrincipal) -> Option<ConnectedUser> {
        let user = match principal {
            JobPrincipal::ServerAdmin => ConnectedUser::ServerAdmin,
            JobPrincipal::User { id } => ConnectedUser::Server(self.store.get_user(id).await.ok()?),
            JobPrincipal::UploadKey { id } => {
                let key = self.store.get_upload_key(id.clone()).await.ok()?;
                if key
                    .expiry
                    .is_some_and(|expiry| expiry < now().timestamp_millis())
                {
                    return None;
                }
                ConnectedUser::UploadKey(key)
            }
        };
        user.check_library_role(library, LibraryRole::Write).ok()?;
        Some(user)
    }

    /// Runs a waiting job again, as the work first ran. Meeting a blocker again, it
    /// joins it again. A download whose user may no longer add to its library fails
    /// as a dismissed one does.
    async fn run_blocked_job(&self, job: BlockedJob) {
        #[cfg(test)]
        self.blockers.record_run(&job);
        let result = match job {
            BlockedJob::None => Ok(()),
            BlockedJob::Download {
                library,
                download,
                principal,
            } => match self.job_user(&library, &principal).await {
                None => {
                    self.fail_download(
                        &library,
                        &download,
                        "Its user may no longer add to this library",
                    );
                    Ok(())
                }
                // Tests never download: what they check is who it runs as.
                Some(_) if cfg!(test) => Ok(()),
                Some(user) => self
                    .download_given(&library, download, &user)
                    .await
                    .map(|_| ()),
            },
            BlockedJob::QueueImport { library, item } => {
                self.import_queued_now(&library, vec![item]).await
            }
            BlockedJob::CheckFollow { library, follow } => {
                self.check_person_follow(&library, &follow).await
            }
        };
        // Waiting on a blocker again is no failure.
        if let Err(error) = result
            && blocker_need(&error).is_none()
        {
            log_error(
                LogServiceType::Plugin,
                format!("A work restarted once its blocker was done failed: {error:#}"),
            );
        }
    }

    /// Fails a waiting job with `message`, as its work failed before blockers.
    async fn fail_blocked_job(&self, job: BlockedJob, message: &str) {
        let result = match job {
            BlockedJob::None => Ok(()),
            BlockedJob::Download {
                library, download, ..
            } => {
                self.fail_download(&library, &download, message);
                Ok(())
            }
            BlockedJob::QueueImport { library, item } => {
                self.fail_waiting_import(&library, &item, message).await
            }
            BlockedJob::CheckFollow { library, follow } => {
                self.fail_waiting_check(&library, &follow, message).await
            }
        };
        if let Err(error) = result {
            log_error(
                LogServiceType::Plugin,
                format!("Failing a work whose blocker was dismissed failed: {error:#}"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::blocker::{BlockedWorkKind, SiteSession};
    use crate::model::users::{ServerUser, UploadKey};
    use rs_plugin_common_interfaces::domain::{
        person_follow::{PersonFollow, PersonQueued},
        progress::RsProgressType,
    };

    fn verify(domain: &str) -> BlockerNeed {
        BlockerNeed::Verify {
            domain: domain.into(),
            url: format!("https://www.{domain}/check"),
        }
    }

    fn sign_in(plugin: &str, credential: Option<&str>) -> BlockerNeed {
        BlockerNeed::SignIn {
            plugin: plugin.into(),
            credential: credential.map(str::to_string),
            reason: None,
        }
    }

    fn work(kind: BlockedWorkKind, name: &str) -> BlockedWork {
        BlockedWork {
            kind,
            library: Some("library".into()),
            name: Some(name.into()),
        }
    }

    fn check(follow: &str) -> BlockedJob {
        BlockedJob::CheckFollow {
            library: "library".into(),
            follow: follow.into(),
        }
    }

    fn queue_import(item: &str) -> BlockedJob {
        BlockedJob::QueueImport {
            library: "library".into(),
            item: item.into(),
        }
    }

    /// Opens the blocker of the need, met now.
    fn open(blockers: &Blockers, need: BlockerNeed) -> String {
        blockers.open(need, blockers.seen()).expect("opened")
    }

    fn session(domain: &str) -> SiteSession {
        SiteSession {
            domain: domain.into(),
            user_agent: "Browser/1".into(),
            cookies: vec![],
            stored: 0,
        }
    }

    #[test]
    fn needs_have_one_key_each() {
        assert_eq!(need_key(&verify("a.example")), "verify:a.example");
        assert_eq!(need_key(&sign_in("p1", Some("c1"))), "signIn:p1");
        assert_eq!(need_key(&sign_in("p1", None)), "signIn:p1");
        assert_eq!(sign_in_key("p1"), "signIn:p1");
    }

    #[test]
    fn a_check_is_of_its_url_s_host_without_www() {
        assert_eq!(
            verify_need("https://www.A.example/check?x=1"),
            Some(BlockerNeed::Verify {
                domain: "a.example".into(),
                url: "https://www.A.example/check?x=1".into(),
            })
        );
        assert_eq!(
            check_domain("https://sub.a.example/").as_deref(),
            Some("sub.a.example")
        );
        assert_eq!(
            check_domain("https://a.example./x").as_deref(),
            Some("a.example")
        );
        assert_eq!(verify_need("not a url"), None);
        assert_eq!(verify_need("ftp://a.example/"), None);
    }

    #[test]
    fn a_check_that_cant_open_a_blocker_is_a_failure_like_another() {
        for url in [
            // A single label would block every host under it, `www.com` too.
            "https://com/check",
            "https://www.com/check",
            "http://localhost:8080/check",
            // An IP address takes no session: never solvable.
            "https://192.168.1.10/check",
            "https://[::1]/check",
            // User info is never kept (it would go to readers in the 409 body).
            "https://user:secret@a.example/check",
            "https://user@a.example/check",
        ] {
            assert_eq!(verify_need(url), None, "{url}");
            assert_eq!(plugin_need("p1", None, 428, url), None, "{url}");
        }
        let request = waiting_for_check(
            RsRequest::from_url("https://a.example/v"),
            "https://user:secret@a.example/check",
        );
        assert_eq!(request_check(&request), None);
    }

    #[test]
    fn plugins_answers_map_to_needs() {
        assert_eq!(
            plugin_need("p1", Some("c1"), 401, " session ended "),
            Some(BlockerNeed::SignIn {
                plugin: "p1".into(),
                credential: Some("c1".into()),
                reason: Some("session ended".into()),
            })
        );
        assert_eq!(plugin_need("p1", None, 401, ""), Some(sign_in("p1", None)));
        assert_eq!(
            plugin_need("p1", None, 428, "https://www.a.example/check"),
            Some(verify("a.example"))
        );
        // A 428 without a URL is a failure like another.
        assert_eq!(plugin_need("p1", None, 428, "a check"), None);
        for code in [403, 404, 429, 500] {
            assert_eq!(plugin_need("p1", None, code, "https://a.example/"), None);
        }
    }

    #[test]
    fn a_request_waiting_for_a_check_is_a_blocker_signal() {
        let request = waiting_for_check(
            RsRequest::from_url("https://a.example/video/1"),
            "https://www.a.example/check",
        );
        let not_ready: RsError = Error::NotReady(MediaReadiness::RequireUser {
            request: request.clone(),
        })
        .into();
        assert_eq!(blocker_need(&not_ready), Some(verify("a.example")));
        let blocked: RsError = Error::Blocked(sign_in("p1", None)).into();
        assert_eq!(blocker_need(&blocked), Some(sign_in("p1", None)));
        // Another action, or another error, is not one.
        let mut browser = request;
        browser.require_user.as_mut().unwrap().action = RsUserAction::Browser;
        let other: RsError =
            Error::NotReady(MediaReadiness::RequireUser { request: browser }).into();
        assert_eq!(blocker_need(&other), None);
        assert_eq!(blocker_need(&Error::NotFound("x".into()).into()), None);
    }

    #[test]
    fn one_blocker_per_need_and_each_job_once() {
        let blockers = Blockers::default();
        let id = open(&blockers, verify("a.example"));
        let seen = blockers.seen();
        let waiting = Joined::Waiting(id.clone());
        // The same need is the same blocker, whatever its URL.
        let other_url = BlockerNeed::Verify {
            domain: "a.example".into(),
            url: "https://a.example/other".into(),
        };
        assert_eq!(
            blockers.join(
                other_url,
                seen,
                work(BlockedWorkKind::FollowCheck, "A"),
                check("f1")
            ),
            waiting
        );
        assert_eq!(
            blockers.join(
                verify("a.example"),
                seen,
                work(BlockedWorkKind::AutoImport, "A"),
                check("f1")
            ),
            waiting
        );
        blockers.join(
            verify("a.example"),
            seen,
            work(BlockedWorkKind::FollowCheck, "B"),
            check("f2"),
        );
        // Works without job are told apart by what they are.
        let search = work(BlockedWorkKind::PersonSearch, "A");
        blockers.join(verify("a.example"), seen, search.clone(), BlockedJob::None);
        blockers.join(verify("a.example"), seen, search, BlockedJob::None);
        blockers.join(
            verify("a.example"),
            seen,
            work(BlockedWorkKind::PersonSearch, "B"),
            BlockedJob::None,
        );
        let list = blockers.list();
        assert_eq!(list.len(), 1);
        let names: Vec<_> = list[0]
            .waiting
            .iter()
            .map(|w| (w.kind, w.name.clone().unwrap()))
            .collect();
        assert_eq!(
            names,
            vec![
                (BlockedWorkKind::FollowCheck, "A".to_string()),
                (BlockedWorkKind::FollowCheck, "B".to_string()),
                (BlockedWorkKind::PersonSearch, "A".to_string()),
                (BlockedWorkKind::PersonSearch, "B".to_string()),
            ]
        );
        assert!(blockers.is_waiting(&check("f1")));
        assert!(!blockers.is_waiting(&check("f3")));

        // Another need, another blocker.
        assert_ne!(open(&blockers, sign_in("p1", None)), id);
        assert_eq!(blockers.list().len(), 2);
    }

    #[test]
    fn an_open_check_blocks_its_domain_and_subdomains() {
        let blockers = Blockers::default();
        open(&blockers, verify("a.example"));
        assert!(blockers.verify_blocking("https://a.example/x").is_some());
        assert!(
            blockers
                .verify_blocking("https://www.a.example/x")
                .is_some()
        );
        assert!(
            blockers
                .verify_blocking("https://cdn.a.example/x")
                .is_some()
        );
        assert!(blockers.verify_blocking("https://xa.example/x").is_none());
        assert!(blockers.verify_blocking("https://b.example/x").is_none());
        assert!(blockers.sign_in_blocking("p1").is_none());
        open(&blockers, sign_in("p1", None));
        assert!(blockers.sign_in_blocking("p1").is_some());
        assert!(blockers.sign_in_blocking("p2").is_none());
    }

    #[test]
    fn a_session_solves_the_checks_its_reads_would_use_it_for() {
        assert!(session_solves("a.example", "a.example"));
        assert!(session_solves("a.example", "sub.a.example"));
        assert!(session_solves("a.example", "www.a.example"));
        // The reads of a.example never use a session of www.a.example.
        assert!(!session_solves("www.a.example", "a.example"));
        assert!(!session_solves("sub.a.example", "a.example"));
        assert!(!session_solves("xa.example", "a.example"));
    }

    #[test]
    fn a_signal_met_before_its_need_was_closed_is_stale() {
        let blockers = Blockers::default();
        let before = blockers.seen();
        let id = open(&blockers, verify("a.example"));
        blockers.solve(&[], |blocker| blocker.id == id);
        // Met before the solve: nothing opens again, the work runs again.
        assert_eq!(blockers.open(verify("a.example"), before), None);
        assert_eq!(
            blockers.join(
                verify("a.example"),
                before,
                work(BlockedWorkKind::FollowCheck, "A"),
                check("f1")
            ),
            Joined::Closed(Closed::Solved)
        );
        assert!(blockers.list().is_empty());
        // Met after it: a new blocker.
        let id = open(&blockers, verify("a.example"));
        let before = blockers.seen();
        assert!(blockers.dismiss(&id).is_some());
        assert_eq!(
            blockers.join(
                verify("a.example"),
                before,
                work(BlockedWorkKind::FollowCheck, "A"),
                check("f1")
            ),
            Joined::Closed(Closed::Dismissed)
        );
        assert!(blockers.list().is_empty());
        // Another need is not concerned.
        assert!(blockers.open(verify("b.example"), before).is_some());
    }

    #[test]
    fn a_check_met_before_a_session_was_stored_for_it_is_stale() {
        let blockers = Blockers::default();
        let before = blockers.seen();
        assert!(blockers.session_stored("a.example").is_empty());
        for domain in ["a.example", "sub.a.example"] {
            assert_eq!(blockers.open(verify(domain), before), None, "{domain}");
        }
        // Not for a domain the session isn't used for.
        assert!(blockers.open(verify("b.example"), before).is_some());
        blockers.session_stored("www.c.example");
        assert!(blockers.open(verify("c.example"), before).is_some());
        assert!(blockers.session_stored_since("sub.a.example", before));
        assert!(!blockers.session_stored_since("a.example", blockers.seen()));
    }

    #[test]
    fn a_session_stored_after_a_dismissal_solves_what_was_met_before_both() {
        let blockers = Blockers::default();
        let before = blockers.seen();
        let id = open(&blockers, verify("a.example"));
        assert!(blockers.dismiss(&id).is_some());
        // No blocker open: the session only records its store, later than the dismissal.
        assert!(blockers.session_stored("a.example").is_empty());
        assert_eq!(
            blockers.join(
                verify("a.example"),
                before,
                work(BlockedWorkKind::FollowCheck, "A"),
                check("f1")
            ),
            Joined::Closed(Closed::Solved)
        );
        // Dismissed after the session: the dismissal is the latest.
        let id = open(&blockers, verify("b.example"));
        let before = blockers.seen();
        blockers.session_stored("b.example");
        let id_again = open(&blockers, verify("b.example"));
        assert_ne!(id, id_again);
        assert!(blockers.dismiss(&id_again).is_some());
        assert_eq!(
            blockers.join(
                verify("b.example"),
                before,
                work(BlockedWorkKind::FollowCheck, "B"),
                check("f2")
            ),
            Joined::Closed(Closed::Dismissed)
        );
        assert!(blockers.list().is_empty());
    }

    #[test]
    fn a_sign_in_met_with_a_credential_changed_since_is_stale_whatever_the_plugin() {
        let blockers = Blockers::default();
        let before = blockers.seen();
        // A provider plugin using a library's credential: not among the plugins whose
        // own credential it is, none open.
        assert!(blockers.credential_changed("c1", &[]).is_empty());
        assert_eq!(blockers.open(sign_in("provider", Some("c1")), before), None);
        // Another credential, or none, is not concerned.
        assert!(
            blockers
                .open(sign_in("other", Some("c2")), before)
                .is_some()
        );
        assert!(blockers.open(sign_in("bare", None), before).is_some());
        // Dismissed after the change: the dismissal is the latest.
        let id = open(&blockers, sign_in("provider", Some("c1")));
        let met = blockers.seen();
        blockers.credential_changed("c1", &[]);
        assert!(blockers.list().iter().all(|blocker| blocker.id != id));
        let id = open(&blockers, sign_in("provider", Some("c1")));
        blockers.dismiss(&id);
        assert_eq!(
            blockers.join(
                sign_in("provider", Some("c1")),
                met,
                work(BlockedWorkKind::FollowCheck, "A"),
                check("f1")
            ),
            Joined::Closed(Closed::Dismissed)
        );
    }

    #[test]
    fn a_call_of_no_plugin_opens_only_checks() {
        let blockers = Blockers::default();
        let gate = BlockerGate::checks(&blockers);
        assert!(gate.blocked_error("site").is_none());
        gate.after_call(&(extism::Error::msg("sign in"), 401));
        assert!(blockers.list().is_empty());
        gate.after_call(&(extism::Error::msg("https://www.a.example/check"), 428));
        assert!(blockers.verify_blocking("https://a.example/").is_some());
    }

    #[test]
    fn a_plugin_without_credential_waiting_for_a_sign_in_answers_at_once() {
        let blockers = Blockers::default();
        let gate = BlockerGate {
            blockers: blockers.clone(),
            plugin: Some("p1".into()),
            credential: None,
            seen: Seen::default(),
        }
        .started();
        assert!(gate.blocked_error("site").is_none());
        gate.after_call(&(extism::Error::msg("sign in"), 401));
        let (error, code) = gate.blocked_error("site").unwrap();
        assert_eq!(code, 401);
        assert_eq!(error.to_string(), "sign in: site has no credential");
        // With a credential, its refusal stops the calls, not the blocker.
        let with = BlockerGate {
            credential: Some("c1".into()),
            ..gate.clone()
        };
        assert!(with.blocked_error("site").is_none());
        // A 428 opens the check of its URL.
        gate.after_call(&(extism::Error::msg("https://www.b.example/check"), 428));
        assert!(blockers.verify_blocking("https://b.example/").is_some());
    }

    #[test]
    fn a_401_of_a_call_made_before_its_credential_changed_opens_nothing() {
        let blockers = Blockers::default();
        let gate = BlockerGate {
            blockers: blockers.clone(),
            plugin: Some("p1".into()),
            credential: Some("c1".into()),
            seen: Seen::default(),
        }
        .started();
        // The credential changed while the call ran: its sign-in is solved, none open.
        blockers.solve(&[sign_in_key("p1")], |_| false);
        gate.after_call(&(extism::Error::msg("session ended"), 401));
        assert!(blockers.list().is_empty());
        // A call made after it opens one.
        gate.started()
            .after_call(&(extism::Error::msg("session ended"), 401));
        assert!(blockers.sign_in_blocking("p1").is_some());
    }

    #[test]
    fn a_session_reaches_the_plugins_declaring_its_domain_a_parent_or_a_child_of_it() {
        let declared = |domains: &[&str]| -> Vec<String> {
            domains.iter().map(|domain| domain.to_string()).collect()
        };
        assert!(session_reaches("a.example", &declared(&["a.example"])));
        // Its calls to www.a.example take the session of a.example.
        assert!(session_reaches("a.example", &declared(&["www.a.example"])));
        // Its calls to www.a.example are covered by a.example.
        assert!(session_reaches("www.a.example", &declared(&["a.example"])));
        // Normalized as `rs_http_request` does.
        assert!(session_reaches("a.example", &declared(&[" .A.example"])));
        assert!(!session_reaches("a.example", &declared(&["other.example"])));
        assert!(!session_reaches("a.example", &declared(&["xa.example"])));
        assert!(!session_reaches("a.example", &declared(&[])));
        // An invalid domain is ignored.
        assert!(!session_reaches(
            "a.example",
            &declared(&["https://a.example/"])
        ));
        assert!(!session_reaches("a.example", &declared(&["example"])));
    }

    #[test]
    fn a_dismissal_after_a_sign_in_keeps_a_401_met_before_it_stale() {
        use crate::plugins::credentials::{CredentialGate, CredentialRefusals};
        let blockers = Blockers::default();
        let refusals = Arc::new(CredentialRefusals::default());
        let gate = |credential: &str| {
            BlockerGate {
                blockers: blockers.clone(),
                plugin: Some("p1".into()),
                credential: Some(credential.into()),
                seen: Seen::default(),
            }
            .started()
        };
        let stale = gate("c1");
        // Signed in: no credential changed (the plugin's solve alone).
        blockers.session_signed_in("a.example", &["p1".to_string()], &[], || {});
        // A call made after meets a 401 with another credential, then it is dismissed.
        let after = gate("c2");
        after.after_call(&(extism::Error::msg("sign in"), 401));
        assert!(blockers.sign_in_blocking("p1").is_some());
        let opened = blockers.list().remove(0);
        assert!(blockers.dismiss(&opened.id).is_some());
        // The call made before the sign-in comes back: still stale, nothing refused.
        let credential = CredentialGate {
            credential: "c1".into(),
            fingerprint: 1,
            refusals: refusals.clone(),
        };
        let refused = (extism::Error::msg("session ended"), 401);
        credential.after_call("site", &refused, Some(&stale));
        stale.after_call(&refused);
        assert!(!refusals.is_refused("c1", 1));
        assert!(blockers.list().is_empty());
    }

    #[test]
    fn a_session_signing_a_plugin_in_makes_a_401_met_before_stale() {
        use crate::plugins::credentials::{CredentialGate, CredentialRefusals};
        let blockers = Blockers::default();
        let refusals = Arc::new(CredentialRefusals::default());
        let gate = |plugin: &str| {
            BlockerGate {
                blockers: blockers.clone(),
                plugin: Some(plugin.into()),
                credential: Some("c1".into()),
                seen: Seen::default(),
            }
            .started()
        };
        let credential = CredentialGate {
            credential: "c1".into(),
            fingerprint: 1,
            refusals: refusals.clone(),
        };
        let call = gate("p1");
        // Another plugin using the same credential (a library's).
        let other_call = gate("p2");
        open(&blockers, sign_in("p1", Some("c1")));
        refusals.set_refused("c1", 1);
        let mut cleared = false;
        let closed = blockers.session_signed_in(
            "a.example",
            &["p1".to_string()],
            &["c1".to_string()],
            || {
                refusals.clear("c1");
                cleared = true;
            },
        );
        assert!(cleared);
        assert_eq!(closed.len(), 1);
        assert!(blockers.list().is_empty());
        // The 401s of calls made before come back: nothing opens, nothing is refused.
        let refused = (extism::Error::msg("session ended"), 401);
        for call in [&call, &other_call] {
            credential.after_call("site", &refused, Some(call));
            call.after_call(&refused);
        }
        assert!(blockers.list().is_empty());
        assert!(!refusals.is_refused("c1", 1));
        // A call made after it is refused, and opens the sign-in.
        let call = call.started();
        credential.after_call("site", &refused, Some(&call));
        call.after_call(&refused);
        assert!(refusals.is_refused("c1", 1));
        assert!(blockers.sign_in_blocking("p1").is_some());
        // A session signing no plugin in leaves sign-ins as they are.
        let before = blockers.seen();
        blockers.session_stored("a.example");
        assert!(blockers.sign_in_blocking("p1").is_some());
        assert!(blockers.open(sign_in("p3", None), before).is_some());
    }

    fn admin() -> ConnectedUser {
        ConnectedUser::ServerAdmin
    }

    async fn started() -> ModelController {
        let mc = ModelController::for_tests("library").await;
        mc.start_blockers().await.unwrap();
        mc
    }

    /// Waits until `runs` jobs were run again.
    async fn runs(mc: &ModelController, runs: usize) -> Vec<BlockedJob> {
        for _ in 0..200 {
            if mc.blockers.runs.lock().unwrap().len() >= runs {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        mc.blockers.runs.lock().unwrap().clone()
    }

    /// The first download failure told by an event, waiting for it.
    async fn failure(
        events: &mut tokio::sync::broadcast::Receiver<SseEvent>,
    ) -> Option<(String, String)> {
        for _ in 0..200 {
            while let Ok(event) = events.try_recv() {
                if let SseEvent::UploadProgress(message) = event
                    && let RsProgressType::Failed(failed) = message.progress.kind
                {
                    return Some((message.progress.id, failed));
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        None
    }

    fn download(principal: JobPrincipal) -> BlockedJob {
        let request = RsRequest {
            upload_id: Some("u1".into()),
            media_id: Some("m1".into()),
            ..RsRequest::from_url("https://a.example/file.jpg")
        };
        BlockedJob::Download {
            library: "library".into(),
            download: RsGroupDownload {
                requests: vec![request],
                ..Default::default()
            },
            principal,
        }
    }

    #[tokio::test]
    async fn blockers_are_written_through_and_loaded_again() {
        let mc = started().await;
        mc.wait_on(
            mc.blockers.seen(),
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "A"),
            check("f1"),
        );
        open(&mc.blockers, sign_in("p1", Some("c1")));
        mc.blockers_written().await;
        let stored = mc.store.get_blockers().await.unwrap();
        assert_eq!(stored.len(), 2);
        let waiting = stored
            .iter()
            .find(|b| b.need == verify("a.example"))
            .unwrap();
        assert_eq!(waiting.waiting[0].job, check("f1"));

        // At startup, what was stored is open again, with its work.
        let mc2 = ModelController::for_tests("library").await;
        let mc2 = ModelController {
            store: mc.store.clone(),
            ..mc2
        };
        mc2.start_blockers().await.unwrap();
        assert_eq!(mc2.blockers.list(), mc.blockers.list());
        assert!(mc2.blockers.is_waiting(&check("f1")));

        let id = mc.blockers.list()[0].id.clone();
        mc.dismiss_blocker(&id, &admin()).await.unwrap();
        mc.blockers_written().await;
        assert_eq!(mc.store.get_blockers().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn changes_are_told_to_admins_as_they_happen() {
        let mc = started().await;
        let mut events = mc.sse_tx.subscribe();
        let seen = mc.blockers.seen();
        mc.wait_on(
            seen,
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "A"),
            check("f1"),
        );
        mc.wait_on(
            seen,
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "B"),
            check("f2"),
        );
        // Already waiting: no change.
        mc.wait_on(
            seen,
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "B"),
            check("f2"),
        );
        let id = mc.blockers.list()[0].id.clone();
        mc.dismiss_blocker(&id, &admin()).await.unwrap();
        mc.blockers_written().await;
        let mut actions = vec![];
        while let Ok(event) = events.try_recv() {
            if let SseEvent::Blockers(message) = event {
                for blocker in message.blockers {
                    actions.push((blocker.action, blocker.blocker.waiting.len()));
                }
            }
        }
        assert_eq!(
            actions,
            vec![
                (ElementAction::Added, 1),
                (ElementAction::Updated, 2),
                (ElementAction::Deleted, 2),
            ]
        );
    }

    #[tokio::test]
    async fn a_check_coming_back_drops_the_session_of_its_domain() {
        let mc = started().await;
        mc.set_site_session(session("a.example"), &admin())
            .await
            .unwrap();
        mc.set_site_session(session("b.example"), &admin())
            .await
            .unwrap();
        // Storing a session solved nothing yet: no blocker was open.
        open(
            &mc.blockers,
            BlockerNeed::Verify {
                domain: "sub.a.example".into(),
                url: "https://sub.a.example/check".into(),
            },
        );
        mc.blockers_written().await;
        assert!(mc.site_sessions.for_url("https://a.example/").is_none());
        assert!(mc.site_sessions.for_url("https://b.example/").is_some());
        let stored = mc.store.get_site_sessions().await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].domain, "b.example");
    }

    #[tokio::test]
    async fn a_late_check_never_drops_a_session_stored_after_its_call_started() {
        let mc = started().await;
        mc.set_site_session(session("a.example"), &admin())
            .await
            .unwrap();
        // A call starts with the first session; a person stores a new one meanwhile.
        let call = mc.blockers.seen();
        let fresh = mc
            .set_site_session(
                SiteSession {
                    user_agent: "Browser/2".into(),
                    ..session("a.example")
                },
                &admin(),
            )
            .await
            .unwrap();
        // Its 428 comes back late: nothing opens, the new session stays.
        assert_eq!(mc.blockers.open(verify("a.example"), call), None);
        // The work that made the call runs again instead of waiting.
        mc.wait_on(
            call,
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "A"),
            check("f1"),
        );
        assert_eq!(runs(&mc, 1).await, vec![check("f1")]);
        mc.blockers_written().await;
        assert!(mc.blockers.list().is_empty());
        assert_eq!(mc.site_sessions.for_url("https://a.example/"), Some(fresh));
    }

    #[tokio::test]
    async fn a_session_stored_while_its_check_opens_is_kept() {
        let mc = started().await;
        mc.set_site_session(session("a.example"), &admin())
            .await
            .unwrap();
        // The check opens (the first session failed), and a new session is stored
        // before the change is written.
        open(&mc.blockers, verify("a.example"));
        let fresh = mc
            .set_site_session(
                SiteSession {
                    user_agent: "Browser/2".into(),
                    ..session("a.example")
                },
                &admin(),
            )
            .await
            .unwrap();
        mc.blockers_written().await;
        assert!(mc.blockers.list().is_empty());
        assert_eq!(mc.site_sessions.for_url("https://a.example/"), Some(fresh));
        assert_eq!(mc.store.get_site_sessions().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_session_stored_solves_the_checks_it_covers_and_restarts_their_work() {
        let mc = started().await;
        let seen = mc.blockers.seen();
        mc.wait_on(
            seen,
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "A"),
            check("f1"),
        );
        mc.wait_on(
            seen,
            verify("a.example"),
            work(BlockedWorkKind::QueueImport, "B"),
            queue_import("q1"),
        );
        mc.wait_on(
            seen,
            verify("b.example"),
            work(BlockedWorkKind::FollowCheck, "C"),
            check("f3"),
        );
        mc.blockers_written().await;
        mc.set_site_session(session("a.example"), &admin())
            .await
            .unwrap();
        let left = mc.blockers.list();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].need, verify("b.example"));
        // Its jobs run again in order, in the background.
        assert_eq!(runs(&mc, 2).await, vec![check("f1"), queue_import("q1")]);
        mc.blockers_written().await;
        assert_eq!(mc.store.get_blockers().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_www_session_never_solves_the_check_of_the_bare_domain() {
        let mc = started().await;
        open(&mc.blockers, verify("a.example"));
        // Its reads would never use it: the check stays open.
        mc.set_site_session(session("www.a.example"), &admin())
            .await
            .unwrap();
        assert_eq!(mc.blockers.list().len(), 1);
        mc.set_site_session(session("a.example"), &admin())
            .await
            .unwrap();
        assert!(mc.blockers.list().is_empty());
    }

    #[tokio::test]
    async fn a_credential_changed_solves_the_sign_ins_of_its_plugins() {
        use crate::model::credentials::{CredentialForAdd, CredentialForUpdate};
        let mc = started().await;
        let credential = mc
            .add_credential(
                CredentialForAdd {
                    name: "site".into(),
                    source: "plugin:site.wasm".into(),
                    kind: rs_plugin_common_interfaces::CredentialType::Token,
                    login: None,
                    password: Some("token".into()),
                    settings: serde_json::json!({}),
                    user_ref: None,
                    refresh_token: None,
                    expires: None,
                },
                &admin(),
            )
            .await
            .unwrap();
        mc.wait_on(
            mc.blockers.seen(),
            sign_in("p1", Some(&credential.id)),
            work(BlockedWorkKind::FollowCheck, "A"),
            check("f1"),
        );
        open(&mc.blockers, sign_in("p2", Some("other")));
        mc.update_credential(
            &credential.id,
            CredentialForUpdate {
                name: None,
                source: None,
                login: None,
                password: None,
                settings: None,
                user_ref: None,
                refresh_token: None,
                expires: None,
            },
            &admin(),
        )
        .await
        .unwrap();
        let left = mc.blockers.list();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].need, sign_in("p2", Some("other")));
        assert_eq!(runs(&mc, 1).await, vec![check("f1")]);
    }

    #[tokio::test]
    async fn a_plugin_given_a_credential_has_its_sign_in_done() {
        use crate::domain::plugin::{PluginForAdd, PluginForInsert};
        use crate::model::credentials::CredentialForAdd;
        let mc = started().await;
        mc.store
            .add_plugin(PluginForInsert {
                id: "p1".into(),
                plugin: PluginForAdd {
                    name: "Site".into(),
                    path: "site.wasm".into(),
                    capabilities: vec![],
                    repo: None,
                    repov: None,
                    version: 1,
                    description: String::new(),
                    credential_type: None,
                    settings: Default::default(),
                    libraries: vec![],
                    credential: None,
                    params: vec![],
                },
            })
            .await
            .unwrap();
        let credential = mc
            .add_credential(
                CredentialForAdd {
                    name: "site".into(),
                    source: "plugin:site.wasm".into(),
                    kind: rs_plugin_common_interfaces::CredentialType::Token,
                    login: None,
                    password: Some("token".into()),
                    settings: serde_json::json!({}),
                    user_ref: None,
                    refresh_token: None,
                    expires: None,
                },
                &admin(),
            )
            .await
            .unwrap();
        mc.wait_on(
            mc.blockers.seen(),
            sign_in("p1", None),
            work(BlockedWorkKind::FollowCheck, "A"),
            check("f-plugin-given"),
        );
        let patch = |body: serde_json::Value| serde_json::from_value(body).unwrap();
        // Removing its credential, or an empty one, is not giving one.
        for body in [
            serde_json::json!({"credential": credential.id, "removeCredential": true}),
            serde_json::json!({"credential": " "}),
            serde_json::json!({"name": "Site"}),
        ] {
            mc.update_plugin("p1", patch(body.clone()), &admin())
                .await
                .unwrap();
            assert_eq!(mc.blockers.list().len(), 1, "{body}");
        }
        mc.update_plugin(
            "p1",
            patch(serde_json::json!({"credential": credential.id})),
            &admin(),
        )
        .await
        .unwrap();
        assert!(mc.blockers.list().is_empty());
        assert_eq!(runs(&mc, 1).await, vec![check("f-plugin-given")]);
    }

    /// A plugin row `id` (its file `<id>.wasm`, enabled for `library`), with its loaded
    /// plugin declaring `domains`.
    async fn plugin_declaring(
        mc: &ModelController,
        id: &str,
        domains: &[&str],
        credential: Option<&str>,
    ) -> crate::domain::plugin::LoadedPlugin {
        use crate::domain::plugin::{LoadedPlugin, PluginForAdd, PluginForInsert};
        let filename = format!("{id}.wasm");
        mc.store
            .add_plugin(PluginForInsert {
                id: id.into(),
                plugin: PluginForAdd {
                    name: id.into(),
                    path: filename.clone(),
                    capabilities: vec![],
                    repo: None,
                    repov: None,
                    version: 1,
                    description: String::new(),
                    credential_type: None,
                    settings: Default::default(),
                    libraries: vec!["library".into()],
                    credential: credential.map(str::to_string),
                    params: vec![],
                },
            })
            .await
            .unwrap();
        let mut loaded =
            crate::plugins::taggers::loaded_plugin(crate::tools::tagging::BuiltinTagger::WdV3);
        loaded.infos.name = id.into();
        loaded.infos.domains = domains.iter().map(|domain| domain.to_string()).collect();
        let loaded = LoadedPlugin {
            path: std::path::PathBuf::from(&filename),
            filename,
            ..loaded
        };
        mc.plugin_manager.plugins.write().await.push(loaded.clone());
        loaded
    }

    async fn token_credential(mc: &ModelController) -> crate::domain::credential::Credential {
        use crate::model::credentials::CredentialForAdd;
        mc.add_credential(
            CredentialForAdd {
                name: "site".into(),
                source: "plugin:site.wasm".into(),
                kind: rs_plugin_common_interfaces::CredentialType::Token,
                login: None,
                password: Some("token".into()),
                settings: serde_json::json!({}),
                user_ref: None,
                refresh_token: None,
                expires: None,
            },
            &admin(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_session_stored_signs_in_the_plugins_declaring_its_domain() {
        let mc = started().await;
        for (id, domains) in [
            ("p-bare", &["a.example"][..]),
            ("p-www", &["www.a.example"][..]),
            ("p-other", &["other.example"][..]),
            ("p-none", &[][..]),
            ("p-parent", &["b.example"][..]),
        ] {
            plugin_declaring(&mc, id, domains, None).await;
            mc.wait_on(
                mc.blockers.seen(),
                sign_in(id, None),
                work(BlockedWorkKind::FollowCheck, id),
                check(&format!("f-{id}")),
            );
        }
        let open = |mc: &ModelController| -> Vec<String> {
            let mut open: Vec<String> = (mc.blockers.list().into_iter())
                .filter_map(|blocker| match blocker.need {
                    BlockerNeed::SignIn { plugin, .. } => Some(plugin),
                    _ => None,
                })
                .collect();
            open.sort();
            open
        };
        mc.set_site_session(session("a.example"), &admin())
            .await
            .unwrap();
        assert_eq!(open(&mc), ["p-none", "p-other", "p-parent"]);
        let mut ran = runs(&mc, 2).await;
        ran.sort_by_key(|job| format!("{job:?}"));
        assert_eq!(ran, vec![check("f-p-bare"), check("f-p-www")]);
        // A session of a subdomain of what a plugin declares reaches its calls too.
        mc.set_site_session(session("www.b.example"), &admin())
            .await
            .unwrap();
        assert_eq!(open(&mc), ["p-none", "p-other"]);
        assert_eq!(runs(&mc, 3).await.len(), 3);
        mc.blockers_written().await;
        assert_eq!(mc.store.get_blockers().await.unwrap().len(), 2);

        // Removing a session changes nothing: the next 401 opens the sign-in again.
        mc.remove_site_session("a.example", &admin()).await.unwrap();
        assert_eq!(open(&mc), ["p-none", "p-other"]);
        open_sign_in_after_call(&mc, "p-bare");
        assert_eq!(open(&mc), ["p-bare", "p-none", "p-other"]);
    }

    /// A call of the plugin `id` started now answering 401.
    fn open_sign_in_after_call(mc: &ModelController, id: &str) {
        BlockerGate {
            blockers: mc.blockers.clone(),
            plugin: Some(id.into()),
            credential: None,
            seen: Seen::default(),
        }
        .started()
        .after_call(&(extism::Error::msg("sign in"), 401));
    }

    #[tokio::test]
    async fn a_session_signs_in_the_credentials_its_plugins_store_libraries_with() {
        let mc = started().await;
        let row = token_credential(&mc).await;
        let storage = token_credential(&mc).await;
        let unrelated = token_credential(&mc).await;
        plugin_declaring(&mc, "p-storage", &["a.example"], Some(&row.id)).await;
        plugin_declaring(&mc, "p-elsewhere", &["other.example"], None).await;
        for (id, plugin, credential) in [
            ("stored", "p-storage", &storage),
            ("elsewhere", "p-elsewhere", &unrelated),
        ] {
            mc.store
                .add_library(crate::domain::library::ServerLibrary {
                    root: Some(format!("/{id}")),
                    id: id.into(),
                    name: id.into(),
                    plugin: Some(plugin.into()),
                    credentials: Some(credential.id.clone()),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        let (plugins, mut credentials) = mc.plugins_signed_in_by("a.example").await;
        assert_eq!(plugins, ["p-storage"]);
        credentials.sort();
        let mut expected = vec![row.id.clone(), storage.id.clone()];
        expected.sort();
        // The library it stores calls with its own credential: signed in again too.
        assert_eq!(credentials, expected);
    }

    #[tokio::test]
    async fn a_session_stored_clears_the_refused_credential_of_the_plugins_it_signs_in() {
        use crate::plugins::credentials::fingerprint;
        let mc = started().await;
        let credential = token_credential(&mc).await;
        let other = token_credential(&mc).await;
        let loaded = plugin_declaring(&mc, "p-refused", &["a.example"], Some(&credential.id)).await;
        plugin_declaring(&mc, "p-elsewhere", &["other.example"], Some(&other.id)).await;
        let refusals = mc.plugin_manager.credential_refusals.clone();
        for refused in [&credential, &other] {
            mc.store
                .set_credential_refused(&refused.id, 5, "session ended".into())
                .await
                .unwrap();
            refusals.set_refused(&refused.id, fingerprint(refused));
        }
        mc.refresh_library_sign_ins().await;
        assert_eq!(mc.library_sign_ins.of("library").len(), 2);
        open(&mc.blockers, sign_in("p-refused", Some(&credential.id)));
        // A call made with it before the session: its 401 comes back after.
        let with = crate::domain::plugin::PluginWithCredential {
            plugin: mc.store.get_plugin("p-refused").await.unwrap().unwrap(),
            credential: Some(credential.clone()),
        };
        let call = mc.plugin_manager.for_call(&loaded, &with);
        let call_blockers = call.blockers.as_ref().unwrap().started();

        mc.set_site_session(session("www.a.example"), &admin())
            .await
            .unwrap();
        assert!(mc.blockers.list().is_empty());
        assert!(!refusals.is_refused(&credential.id, fingerprint(&credential)));
        let stored = mc
            .store
            .get_credential(&credential.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((stored.refused, stored.refused_reason), (None, None));
        let sign_ins = mc.library_sign_ins.of("library");
        assert_eq!(sign_ins.len(), 1);
        assert_eq!(sign_ins[0].plugin, "p-elsewhere");
        // The other plugin's credential stays refused.
        assert!(refusals.is_refused(&other.id, fingerprint(&other)));
        let stored = mc.store.get_credential(&other.id).await.unwrap().unwrap();
        assert_eq!(stored.refused, Some(5));

        // The stale 401: nothing refused again, nothing opened.
        let refused = (extism::Error::msg("session ended"), 401);
        (call.credential.as_ref().unwrap()).after_call("site", &refused, Some(&call_blockers));
        call_blockers.after_call(&refused);
        assert!(!refusals.is_refused(&credential.id, fingerprint(&credential)));
        assert!(mc.blockers.list().is_empty());
    }

    #[tokio::test]
    async fn waiting_after_a_solve_runs_again_and_after_a_dismissal_fails() {
        let mc = started().await;
        let store = mc.store.get_library_store("library").unwrap();
        store
            .add_person_queued(vec![PersonQueued {
                id: "q-blocker-dismissed".into(),
                person: "p1".into(),
                follow: "f-blocker-dismissed".into(),
                plugin: "plugin".into(),
                key: "https://a.example/post/1".into(),
                found: 1,
                ..Default::default()
            }])
            .await
            .unwrap();
        // A work met the check, which was solved before it waited on it.
        let seen = mc.blockers.seen();
        let id = open(&mc.blockers, verify("a.example"));
        mc.set_site_session(session("a.example"), &admin())
            .await
            .unwrap();
        let joined = mc.wait_on(
            seen,
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "A"),
            check("f-blocker-dismissed"),
        );
        assert_eq!(joined, Joined::Closed(Closed::Solved));
        assert_eq!(runs(&mc, 1).await, vec![check("f-blocker-dismissed")]);
        assert!(mc.blockers.list().is_empty());
        assert!(mc.dismiss_blocker(&id, &admin()).await.is_err());

        // Another met a sign-in dismissed before it waited: it fails, nothing reopens.
        let seen = mc.blockers.seen();
        let id = open(&mc.blockers, sign_in("p1", None));
        mc.dismiss_blocker(&id, &admin()).await.unwrap();
        let joined = mc.wait_on(
            seen,
            sign_in("p1", None),
            work(BlockedWorkKind::QueueImport, "A post"),
            queue_import("q-blocker-dismissed"),
        );
        assert_eq!(joined, Joined::Closed(Closed::Dismissed));
        let mut failed = None;
        for _ in 0..200 {
            failed = store
                .get_person_queued(vec!["q-blocker-dismissed".into()])
                .await
                .unwrap()
                .pop()
                .and_then(|item| item.last_error);
            if failed.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            failed.as_deref(),
            Some("Dismissed: Waiting for a sign-in for the plugin p1")
        );
        assert!(mc.blockers.list().is_empty());
        assert_eq!(mc.blockers.runs.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn dismissing_fails_queue_imports_and_follow_checks() {
        let mc = started().await;
        let store = mc.store.get_library_store("library").unwrap();
        store
            .add_person_queued(vec![PersonQueued {
                id: "q-dismissing".into(),
                person: "p1".into(),
                follow: "f-dismissing".into(),
                plugin: "plugin".into(),
                key: "https://a.example/post/1".into(),
                found: 1,
                ..Default::default()
            }])
            .await
            .unwrap();
        store
            .add_person_follow(
                crate::model::store::sql::library::person_follows::StoredPersonFollow {
                    follow: PersonFollow {
                        id: "f-dismissing".into(),
                        person: "p1".into(),
                        plugin: "plugin".into(),
                        created: 1,
                        ..Default::default()
                    },
                    next_check: 0,
                    started: true,
                },
            )
            .await
            .unwrap();
        let seen = mc.blockers.seen();
        mc.wait_on(
            seen,
            verify("a.example"),
            work(BlockedWorkKind::QueueImport, "A post"),
            queue_import("q-dismissing"),
        );
        mc.wait_on(
            seen,
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "A"),
            check("f-dismissing"),
        );
        let id = mc.blockers.list()[0].id.clone();
        mc.dismiss_blocker(&id, &admin()).await.unwrap();
        let mut done = (None, 0);
        for _ in 0..200 {
            let item = store
                .get_person_queued(vec!["q-dismissing".into()])
                .await
                .unwrap();
            let follow = store
                .get_person_follow("f-dismissing")
                .await
                .unwrap()
                .unwrap();
            done = (item[0].last_error.clone(), follow.follow.failures);
            if done.0.is_some() && done.1 > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let message = "Dismissed: Waiting for an anti-bot check on a.example";
        assert_eq!(done, (Some(message.to_string()), 1));
        let follow = store
            .get_person_follow("f-dismissing")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(follow.follow.last_error.as_deref(), Some(message));
        assert!(follow.next_check > now().timestamp_millis());
        // Checked since: a second dismissal counts no other failure.
        mc.fail_waiting_check("library", "f-dismissing", message)
            .await
            .unwrap();
        let follow = store
            .get_person_follow("f-dismissing")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(follow.follow.failures, 1);
        assert!(mc.blockers.runs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_dismissed_download_fails_as_it_did_before() {
        let mc = started().await;
        let mut events = mc.sse_tx.subscribe();
        mc.wait_on(
            mc.blockers.seen(),
            verify("a.example"),
            work(BlockedWorkKind::Download, "file.jpg"),
            download(JobPrincipal::ServerAdmin),
        );
        let id = mc.blockers.list()[0].id.clone();
        let dismissed = mc.dismiss_blocker(&id, &admin()).await.unwrap();
        assert_eq!(dismissed.waiting.len(), 1);
        assert!(mc.blockers.list().is_empty());
        let (upload, message) = failure(&mut events).await.expect("a failure event");
        assert_eq!(upload, "u1");
        assert!(message.contains("anti-bot check on a.example"), "{message}");
        // Nothing was run again.
        assert!(mc.blockers.runs.lock().unwrap().is_empty());
        let missing = mc.dismiss_blocker(&id, &admin()).await.unwrap_err();
        assert_eq!(
            missing.client_status_and_error().0,
            hyper::StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn a_download_runs_again_only_as_a_user_still_allowed_to_add() {
        let mc = started().await;
        let mut events = mc.sse_tx.subscribe();
        let key = |id: &str, library: &str, expiry: Option<i64>| UploadKey {
            id: id.into(),
            library: library.into(),
            expiry,
            tags: false,
            people: false,
        };
        mc.store
            .add_upload_key(key("k-valid", "library", None))
            .await
            .unwrap();
        mc.store
            .add_upload_key(key("k-expired", "library", Some(1)))
            .await
            .unwrap();
        mc.store
            .add_upload_key(key("k-other", "other", None))
            .await
            .unwrap();
        mc.store
            .add_user(ServerUser {
                id: "reader".into(),
                name: "reader".into(),
                role: UserRole::Read,
                preferences: Default::default(),
                libraries: vec![],
            })
            .await
            .unwrap();
        for (principal, allowed) in [
            (JobPrincipal::ServerAdmin, true),
            (
                JobPrincipal::UploadKey {
                    id: "k-valid".into(),
                },
                true,
            ),
            (
                JobPrincipal::UploadKey {
                    id: "k-expired".into(),
                },
                false,
            ),
            (
                JobPrincipal::UploadKey {
                    id: "k-other".into(),
                },
                false,
            ),
            (
                JobPrincipal::UploadKey {
                    id: "k-gone".into(),
                },
                false,
            ),
            (JobPrincipal::User { id: "gone".into() }, false),
            (
                JobPrincipal::User {
                    id: "reader".into(),
                },
                false,
            ),
        ] {
            mc.run_blocked_job(download(principal.clone())).await;
            let failed = match allowed {
                true => None,
                false => failure(&mut events).await,
            };
            while events.try_recv().is_ok() {}
            assert_eq!(
                failed,
                (!allowed).then(|| (
                    "u1".to_string(),
                    "Its user may no longer add to this library".to_string()
                )),
                "{principal:?}"
            );
        }
        // Who a download runs as is stored, never the user's whole record.
        assert_eq!(
            JobPrincipal::of(&ConnectedUser::UploadKey(key("k1", "library", None))),
            Some(JobPrincipal::UploadKey { id: "k1".into() })
        );
        assert_eq!(
            JobPrincipal::of(&ConnectedUser::Guest(Default::default())),
            None
        );
        let job = serde_json::to_value(download(JobPrincipal::User { id: "u".into() })).unwrap();
        assert_eq!(
            job["principal"],
            serde_json::json!({"type": "user", "id": "u"})
        );
    }

    #[tokio::test]
    async fn only_admins_reach_blockers() {
        use crate::{
            model::users::GuestUser,
            tools::auth::{ClaimsLocal, ClaimsLocalType},
        };
        let mc = started().await;
        let id = open(&mc.blockers, verify("a.example"));
        let writer = ConnectedUser::Server(ServerUser {
            id: "w".into(),
            name: "w".into(),
            role: UserRole::Write,
            preferences: Default::default(),
            libraries: vec![],
        });
        let file_share = ConnectedUser::Share(ClaimsLocal {
            cr: "c".into(),
            kind: ClaimsLocalType::File("library".into(), "media".into()),
            exp: u64::MAX,
        });
        for user in [
            writer,
            file_share,
            ConnectedUser::Guest(GuestUser::default()),
        ] {
            assert!(mc.get_blockers(&user).await.is_err());
            assert!(mc.dismiss_blocker(&id, &user).await.is_err());
            assert!(
                !SseEvent::Blockers(BlockersMessage { blockers: vec![] }).should_send_to(&user)
            );
        }
        assert_eq!(mc.get_blockers(&admin()).await.unwrap().len(), 1);
        assert!(SseEvent::Blockers(BlockersMessage { blockers: vec![] }).should_send_to(&admin()));
    }
}
