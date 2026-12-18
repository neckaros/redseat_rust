//! Sites' sessions: for a site that answers automated clients with an anti-bot check,
//! the cookies a browser got by passing it and that browser's exact user agent
//! ([`SiteSession`]), one per domain. Kept in memory ([`SiteSessions`], read by every
//! request the server makes) and in the server database, written through on every
//! change. Used for the domain and its subdomains, the longest domain winning
//! ([`SiteSessions::for_url`]); [`with_site_session`] is what a request to such a
//! host gets. See `docs/PLUGINS.md` "Site sessions".

use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{Arc, LazyLock, RwLock},
};

use rs_plugin_common_interfaces::request::{RsCookie, RsRequest};

use crate::{domain::blocker::SiteSession, tools::clock::now};

use super::{
    ModelController,
    blockers::{Seen, session_reaches},
    error::{Error, Result},
    plugins::PluginQuery,
    users::{ConnectedUser, UserRole},
};

/// The sessions by domain, shared by every clone.
#[derive(Debug, Clone, Default)]
pub struct SiteSessions {
    sessions: Arc<RwLock<HashMap<String, SiteSession>>>,
    /// Held by a change from its database write to its memory write: memory and
    /// database never end up with different values.
    changes: Arc<tokio::sync::Mutex<()>>,
}

/// The server's sessions: one set for the server, reached also by the reads that have
/// no `ModelController` at hand ([`with_site_session`]).
static SERVER_SESSIONS: LazyLock<SiteSessions> = LazyLock::new(SiteSessions::default);

impl SiteSessions {
    /// The server's sessions (the controller's and the plugins').
    pub fn server() -> SiteSessions {
        SERVER_SESSIONS.clone()
    }

    /// Every session, by domain.
    pub fn list(&self) -> Vec<SiteSession> {
        let mut sessions: Vec<SiteSession> = self
            .sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        sessions.sort_by(|a, b| a.domain.cmp(&b.domain));
        sessions
    }

    /// The session of the host of `url` (a URL, or a bare host): the one of the host
    /// itself or of its closest parent domain (`a.b.example` takes `b.example`'s,
    /// never `xb.example`'s).
    /// An IP address (v4, or a bracketed v6) has no parent domain: only its own session.
    pub fn for_url(&self, url: &str) -> Option<SiteSession> {
        let host = host_of(url)?;
        let sessions = self.sessions.read().unwrap_or_else(|e| e.into_inner());
        if sessions.is_empty() {
            return None;
        }
        if is_ip_host(&host) {
            return sessions.get(&host).cloned();
        }
        let mut domain = host.as_str();
        loop {
            if let Some(session) = sessions.get(domain) {
                return Some(session.clone());
            }
            domain = domain.split_once('.')?.1;
        }
    }

    fn replace_all(&self, sessions: Vec<SiteSession>) {
        *self.sessions.write().unwrap_or_else(|e| e.into_inner()) = sessions
            .into_iter()
            .map(|session| (session.domain.clone(), session))
            .collect();
    }

    /// Adds a session as it is, no database, until the guard returned is dropped. For
    /// tests of the reads only: the server's sessions are shared by every test.
    #[cfg(test)]
    #[must_use = "the session is removed when the guard is dropped"]
    pub(crate) fn insert_for_tests(&self, session: SiteSession) -> TestSessionGuard {
        let domain = session.domain.clone();
        self.insert(session);
        TestSessionGuard {
            sessions: self.clone(),
            domain,
        }
    }

    fn insert(&self, session: SiteSession) {
        self.sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.domain.clone(), session);
    }

    fn remove(&self, domain: &str) -> Option<SiteSession> {
        self.sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(domain)
    }
}

/// A session added by [`SiteSessions::insert_for_tests`], removed when dropped.
#[cfg(test)]
pub(crate) struct TestSessionGuard {
    sessions: SiteSessions,
    domain: String,
}

#[cfg(test)]
impl Drop for TestSessionGuard {
    fn drop(&mut self) {
        self.sessions.remove(&self.domain);
    }
}

/// Whether a host is an IP address: v4, or v6 (bracketed in a URL).
pub(crate) fn is_ip_host(host: &str) -> bool {
    host.starts_with('[') || host.parse::<std::net::IpAddr>().is_ok()
}

