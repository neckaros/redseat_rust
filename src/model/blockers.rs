//! Blockers: what only a person can do before some of the server's work can go on, an
//! anti-bot check on a site ([`BlockerNeed::Verify`]) or a sign-in for a plugin
//! ([`BlockerNeed::SignIn`]), with the work waiting on it. See `docs/PLUGINS.md`
//! "Blockers" and `docs/SSE.md` "Blockers".
//!
//! One signal says work met one: an error carrying its need ([`Error::Blocked`]), or a
//! request waiting for a person to pass a check ([`blocker_need`] reads both). It comes
//! from few places: request processing answering `requireUser` + `verify`, a plugin
//! call answering 401 (a sign-in) or 428 (a check, its URL as message, gallery-dl's
//! challenge pages too), and the reads and calls stopped at once while a blocker is
//! open ([`Blockers::verify_blocking`], [`Blockers::sign_in_blocking`]).
//!
//! The open blockers ([`Blockers`]) are kept in memory, read by every request the
//! server makes, and in the server database (`Blockers` table), written by one task in
//! the order of the changes, which also tells the admins (`blockers` event) and drops
//! the site session a check came back on. Each waiting entry holds what people see of
//! the work ([`BlockedWork`]) and what runs it again ([`BlockedJob`]): solving a
//! blocker (a session stored for its domain, its credential changed, a credential
//! given to its plugin) closes it and runs its jobs again in the background, in order;
//! dismissing it fails them as they failed before blockers.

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
    site_sessions::host_of,
    users::{ConnectedUser, UserRole},
};

/// The code a plugin answers when the site wants an anti-bot check, the check's URL as
/// its message.
pub const CHECK_REQUIRED: i32 = 428;

