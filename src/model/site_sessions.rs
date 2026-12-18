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
    error::{Error, Result},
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
    pub fn for_url(&self, url: &str) -> Option<SiteSession> {
        let host = host_of(url)?;
        let sessions = self.sessions.read().unwrap_or_else(|e| e.into_inner());
        if sessions.is_empty() {
            return None;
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

    /// Adds a session as it is, no database. For tests of the reads only.
    #[cfg(test)]
    pub(crate) fn insert_for_tests(&self, session: SiteSession) {
        self.insert(session);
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

/// A session's domain as stored: trimmed, lowercase, without its leading dot. Refused
/// when empty, or when it isn't a bare domain (a scheme, a path, a port, a space): only
/// ASCII letters, digits, `-`, `_` and `.` between non-empty labels.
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
    Ok(normalized)
}

/// The host of a URL or of a bare host (`a.example`, `a.example:8080/path`),
/// lowercase, without a trailing dot.
pub fn host_of(url: &str) -> Option<String> {
    let url = url.trim();
    let parsed = reqwest::Url::parse(url)
        .ok()
        .filter(|parsed| parsed.host_str().is_some())
        .or_else(|| reqwest::Url::parse(&format!("http://{url}")).ok())?;
    let host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// The session as stored: its domain normalized ([`normalize_domain`]), its user agent
/// trimmed (never empty, a valid header), a cookie without domain given the session's
/// (`.domain`: it and its subdomains), `stored` now. A cookie must have a name and be
/// sendable in a `Cookie` header.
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
    let mut cookies = session.cookies;
    for cookie in &mut cookies {
        let name = cookie.name.trim();
        if name.is_empty()
            || name.contains(['=', ';'])
            || cookie.value.contains(';')
            || reqwest::header::HeaderValue::from_str(&cookie.header()).is_err()
        {
            return Err(Error::InvalidSiteSession(format!(
                "A cookie of the session of {domain} can't be sent: '{}'",
                cookie.name
            )));
        }
        if cookie.domain.trim().is_empty() {
            cookie.domain = format!(".{domain}");
        }
    }
    Ok(SiteSession {
        domain,
        user_agent,
        cookies,
        stored: now().timestamp_millis(),
    })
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
/// a `Cookie` header it carries, which then leaves its headers (as cookies without
/// domain): one `Cookie` header goes, never one replacing the session's. Its user
/// agent is the session's, whatever header it had (the check needs that exact one).
pub fn apply_site_session(request: &RsRequest, session: &SiteSession) -> RsRequest {
    let mut request = request.clone();
    let (cookie_headers, headers): (Vec<(String, String)>, Vec<(String, String)>) = request
        .headers
        .take()
        .unwrap_or_default()
        .into_iter()
        .partition(|(name, _)| name.trim().eq_ignore_ascii_case("cookie"));
    request.headers = Some(headers);
    let mut own = request.cookies.take().unwrap_or_default();
    own.extend(
        cookie_headers
            .iter()
            .flat_map(|(_, value)| header_cookies(value)),
    );
    let added: Vec<RsCookie> = session
        .cookies
        .iter()
        .filter(|cookie| {
            !own.iter().any(|mine| {
                mine.name == cookie.name
                    && (mine.domain.trim().is_empty()
                        || cookie_domain(mine) == cookie_domain(cookie))
            })
        })
        .cloned()
        .collect();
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

/// The cookies of a `Cookie` header (`a=1; b=2`), without domain.
fn header_cookies(value: &str) -> Vec<RsCookie> {
    value
        .split(';')
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            let name = name.trim();
            (!name.is_empty()).then(|| RsCookie {
                name: name.to_string(),
                value: value.trim().to_string(),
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

    /// Stores the session, replacing the one of its domain: the session stored.
    pub async fn set_site_session(
        &self,
        session: SiteSession,
        user: &ConnectedUser,
    ) -> Result<SiteSession> {
        check_admin(user)?;
        let session = session_to_store(session)?;
        let _changes = self.site_sessions.changes.lock().await;
        self.store.upsert_site_session(session.clone()).await?;
        self.site_sessions.insert(session.clone());
        Ok(session)
    }

    /// Removes the session of the domain (normalized as when stored): the session
    /// removed.
    pub async fn remove_site_session(
        &self,
        domain: &str,
        user: &ConnectedUser,
    ) -> Result<SiteSession> {
        check_admin(user)?;
        let domain = normalize_domain(domain)?;
        let _changes = self.site_sessions.changes.lock().await;
        if !self.store.remove_site_session(&domain).await? {
            return Err(Error::NotFound(format!("No session for {domain}")));
        }
        Ok(self.site_sessions.remove(&domain).unwrap_or(SiteSession {
            domain,
            ..Default::default()
        }))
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
        assert_eq!(host_of(""), None);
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
        given.cookies = vec![cookie("", "sid", "1"), cookie(".c.a.example", "cf", "2")];
        given.stored = 5;
        let stored = session_to_store(given).unwrap();
        assert_eq!(stored.domain, "a.example");
        assert_eq!(stored.user_agent, "Agent/1");
        assert_eq!(stored.cookies[0].domain, ".a.example");
        assert_eq!(stored.cookies[1].domain, ".c.a.example");
        assert!(stored.stored > 5);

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
        let cookies: Vec<(String, String)> = applied
            .cookies
            .unwrap()
            .into_iter()
            .map(|c| (c.name, c.value))
            .collect();
        let expected: Vec<(String, String)> =
            [("sid", "own"), ("lang", "fr"), ("clearance", "session")]
                .into_iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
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
        let stored = mc.set_site_session(given, &admin).await.unwrap();
        assert_eq!(stored.domain, "a.example");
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
}