/// A session's domain as stored: trimmed, lowercase, without its leading dot. Refused
/// when empty, or when it isn't a bare domain (a scheme, a path, a port, a space): only
/// ASCII letters, digits, `-`, `_` and `.` between non-empty labels, at least two of
/// them, the last not only digits (never an IP address, `localhost` or a top-level
/// domain alone).
pub fn normalize_domain(domain: &str) -> Result<String> {
    let invalid = |reason: &str| {
        Error::InvalidSiteSession(format!("Invalid session domain '{domain}': {reason}"))
    };
    let normalized = domain.trim().trim_start_matches('.').to_ascii_lowercase();
    if normalized.is_empty() {
        return Err(invalid("it is empty"));
    }
    if !normalized
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(invalid(
            "a domain alone is expected, without scheme, path, port or spaces",
        ));
    }
    if normalized.split('.').any(str::is_empty) {
        return Err(invalid("it has an empty label"));
    }
    let Some((_, last)) = normalized.rsplit_once('.') else {
        return Err(invalid("a domain of a single label is too wide"));
    };
    if last.chars().all(|c| c.is_ascii_digit()) {
        return Err(invalid("an IP address is not a domain"));
    }
    Ok(normalized)
}

/// The host of an http(s) URL or of a bare host (`a.example`, `a.example:8080/path`),
/// lowercase, without its trailing dot. Another scheme (`ftp://`, `mailto:`) has none,
/// nor a bare host with a user (`user@a.example`).
pub fn host_of(url: &str) -> Option<String> {
    let url = url.trim();
    let parsed = if url.contains("://") {
        reqwest::Url::parse(url)
            .ok()
            .filter(|parsed| matches!(parsed.scheme(), "http" | "https"))?
    } else {
        reqwest::Url::parse(&format!("http://{url}"))
            .ok()
            .filter(|parsed| parsed.username().is_empty() && parsed.password().is_none())?
    };
    let host = parsed.host_str()?;
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// The session as stored: its domain normalized ([`normalize_domain`]), its user agent
/// trimmed (never empty, a valid header), its cookies checked ([`cookie_to_store`]),
/// `stored` set when it is written.
fn session_to_store(session: SiteSession) -> Result<SiteSession> {
    let domain = normalize_domain(&session.domain)?;
    let user_agent = session.user_agent.trim().to_string();
    if user_agent.is_empty() {
        return Err(Error::InvalidSiteSession(format!(
            "The session of {domain} has no user agent"
        )));
    }
    if reqwest::header::HeaderValue::from_str(&user_agent).is_err() {
        return Err(Error::InvalidSiteSession(format!(
            "The user agent of the session of {domain} is not a valid header"
        )));
    }
    let cookies = session
        .cookies
        .into_iter()
        .map(|cookie| cookie_to_store(cookie, &domain))
        .collect::<Result<Vec<_>>>()?;
    Ok(SiteSession {
        domain,
        user_agent,
        cookies,
        stored: session.stored,
    })
}

/// A cookie of the session of `domain` as stored, sendable in a `Cookie` header and
/// writable in a Netscape cookies file (tab separated):
/// - its name trimmed, not empty, without spaces, control characters, `=` or `;`;
/// - its value without tab, line break or `;`;
/// - its domain trimmed and lowercase, the session's (`.domain`: it and its
///   subdomains) when it has none, else the session's domain or one of its
///   subdomains, with at most one leading dot;
/// - its path `/` when it has none, else starting with `/`, without control
///   characters.
fn cookie_to_store(mut cookie: RsCookie, domain: &str) -> Result<RsCookie> {
    let refused = |reason: &str| {
        Error::InvalidSiteSession(format!(
            "A cookie of the session of {domain} can't be sent: '{}' ({reason})",
            cookie.name.escape_debug()
        ))
    };
    let name = cookie.name.trim();
    if name.is_empty() {
        return Err(refused("no name"));
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '=' | ';'))
    {
        return Err(refused("its name has a space, a control character, = or ;"));
    }
    if cookie.value.contains(['\t', '\r', '\n', ';']) {
        return Err(refused("its value has a tab, a line break or ;"));
    }
    let cookie_domain = cookie.domain.trim().to_ascii_lowercase();
    let cookie_domain = if cookie_domain.is_empty() {
        format!(".{domain}")
    } else {
        let (dot, bare) = match cookie_domain.strip_prefix('.') {
            Some(bare) => (".", bare),
            None => ("", cookie_domain.as_str()),
        };
        let bare = normalize_domain(bare)
            .ok()
            .filter(|normalized| normalized == bare)
            .ok_or_else(|| refused("its domain is not a bare domain"))?;
        if bare != domain && !bare.ends_with(&format!(".{domain}")) {
            return Err(refused(
                "its domain is not the session's nor one of its subdomains",
            ));
        }
        format!("{dot}{bare}")
    };
    let path = if cookie.path.trim().is_empty() {
        "/".to_string()
    } else {
        cookie.path.clone()
    };
    if !path.starts_with('/') || path.chars().any(char::is_control) {
        return Err(refused(
            "its path doesn't start with / or has a control character",
        ));
    }
    let name = name.to_string();
    if reqwest::header::HeaderValue::from_str(&format!("{name}={}", cookie.value)).is_err() {
        return Err(refused("it is not a valid header"));
    }
    cookie.name = name;
    cookie.domain = cookie_domain;
    cookie.path = path;
    Ok(cookie)
}