/// What runs a waiting work again, through the same code as the first time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum BlockedJob {
    /// Nothing: the client asks again (a person's search, told by the blocker's close).
    None,
    /// A download into a library, its medias' ids given already
    /// (`ModelController::download_given`), as `user`.
    Download {
        library: String,
        download: RsGroupDownload,
        user: ConnectedUser,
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

/// What one need is: one open blocker each.
pub fn need_key(need: &BlockerNeed) -> String {
    match need {
        BlockerNeed::Verify { domain, .. } => format!("verify:{domain}"),
        BlockerNeed::SignIn { plugin, .. } => format!("signIn:{plugin}"),
    }
}

/// The domain of a check: its URL's host, without a leading `www.`.
pub fn check_domain(url: &str) -> Option<String> {
    let host = host_of(url)?;
    Some(host.strip_prefix("www.").unwrap_or(&host).to_string())
}

/// Whether `host` is `domain` or one of its subdomains.
fn covers(domain: &str, host: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// Whether a session of `session_domain` solves a check of `domain`: the session's
/// domain (without `www.`) is it or a parent of it.
pub fn session_solves(session_domain: &str, domain: &str) -> bool {
    let session = session_domain
        .strip_prefix("www.")
        .unwrap_or(session_domain);
    covers(session, domain)
}

/// The check at `url` (an http or https URL), as a need.
pub fn verify_need(url: &str) -> Option<BlockerNeed> {
    let url = url.trim();
    let parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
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
fn request_check(request: &RsRequest) -> Option<BlockerNeed> {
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

/// A change of the open blockers, for the task writing them (see the module).
#[derive(Debug)]
pub enum BlockerChange {
    Changed(ElementAction, StoredBlocker),
    /// Answered once every change before it is written. For tests.
    #[cfg(test)]
    Flush(tokio::sync::oneshot::Sender<()>),
}

/// The open blockers, by need, shared by every clone.
#[derive(Debug, Clone, Default)]
pub struct Blockers {
    open: Arc<RwLock<HashMap<String, StoredBlocker>>>,
    /// Who writes and tells each change (the `ModelController`).
    listener: Arc<OnceLock<UnboundedSender<BlockerChange>>>,
    /// The jobs run again, recorded instead of run. For tests.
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

    /// Told with the lock held: the listener gets the changes in their order.
    fn notify(&self, action: ElementAction, blocker: &StoredBlocker) {
        if let Some(listener) = self.listener.get() {
            let _ = listener.send(BlockerChange::Changed(action, blocker.clone()));
        }
    }

    /// The open blockers, oldest first.
    pub fn list(&self) -> Vec<Blocker> {
        let open = self.open.read().unwrap_or_else(|e| e.into_inner());
        let mut blockers: Vec<Blocker> = open.values().map(StoredBlocker::public).collect();
        blockers.sort_by(|a, b| a.opened.cmp(&b.opened).then(a.id.cmp(&b.id)));
        blockers
    }

    /// The blocker of the need, opened when there is none: its id.
    pub fn open(&self, need: BlockerNeed) -> String {
        self.change(need, None)
    }

    /// Adds the work to the blocker of the need (opened when there is none), unless
    /// the same job (the same work, for one without job) waits already: its id.
    pub fn join(&self, need: BlockerNeed, work: BlockedWork, job: BlockedJob) -> String {
        self.change(need, Some(Waiting { work, job }))
    }

    fn change(&self, need: BlockerNeed, waiting: Option<Waiting>) -> String {
        let mut open = self.open.write().unwrap_or_else(|e| e.into_inner());
        let key = need_key(&need);
        match open.get_mut(&key) {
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
                        self.notify(ElementAction::Updated, blocker);
                    }
                }
                blocker.id.clone()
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
                self.notify(ElementAction::Added, &blocker);
                let id = blocker.id.clone();
                open.insert(key, blocker);
                id
            }
        }
    }

    /// The open check covering the host of `url`: reads and calls to it wait for it.
    pub fn verify_blocking(&self, url: &str) -> Option<BlockerNeed> {
        let host = host_of(url)?;
        let open = self.open.read().unwrap_or_else(|e| e.into_inner());
        open.values()
            .map(|blocker| &blocker.need)
            .find(
                |need| matches!(need, BlockerNeed::Verify { domain, .. } if covers(domain, &host)),
            )
            .cloned()
    }

    /// The open sign-in of the plugin.
    pub fn sign_in_blocking(&self, plugin: &str) -> Option<BlockerNeed> {
        let open = self.open.read().unwrap_or_else(|e| e.into_inner());
        open.get(&format!("signIn:{plugin}"))
            .map(|blocker| blocker.need.clone())
    }

    /// Whether the job waits on an open blocker: it isn't started again meanwhile.
    pub fn is_waiting(&self, job: &BlockedJob) -> bool {
        let open = self.open.read().unwrap_or_else(|e| e.into_inner());
        open.values()
            .any(|blocker| blocker.waiting.iter().any(|waiting| &waiting.job == job))
    }

    /// Closes the blockers `closes` picks: those closed.
    pub fn close(&self, closes: impl Fn(&StoredBlocker) -> bool) -> Vec<StoredBlocker> {
        let mut open = self.open.write().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<String> = open
            .iter()
            .filter(|(_, blocker)| closes(blocker))
            .map(|(key, _)| key.clone())
            .collect();
        let mut closed: Vec<StoredBlocker> =
            keys.iter().filter_map(|key| open.remove(key)).collect();
        closed.sort_by(|a, b| a.opened.cmp(&b.opened));
        for blocker in &closed {
            self.notify(ElementAction::Deleted, blocker);
        }
        closed
    }

    fn replace_all(&self, blockers: Vec<StoredBlocker>) {
        *self.open.write().unwrap_or_else(|e| e.into_inner()) = blockers
            .into_iter()
            .map(|blocker| (need_key(&blocker.need), blocker))
            .collect();
    }

    /// Records the job instead of running it: true. For tests.
    #[cfg(test)]
    fn record_run(&self, job: &BlockedJob) -> bool {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(job.clone());
        true
    }
}

/// What a plugin call resolved for a work (`PluginManager::for_call`) knows to open and
/// honor blockers: a 401 opens the plugin's sign-in, a 428 a check; while the plugin's
/// sign-in is open and it has no credential, its calls answer 401 at once (one with a
/// credential refused is stopped by its refusal, see `plugins::credentials`).
#[derive(Debug, Clone)]
pub struct BlockerGate {
    pub blockers: Blockers,
    /// The plugin's id (its plugin row).
    pub plugin: String,
    /// The id of the credential the call is made with.
    pub credential: Option<String>,
}

impl BlockerGate {
    /// The answer of a call blocked at once, the plugin not run.
    pub fn blocked_error(&self, plugin_name: &str) -> Option<(extism::Error, i32)> {
        if self.credential.is_some() {
            return None;
        }
        self.blockers.sign_in_blocking(&self.plugin).map(|_| {
            (
                extism::Error::msg(format!("sign in: {plugin_name} has no credential")),
                crate::plugins::credentials::CREDENTIAL_REFUSED,
            )
        })
    }

    /// Opens the blocker a failed call needs a person for.
    pub fn after_call(&self, error: &(extism::Error, i32)) {
        if let Some(need) = plugin_need(
            &self.plugin,
            self.credential.as_deref(),
            error.1,
            &error.0.to_string(),
        ) {
            self.blockers.open(need);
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
        let (action, blocker) = match change {
            BlockerChange::Changed(action, blocker) => (action, blocker),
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
        if let (ElementAction::Added, BlockerNeed::Verify { url, .. }) = (&action, &blocker.need) {
            self.drop_site_session_for(url).await;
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

    /// The work joins the blocker of the need (opened when there is none).
    pub fn wait_on(&self, need: BlockerNeed, work: BlockedWork, job: BlockedJob) {
        self.blockers.join(need, work, job);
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
        let closed = self.blockers.close(|blocker| blocker.id == id);
        let Some(blocker) = closed.into_iter().next() else {
            return Err(Error::NotFound(format!("No blocker {id}")));
        };
        let mc = self.clone();
        let dismissed = blocker.clone();
        tokio::spawn(async move {
            let message = format!("Dismissed: {}", waiting_message(&dismissed.need));
            for waiting in dismissed.waiting {
                mc.fail_blocked_job(waiting.job, &message).await;
            }
        });
        Ok(blocker.public())
    }

    /// Closes the blockers `solved` picks, done by a person, and runs their waiting
    /// jobs again in the background: in order, one at a time for each blocker.
    pub(super) fn solve_blockers(&self, solved: impl Fn(&StoredBlocker) -> bool) {
        for blocker in self.blockers.close(solved) {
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

    /// Runs a waiting job again, as the work first ran. Meeting a blocker again, it
    /// joins it again.
    async fn run_blocked_job(&self, job: BlockedJob) {
        #[cfg(test)]
        if self.blockers.record_run(&job) {
            return;
        }
        let result = match job {
            BlockedJob::None => Ok(()),
            BlockedJob::Download {
                library,
                download,
                user,
            } => self
                .download_given(&library, download, &user)
                .await
                .map(|_| ()),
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

    #[test]
    fn needs_have_one_key_each() {
        assert_eq!(need_key(&verify("a.example")), "verify:a.example");
        assert_eq!(need_key(&sign_in("p1", Some("c1"))), "signIn:p1");
        assert_eq!(need_key(&sign_in("p1", None)), "signIn:p1");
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
        assert_eq!(verify_need("not a url"), None);
        assert_eq!(verify_need("ftp://a.example/"), None);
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
        let id = blockers.open(verify("a.example"));
        // The same need is the same blocker, whatever its URL.
        let other_url = BlockerNeed::Verify {
            domain: "a.example".into(),
            url: "https://a.example/other".into(),
        };
        assert_eq!(
            blockers.join(
                other_url,
                work(BlockedWorkKind::FollowCheck, "A"),
                check("f1")
            ),
            id
        );
        assert_eq!(
            blockers.join(
                verify("a.example"),
                work(BlockedWorkKind::AutoImport, "A"),
                check("f1")
            ),
            id
        );
        blockers.join(
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "B"),
            check("f2"),
        );
        // Works without job are told apart by what they are.
        let search = work(BlockedWorkKind::PersonSearch, "A");
        blockers.join(verify("a.example"), search.clone(), BlockedJob::None);
        blockers.join(verify("a.example"), search, BlockedJob::None);
        blockers.join(
            verify("a.example"),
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
        assert_ne!(blockers.open(sign_in("p1", None)), id);
        assert_eq!(blockers.list().len(), 2);
    }

    #[test]
    fn an_open_check_blocks_its_domain_and_subdomains() {
        let blockers = Blockers::default();
        blockers.open(verify("a.example"));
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
        blockers.open(sign_in("p1", None));
        assert!(blockers.sign_in_blocking("p1").is_some());
        assert!(blockers.sign_in_blocking("p2").is_none());
    }

    #[test]
    fn a_session_solves_the_checks_of_its_domain() {
        assert!(session_solves("a.example", "a.example"));
        assert!(session_solves("www.a.example", "a.example"));
        assert!(session_solves("a.example", "sub.a.example"));
        assert!(!session_solves("sub.a.example", "a.example"));
        assert!(!session_solves("xa.example", "a.example"));
    }

    #[test]
    fn a_plugin_without_credential_waiting_for_a_sign_in_answers_at_once() {
        let blockers = Blockers::default();
        let gate = BlockerGate {
            blockers: blockers.clone(),
            plugin: "p1".into(),
            credential: None,
        };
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

    fn admin() -> ConnectedUser {
        ConnectedUser::ServerAdmin
    }

    async fn started() -> ModelController {
        let mc = ModelController::for_tests("library").await;
        mc.start_blockers().await.unwrap();
        mc
    }

    #[tokio::test]
    async fn blockers_are_written_through_and_loaded_again() {
        let mc = started().await;
        mc.wait_on(
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "A"),
            check("f1"),
        );
        mc.blockers.open(sign_in("p1", Some("c1")));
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
        mc.wait_on(
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "A"),
            check("f1"),
        );
        mc.wait_on(
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "B"),
            check("f2"),
        );
        // Already waiting: no change.
        mc.wait_on(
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
        let session = SiteSession {
            domain: "a.example".into(),
            user_agent: "Browser/1".into(),
            cookies: vec![],
            stored: 0,
        };
        mc.set_site_session(session.clone(), &admin())
            .await
            .unwrap();
        let other = SiteSession {
            domain: "b.example".into(),
            ..session
        };
        mc.set_site_session(other, &admin()).await.unwrap();
        // Storing a session solved nothing yet: no blocker was open.
        mc.blockers.open(BlockerNeed::Verify {
            domain: "sub.a.example".into(),
            url: "https://sub.a.example/check".into(),
        });
        mc.blockers_written().await;
        assert!(mc.site_sessions.for_url("https://a.example/").is_none());
        assert!(mc.site_sessions.for_url("https://b.example/").is_some());
        let stored = mc.store.get_site_sessions().await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].domain, "b.example");
    }

    #[tokio::test]
    async fn a_session_stored_solves_the_checks_it_covers_and_restarts_their_work() {
        let mc = started().await;
        mc.wait_on(
            verify("a.example"),
            work(BlockedWorkKind::FollowCheck, "A"),
            check("f1"),
        );
        mc.wait_on(
            verify("a.example"),
            work(BlockedWorkKind::QueueImport, "B"),
            BlockedJob::QueueImport {
                library: "library".into(),
                item: "q1".into(),
            },
        );
        mc.wait_on(
            verify("b.example"),
            work(BlockedWorkKind::FollowCheck, "C"),
            check("f3"),
        );
        mc.blockers_written().await;
        mc.set_site_session(
            SiteSession {
                domain: "www.a.example".into(),
                user_agent: "Browser/1".into(),
                cookies: vec![],
                stored: 0,
            },
            &admin(),
        )
        .await
        .unwrap();
        let left = mc.blockers.list();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].need, verify("b.example"));
        // Its jobs run again in order, in the background.
        for _ in 0..100 {
            if mc.blockers.runs.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            *mc.blockers.runs.lock().unwrap(),
            vec![
                check("f1"),
                BlockedJob::QueueImport {
                    library: "library".into(),
                    item: "q1".into(),
                },
            ]
        );
        mc.blockers_written().await;
        assert_eq!(mc.store.get_blockers().await.unwrap().len(), 1);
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
            sign_in("p1", Some(&credential.id)),
            work(BlockedWorkKind::FollowCheck, "A"),
            check("f1"),
        );
        mc.blockers.open(sign_in("p2", Some("other")));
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
        for _ in 0..100 {
            if !mc.blockers.runs.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(*mc.blockers.runs.lock().unwrap(), vec![check("f1")]);
    }

    #[tokio::test]
    async fn a_dismissed_download_fails_as_it_did_before() {
        let mc = started().await;
        let mut events = mc.sse_tx.subscribe();
        let request = RsRequest {
            upload_id: Some("u1".into()),
            media_id: Some("m1".into()),
            ..RsRequest::from_url("https://a.example/file.jpg")
        };
        mc.wait_on(
            verify("a.example"),
            work(BlockedWorkKind::Download, "file.jpg"),
            BlockedJob::Download {
                library: "library".into(),
                download: RsGroupDownload {
                    requests: vec![request],
                    ..Default::default()
                },
                user: admin(),
            },
        );
        let id = mc.blockers.list()[0].id.clone();
        let dismissed = mc.dismiss_blocker(&id, &admin()).await.unwrap();
        assert_eq!(dismissed.waiting.len(), 1);
        assert!(mc.blockers.list().is_empty());
        let mut failed = None;
        for _ in 0..100 {
            while let Ok(event) = events.try_recv() {
                if let SseEvent::UploadProgress(message) = event {
                    failed = Some(message);
                }
            }
            if failed.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let failed = failed.expect("a failure event");
        assert_eq!(failed.progress.id, "u1");
        assert_eq!(failed.progress.media.as_deref(), Some("m1"));
        assert!(matches!(
            failed.progress.kind,
            rs_plugin_common_interfaces::domain::progress::RsProgressType::Failed(ref message)
                if message.contains("anti-bot check on a.example")
        ));
        // Nothing was run again.
        assert!(mc.blockers.runs.lock().unwrap().is_empty());
        let missing = mc.dismiss_blocker(&id, &admin()).await.unwrap_err();
        assert_eq!(
            missing.client_status_and_error().0,
            hyper::StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn only_admins_reach_blockers() {
        use crate::{
            model::users::{GuestUser, ServerUser},
            tools::auth::{ClaimsLocal, ClaimsLocalType},
        };
        let mc = started().await;
        let id = mc.blockers.open(verify("a.example"));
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