/// A cookie's domain as compared: without spaces, leading dot or case.
fn cookie_domain(cookie: &RsCookie) -> String {
    cookie
        .domain
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
}

/// The request with the session: the session's cookies added to its own, except one
/// with the name of one of its own for the same domain (or one of its own without
/// domain, which goes to every host): the request's own wins. Its own include those of
/// a `Cookie` header it carries, which then leaves its headers: cookies of the link's
/// host only (path `/`, as a Netscape cookies file needs a domain), winning over the
/// session's of the same name whatever their domain. One `Cookie` header goes, never
/// one replacing the session's. Its user agent is the session's, whatever header it
/// had (the check needs that exact one).
pub fn apply_site_session(request: &RsRequest, session: &SiteSession) -> RsRequest {
    let mut request = request.clone();
    let (cookie_headers, headers): (Vec<(String, String)>, Vec<(String, String)>) = request
        .headers
        .take()
        .unwrap_or_default()
        .into_iter()
        .partition(|(name, _)| name.trim().eq_ignore_ascii_case("cookie"));
    request.headers = Some(headers);
    let host = host_of(&request.url).unwrap_or_default();
    let from_header: Vec<RsCookie> = cookie_headers
        .iter()
        .flat_map(|(_, value)| header_cookies(value, &host))
        .collect();
    let mut own = request.cookies.take().unwrap_or_default();
    let added: Vec<RsCookie> = session
        .cookies
        .iter()
        .filter(|cookie| {
            !from_header.iter().any(|mine| mine.name == cookie.name)
                && !own.iter().any(|mine| {
                    mine.name == cookie.name
                        && (mine.domain.trim().is_empty()
                            || cookie_domain(mine) == cookie_domain(cookie))
                })
        })
        .cloned()
        .collect();
    own.extend(from_header);
    let cookies: Vec<RsCookie> = own.into_iter().chain(added).collect();
    request.cookies = (!cookies.is_empty()).then_some(cookies);
    let mut headers: Vec<(String, String)> = request
        .headers
        .take()
        .unwrap_or_default()
        .into_iter()
        .filter(|(name, _)| !name.trim().eq_ignore_ascii_case("user-agent"))
        .collect();
    headers.push(("User-Agent".to_string(), session.user_agent.clone()));
    request.headers = Some(headers);
    request
}

/// The cookies of a `Cookie` header (`a=1; b=2`), for `host` only (no leading dot) and
/// the path `/`.
fn header_cookies(value: &str, host: &str) -> Vec<RsCookie> {
    value
        .split(';')
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            let name = name.trim();
            (!name.is_empty()).then(|| RsCookie {
                name: name.to_string(),
                value: value.trim().to_string(),
                domain: host.to_string(),
                path: "/".to_string(),
                ..Default::default()
            })
        })
        .collect()
}

/// The request as the server sends it: with the server's session of its link's host
/// ([`apply_site_session`]), as it is when that host has none.
pub fn with_site_session(request: &RsRequest) -> Cow<'_, RsRequest> {
    match SiteSessions::server().for_url(&request.url) {
        Some(session) => Cow::Owned(apply_site_session(request, &session)),
        None => Cow::Borrowed(request),
    }
}

/// Runs a change in its own task, to its end even when its caller goes away.
async fn run_to_end<T: Send + 'static>(
    change: impl std::future::Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    tokio::spawn(change)
        .await
        .map_err(|error| Error::Other(format!("A site session change failed: {error}")))?
}

/// Deletes the gallery-dl cookies files holding cookies of the domain (a session
/// removed), logged when it fails.
async fn remove_gallery_dl_cookies(domain: &str) {
    if let Err(error) = crate::tools::gallery_dl::credentials::remove_domain_cookies(domain).await {
        crate::tools::log::log_error(
            crate::tools::log::LogServiceType::Plugin,
            format!("Unable to delete the gallery-dl cookies of {domain}: {error:#}"),
        );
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
    /// Loads the stored sessions in memory (at startup).
    pub(super) async fn load_site_sessions(&self) -> Result<()> {
        let _changes = self.site_sessions.changes.lock().await;
        let sessions = self.store.get_site_sessions().await?;
        self.site_sessions.replace_all(sessions);
        Ok(())
    }

    pub async fn get_site_sessions(&self, user: &ConnectedUser) -> Result<Vec<SiteSession>> {
        check_admin(user)?;
        Ok(self.site_sessions.list())
    }

    /// Stores the session, replacing the one of its domain: the session stored, `stored`
    /// set once its turn to be written came.
    pub async fn set_site_session(
        &self,
        session: SiteSession,
        user: &ConnectedUser,
    ) -> Result<SiteSession> {
        check_admin(user)?;
        let mut session = session_to_store(session)?;
        let mc = self.clone();
        // Its own task: a caller gone meanwhile (a request cancelled) never leaves the
        // database written and memory not, nor the checks it passes open.
        run_to_end(async move {
            let (plugins, credentials) = mc.plugins_signed_in_by(&session.domain).await;
            // Held from the refusals' clear in memory to their clear in the database: a
            // call started after the first refused again is written after the second
            // (`record_credential_refusal` takes it too), never erased by it.
            let sign_ins = mc.library_sign_ins.changes.lock().await;
            let solved = {
                let _changes = mc.site_sessions.changes.lock().await;
                session.stored = now().timestamp_millis();
                mc.store.upsert_site_session(session.clone()).await?;
                mc.site_sessions.insert(session.clone());
                // The checks it passes are done, and a check met by a call started
                // before it is stale: told with the change, so a check opening never
                // drops this session (see `drop_site_session_for`). The plugins it
                // signs in too: their sign-ins are done, a 401 met before is stale, and
                // their credentials' refusals are cleared in memory with it, so their
                // calls run again at once.
                let refusals = mc.plugin_manager.credential_refusals.clone();
                mc.blockers
                    .session_signed_in(&session.domain, &plugins, &credentials, || {
                        for credential in &credentials {
                            refusals.clear(credential);
                        }
                    })
            };
            mc.clear_credential_refusals_locked(&credentials).await;
            drop(sign_ins);
            // Their work goes on.
            mc.restart_solved(solved);
            Ok(session)
        })
        .await
    }

    /// The plugins a session of `domain` signs in: the plugin rows whose loaded plugin
    /// (found by the row's `path`, as `PluginManager::plugin_for_call` does) declares a
    /// domain the session reaches ([`session_reaches`]): their ids, and the ids of their
    /// credentials. None when the rows can't be read (logged).
    pub(super) async fn plugins_signed_in_by(&self, domain: &str) -> (Vec<String>, Vec<String>) {
        let rows = match self.store.get_plugins(PluginQuery::default()).await {
            Ok(rows) => rows,
            Err(error) => {
                crate::tools::log::log_error(
                    crate::tools::log::LogServiceType::Plugin,
                    format!("Unable to read the plugins a session of {domain} signs in: {error:#}"),
                );
                return (vec![], vec![]);
            }
        };
        let mut plugins = vec![];
        let mut credentials: Vec<String> = vec![];
        let mut add = |credential: Option<String>| {
            if let Some(credential) = credential
                && !credentials.contains(&credential)
            {
                credentials.push(credential);
            }
        };
        for row in rows {
            let Some(loaded) = self.plugin_manager.plugin_by_filename(&row.path).await else {
                continue;
            };
            if !session_reaches(domain, &loaded.infos.domains) {
                continue;
            }
            add(row.credential);
            plugins.push(row.id);
        }
        // A plugin storing a library's or a backup's files calls with their credential
        // (`plugin_provider`), not its row's: signed in again too.
        if !plugins.is_empty() {
            let libraries = self.store.get_libraries().await.unwrap_or_default();
            for library in libraries {
                if library
                    .plugin
                    .as_ref()
                    .is_some_and(|plugin| plugins.contains(plugin))
                {
                    add(library.credentials);
                }
            }
            let backups = self.store.get_backups().await.unwrap_or_default();
            for backup in backups {
                if backup
                    .plugin
                    .as_ref()
                    .is_some_and(|plugin| plugins.contains(plugin))
                {
                    add(backup.credentials);
                }
            }
        }
        (plugins, credentials)
    }

    /// Drops the session the reads of `domain` use, when there is one: its site asked
    /// for the check again (a verify blocker opened by a call started at `seen`), so it
    /// stopped working. Only a session stored before that call started: one stored
    /// since is kept. The gallery-dl cookies files holding its cookies go with it, as
    /// when it is removed.
    pub(super) async fn drop_site_session_for(&self, domain: &str, seen: Seen) {
        let _changes = self.site_sessions.changes.lock().await;
        if self.blockers.session_stored_since(domain, seen) {
            return;
        }
        let Some(session) = self.site_sessions.for_url(domain) else {
            return;
        };
        match self.store.remove_site_session(&session.domain).await {
            Ok(_) => {
                self.site_sessions.remove(&session.domain);
                remove_gallery_dl_cookies(&session.domain).await;
                crate::tools::log::log_info(
                    crate::tools::log::LogServiceType::Plugin,
                    format!("The session of {} stopped working: dropped", session.domain),
                );
            }
            Err(error) => crate::tools::log::log_error(
                crate::tools::log::LogServiceType::Plugin,
                format!(
                    "Unable to drop the session of {}: {error:#}",
                    session.domain
                ),
            ),
        }
    }

    /// Removes the session of the domain (normalized as when stored): the session
    /// removed. The gallery-dl cookies files holding its cookies go with it.
    pub async fn remove_site_session(
        &self,
        domain: &str,
        user: &ConnectedUser,
    ) -> Result<SiteSession> {
        check_admin(user)?;
        let domain = normalize_domain(domain)?;
        let mc = self.clone();
        // Its own task: see `set_site_session`.
        run_to_end(async move {
            let _changes = mc.site_sessions.changes.lock().await;
            if !mc.store.remove_site_session(&domain).await? {
                return Err(Error::NotFound(format!("No session for {domain}")));
            }
            let removed = mc.site_sessions.remove(&domain).unwrap_or(SiteSession {
                domain: domain.clone(),
                ..Default::default()
            });
            remove_gallery_dl_cookies(&domain).await;
            Ok(removed)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(domain: &str) -> SiteSession {
        SiteSession {
            domain: domain.into(),
            user_agent: format!("Agent of {domain}"),
            cookies: vec![],
            stored: 0,
        }
    }

    fn cookie(domain: &str, name: &str, value: &str) -> RsCookie {
        RsCookie {
            domain: domain.into(),
            name: name.into(),
            value: value.into(),
            path: "/".into(),
            ..Default::default()
        }
    }

    #[test]
    fn domains_are_normalized() {
        assert_eq!(normalize_domain("  .A.Example ").unwrap(), "a.example");
        assert_eq!(normalize_domain("b.example").unwrap(), "b.example");
        assert_eq!(
            normalize_domain("x-y_z.a.example").unwrap(),
            "x-y_z.a.example"
        );
    }

    #[test]
    fn domains_that_arent_bare_are_refused() {
        for domain in [
            "",
            "   ",
            ".",
            "https://a.example",
            "a.example/path",
            "a.example:8080",
            "a .example",
            "a..example",
            "a.example.",
            "user@a.example",
            // Too wide, or not a domain.
            "com",
            "localhost",
            ".localhost",
            "127.0.0.1",
            "10.0.0.1",
            "a.123",
            "[::1]",
            "::1",
        ] {
            let error = normalize_domain(domain).unwrap_err();
            assert!(
                matches!(error, Error::InvalidSiteSession(_)),
                "{domain:?} refused"
            );
            assert_eq!(
                error.client_status_and_error().0,
                hyper::StatusCode::BAD_REQUEST
            );
        }
    }

    #[test]
    fn hosts_are_read_from_urls_and_bare_hosts() {
        assert_eq!(
            host_of("https://WWW.A.example/p?q=1").as_deref(),
            Some("www.a.example")
        );
        assert_eq!(host_of("a.example").as_deref(), Some("a.example"));
        assert_eq!(host_of("a.example:8080/x").as_deref(), Some("a.example"));
        assert_eq!(host_of("https://a.example./").as_deref(), Some("a.example"));
        assert_eq!(host_of("a.example.").as_deref(), Some("a.example"));
        // A single trailing dot goes, never more.
        assert_eq!(
            host_of("https://a.example../").as_deref(),
            Some("a.example.")
        );
        // A user in a URL is the URL's, its host stays.
        assert_eq!(
            host_of("https://user:pw@a.example/").as_deref(),
            Some("a.example")
        );
        assert_eq!(
            host_of("http://127.0.0.1:8080/").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(host_of("https://[::1]/").as_deref(), Some("[::1]"));
        assert_eq!(host_of(""), None);
        // Another scheme has no host for a session, nor a bare host with a user.
        for url in [
            "mailto:user@a.example",
            "user@a.example",
            "user:pw@a.example/x",
            "ftp://a.example/file",
            "file:///etc/passwd",
            "ws://a.example/",
        ] {
            assert_eq!(host_of(url), None, "{url}");
        }
    }

    #[test]
    fn an_ip_host_takes_only_its_own_session() {
        let sessions = SiteSessions::default();
        sessions.replace_all(vec![session("0.1"), session("1"), session("[::1]")]);
        let domain = |url: &str| sessions.for_url(url).map(|session| session.domain);
        // Never its "parent domains".
        assert_eq!(domain("http://10.0.0.1/"), None);
        assert_eq!(domain("http://127.0.0.1/"), None);
        assert_eq!(domain("http://[::1]:8080/").as_deref(), Some("[::1]"));
        assert_eq!(domain("http://[2001:db8::1]/"), None);
    }

    #[test]
    fn a_test_session_is_removed_with_its_guard() {
        let sessions = SiteSessions::default();
        let guard = sessions.insert_for_tests(session("guard.example"));
        assert!(sessions.for_url("https://a.guard.example/").is_some());
        drop(guard);
        assert!(sessions.for_url("https://a.guard.example/").is_none());
        assert!(sessions.list().is_empty());
    }

    #[test]
    fn the_longest_parent_domain_wins() {
        let sessions = SiteSessions::default();
        sessions.replace_all(vec![
            session("b.example"),
            session("a.b.example"),
            session("xb.example"),
        ]);
        let domain = |url: &str| sessions.for_url(url).map(|session| session.domain);
        assert_eq!(
            domain("https://a.b.example/x").as_deref(),
            Some("a.b.example")
        );
        assert_eq!(
            domain("https://c.a.b.example/").as_deref(),
            Some("a.b.example")
        );
        assert_eq!(domain("https://c.b.example/").as_deref(), Some("b.example"));
        assert_eq!(domain("b.example").as_deref(), Some("b.example"));
        assert_eq!(domain("https://xb.example/").as_deref(), Some("xb.example"));
        assert_eq!(
            domain("https://y.xb.example/").as_deref(),
            Some("xb.example")
        );
        // A suffix that isn't a parent domain never matches.
        assert_eq!(domain("https://yb.example/"), None);
        assert_eq!(domain("https://example/"), None);
        assert_eq!(domain("https://other.example/"), None);
        assert_eq!(domain("not a url"), None);
    }

    #[test]
    fn a_session_to_store_is_checked_and_completed() {
        let mut given = session(" .A.Example");
        given.user_agent = "  Agent/1  ".into();
        let mut no_path = cookie("  ", " sid ", "1");
        no_path.path = String::new();
        given.cookies = vec![
            no_path,
            cookie(" .C.A.example ", "cf", "2"),
            cookie("a.example", "lang", "fr"),
            cookie("www.a.example", "x", ""),
        ];
        let stored = session_to_store(given).unwrap();
        assert_eq!(stored.domain, "a.example");
        assert_eq!(stored.user_agent, "Agent/1");
        let cookies: Vec<(&str, &str, &str)> = stored
            .cookies
            .iter()
            .map(|c| (c.domain.as_str(), c.name.as_str(), c.path.as_str()))
            .collect();
        assert_eq!(
            cookies,
            [
                (".a.example", "sid", "/"),
                (".c.a.example", "cf", "/"),
                ("a.example", "lang", "/"),
                ("www.a.example", "x", "/"),
            ]
        );

        let mut no_agent = session("a.example");
        no_agent.user_agent = " ".into();
        assert!(session_to_store(no_agent).is_err());
        let mut bad_agent = session("a.example");
        bad_agent.user_agent = "Agent\n/1".into();
        assert!(session_to_store(bad_agent).is_err());
        let mut bad_cookie = session("a.example");
        bad_cookie.cookies = vec![cookie("", "", "1")];
        assert!(session_to_store(bad_cookie).is_err());
        let mut bad_value = session("a.example");
        bad_value.cookies = vec![cookie("", "sid", "1; other=2")];
        assert!(session_to_store(bad_value).is_err());

        let with_path = |path: &str| {
            let mut cookie = cookie("", "sid", "1");
            cookie.path = path.into();
            cookie
        };
        for refused in [
            // Names.
            cookie("", " ", "1"),
            cookie("", "a b", "1"),
            cookie("", "a\tb", "1"),
            cookie("", "a\u{7}b", "1"),
            cookie("", "a=b", "1"),
            cookie("", "a;b", "1"),
            // Values.
            cookie("", "sid", "1\t2"),
            cookie("", "sid", "1\r2"),
            cookie("", "sid", "1\n2"),
            // Domains: another site, a wider one, not bare.
            cookie("other.example", "sid", "1"),
            cookie(".example", "sid", "1"),
            cookie("xa.example", "sid", "1"),
            cookie("..a.example", "sid", "1"),
            cookie(". a.example", "sid", "1"),
            cookie("a.example:443", "sid", "1"),
            cookie("https://a.example", "sid", "1"),
            cookie("a.example.", "sid", "1"),
            cookie("127.0.0.1", "sid", "1"),
            // Paths.
            with_path("x"),
            with_path("/a\nb"),
            with_path("/a\rb"),
            with_path("/a\tb"),
        ] {
            let mut given = session("a.example");
            given.cookies = vec![refused.clone()];
            let error = session_to_store(given).unwrap_err();
            assert!(
                matches!(error, Error::InvalidSiteSession(_)),
                "{refused:?} refused"
            );
        }
    }

    #[test]
    fn a_session_adds_its_cookies_and_replaces_the_user_agent() {
        let mut site = session("a.example");
        site.user_agent = "Browser/1".into();
        site.cookies = vec![
            cookie(".a.example", "clearance", "session"),
            cookie(".a.example", "sid", "session"),
            cookie("a.example", "lang", "session"),
            cookie(".a.example", "theme", "session"),
        ];
        let request = RsRequest {
            url: "https://www.a.example/file".into(),
            cookies: Some(vec![
                // Same name, same domain (the leading dot changes nothing): its own wins.
                cookie("A.example", "sid", "own"),
                // Same name, another domain: both go.
                cookie(".other.example", "lang", "own"),
                // Same name, no domain (it goes everywhere): its own wins.
                cookie("", "theme", "own"),
            ]),
            headers: Some(vec![
                ("user-agent".into(), "Plugin/1".into()),
                ("X-Other".into(), "1".into()),
            ]),
            ..Default::default()
        };
        let applied = apply_site_session(&request, &site);
        let cookies: Vec<(String, String, String)> = applied
            .cookies
            .unwrap()
            .into_iter()
            .map(|c| (c.domain, c.name, c.value))
            .collect();
        let expected: Vec<(String, String, String)> = [
            ("A.example", "sid", "own"),
            (".other.example", "lang", "own"),
            ("", "theme", "own"),
            (".a.example", "clearance", "session"),
            ("a.example", "lang", "session"),
        ]
        .into_iter()
        .map(|(d, n, v)| (d.to_string(), n.to_string(), v.to_string()))
        .collect();
        assert_eq!(cookies, expected);
        assert_eq!(
            applied.headers.unwrap(),
            vec![
                ("X-Other".to_string(), "1".to_string()),
                ("User-Agent".to_string(), "Browser/1".to_string()),
            ]
        );

        // A request without cookies nor headers gets the session's.
        let bare = apply_site_session(
            &RsRequest {
                url: "https://a.example/".into(),
                ..Default::default()
            },
            &site,
        );
        assert_eq!(bare.cookies.unwrap().len(), 4);
        assert_eq!(
            bare.headers.unwrap(),
            vec![("User-Agent".to_string(), "Browser/1".to_string())]
        );
    }

    #[test]
    fn a_cookie_header_of_the_request_joins_the_session_cookies() {
        let mut site = session("a.example");
        site.cookies = vec![
            cookie(".a.example", "clearance", "session"),
            cookie(".a.example", "sid", "session"),
        ];
        let request = RsRequest {
            url: "https://a.example/file".into(),
            headers: Some(vec![
                ("Cookie".into(), "sid=own; lang=fr".into()),
                ("X-Other".into(), "1".into()),
            ]),
            ..Default::default()
        };
        let applied = apply_site_session(&request, &site);
        let cookies: Vec<(String, String, String, String)> = applied
            .cookies
            .unwrap()
            .into_iter()
            .map(|c| (c.domain, c.path, c.name, c.value))
            .collect();
        // The header's are cookies of the link's host only (a Netscape cookies file
        // needs a domain), and win over the session's of the same name.
        let expected: Vec<(String, String, String, String)> = [
            ("a.example", "/", "sid", "own"),
            ("a.example", "/", "lang", "fr"),
            (".a.example", "/", "clearance", "session"),
        ]
        .into_iter()
        .map(|(d, p, n, v)| (d.to_string(), p.to_string(), n.to_string(), v.to_string()))
        .collect();
        assert_eq!(cookies, expected);
        // The header left: the reads send one `Cookie` header, of all of them.
        let headers = applied.headers.unwrap();
        assert!(
            !headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
        );
        assert!(headers.contains(&("X-Other".to_string(), "1".to_string())));
    }

    #[tokio::test]
    async fn only_admins_reach_sessions() {
        use crate::{
            model::users::{GuestUser, ServerUser},
            tools::auth::{ClaimsLocal, ClaimsLocalType},
        };
        let mc = ModelController::for_tests("library").await;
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
            assert!(mc.get_site_sessions(&user).await.is_err());
            assert!(
                mc.set_site_session(session("a.example"), &user)
                    .await
                    .is_err()
            );
            assert!(mc.remove_site_session("a.example", &user).await.is_err());
        }
        assert!(mc.site_sessions.list().is_empty());
    }

    #[tokio::test]
    async fn sessions_are_written_through_and_loaded_again() {
        let mc = ModelController::for_tests("library").await;
        let admin = ConnectedUser::ServerAdmin;
        let mut given = session("A.Example");
        given.cookies = vec![cookie("", "clearance", "1")];
        given.stored = 5;
        let stored = mc.set_site_session(given, &admin).await.unwrap();
        assert_eq!(stored.domain, "a.example");
        // Set by the server.
        assert!(stored.stored > 5);
        assert_eq!(
            mc.site_sessions.for_url("https://www.a.example/").unwrap(),
            stored
        );
        assert_eq!(
            mc.store.get_site_sessions().await.unwrap(),
            vec![stored.clone()]
        );
        // The tests' controller never touches the server's sessions.
        assert!(
            SiteSessions::server()
                .for_url("https://a.example/")
                .is_none()
        );

        mc.site_sessions.replace_all(vec![]);
        mc.load_site_sessions().await.unwrap();
        assert_eq!(mc.get_site_sessions(&admin).await.unwrap(), vec![stored]);

        let removed = mc.remove_site_session(".A.example", &admin).await.unwrap();
        assert_eq!(removed.domain, "a.example");
        assert!(mc.site_sessions.list().is_empty());
        assert!(mc.store.get_site_sessions().await.unwrap().is_empty());
        let missing = mc
            .remove_site_session("a.example", &admin)
            .await
            .unwrap_err();
        assert_eq!(
            missing.client_status_and_error().0,
            hyper::StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn a_change_whose_caller_went_away_is_written_whole() {
        let mc = ModelController::for_tests("library").await;
        let admin = ConnectedUser::ServerAdmin;
        // The change waits for its turn while its caller goes away.
        let turn = mc.site_sessions.changes.lock().await;
        let change = mc.set_site_session(session("gone.example"), &admin);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), change)
                .await
                .is_err()
        );
        drop(turn);
        let mut stored = None;
        for _ in 0..200 {
            stored = mc.site_sessions.for_url("gone.example");
            if stored.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let stored = stored.expect("written in memory");
        // Memory is written last: the database already has it.
        let _turn = mc.site_sessions.changes.lock().await;
        assert_eq!(mc.store.get_site_sessions().await.unwrap(), vec![stored]);
    }
}
