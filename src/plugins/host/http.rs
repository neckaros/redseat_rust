//! `rs_http_request`: an HTTP call a plugin asks the server to make for it. See
//! `docs/PLUGINS.md` "HTTP calls (host function)".
//!
//! The server makes the call with reqwest: a header may have several values, redirects
//! are followed here (cookies set along the way kept for the later hops), and a host
//! covered by a domain the plugin declares (`PluginInformation::domains`) gets the site
//! session stored for it, its cookies and its user agent ([`apply_site_session`]). The
//! plugin only gets the answer, never the session.

use std::{
    sync::{LazyLock, mpsc},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{
    Client, Method, StatusCode, Url,
    header::{self, HeaderMap, HeaderName, HeaderValue},
};
use rs_plugin_common_interfaces::{
    domain::blocker::SiteSession,
    http::{RsHttpRequest, RsHttpResponse},
    request::{RsCookie, RsCookies, RsRequest},
};

use crate::{
    model::site_sessions::{
        SiteSessions, apply_site_session, host_of, is_ip_host, normalize_domain,
    },
    plugins::{
        PLUGIN_CALL_TIMEOUT,
        sources::{DEFAULT_USER_AGENT, cookie_goes_to},
    },
};

/// Redirects followed in one call, at most.
const MAX_REDIRECTS: usize = 10;
/// A body beyond this is an error, never a cut one.
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
/// A call (all its hops) takes at most this, or what remains of the plugin call if shorter.
const MAX_CALL_DURATION: Duration = Duration::from_secs(60);

/// The limits of one call.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HttpLimits {
    pub max_body_bytes: usize,
    pub timeout: Duration,
}

impl HttpLimits {
    /// The limits of a plugin's calls.
    pub fn plugin() -> Self {
        Self {
            max_body_bytes: MAX_BODY_BYTES,
            timeout: MAX_CALL_DURATION.min(PLUGIN_CALL_TIMEOUT),
        }
    }
}

/// The time a call may take: `limit`, or what remains of the plugin call when that is
/// shorter (`CurrentPlugin::time_remaining`, None without a plugin time limit). Extism
/// can't interrupt a host function waiting for its answer, so a call never outlasts the
/// plugin call that made it. None when no time is left: the call isn't made.
pub(crate) fn call_timeout(limit: Duration, time_remaining: Option<Duration>) -> Option<Duration> {
    let timeout = time_remaining.map_or(limit, |remaining| limit.min(remaining));
    (!timeout.is_zero()).then_some(timeout)
}

/// The client of every plugin call: redirects followed by [`http_request`] itself, gzip
/// bodies decoded.
static HTTP_CLIENT: LazyLock<reqwest::Result<Client>> = LazyLock::new(|| {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .gzip(true)
        .connect_timeout(Duration::from_secs(30))
        .build()
});

/// The client shared by the plugins' calls.
pub(crate) fn server_http_client() -> crate::Result<Client> {
    HTTP_CLIENT
        .as_ref()
        .map(Client::clone)
        .map_err(|error| crate::Error::Error(format!("No HTTP client for plugins: {error}")))
}

/// What a plugin's calls need: the shared client, the runtime that runs them, the
/// server's sessions and the domains the plugin declares (normalized, invalid ones left
/// out).
#[derive(Debug, Clone)]
pub(crate) struct PluginHttp {
    client: Client,
    runtime: Option<tokio::runtime::Handle>,
    sessions: SiteSessions,
    domains: Vec<String>,
}

impl PluginHttp {
    pub fn new(
        client: Client,
        runtime: Option<tokio::runtime::Handle>,
        sessions: SiteSessions,
    ) -> Self {
        Self {
            client,
            runtime,
            sessions,
            domains: vec![],
        }
    }

    /// The domains of the plugin's infos, the invalid ones (not a domain a session can be
    /// stored for) ignored.
    pub fn declare_domains(&mut self, domains: &[String]) {
        self.domains = domains
            .iter()
            .filter_map(|domain| normalize_domain(domain).ok())
            .collect();
    }

    /// Makes the call from the plugin's thread, a blocking one (plugin calls run in
    /// `spawn_blocking`): the call runs as a task of the server's runtime, this thread
    /// waits for its answer. No runtime worker is blocked and no runtime is made. The call
    /// takes at most what remains of the plugin call (`time_remaining`, see
    /// [`call_timeout`]); with nothing left it isn't made. A call that gets no answer is
    /// one too: status 0 and its `error`, so the plugin handles it as a failed request of
    /// its own instead of its whole call failing.
    pub fn request_blocking(
        &self,
        request: RsHttpRequest,
        time_remaining: Option<Duration>,
    ) -> RsHttpResponse {
        let url = request.url.clone();
        let failed =
            |error: &str| RsHttpResponse::failed(&url, format!("rs_http_request: {error}"));
        let mut limits = HttpLimits::plugin();
        let Some(timeout) = call_timeout(limits.timeout, time_remaining) else {
            return failed("no time left in the plugin call");
        };
        limits.timeout = timeout;
        let Some(runtime) = self.runtime.as_ref() else {
            return failed("no runtime to make the call");
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        let http = self.clone();
        runtime.spawn(async move {
            let result =
                http_request(&http.client, &http.sessions, &http.domains, request, limits).await;
            // The plugin's thread waits for it; gone only if that thread panicked.
            let _ = sender.send(result);
        });
        match receiver.recv() {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => failed(&error),
            Err(_) => failed("the call was dropped"),
        }
    }
}

/// Whether `host` is one of `domains` or a subdomain of one.
fn covered(host: &str, domains: &[String]) -> bool {
    domains
        .iter()
        .any(|domain| host == domain || host.ends_with(&format!(".{domain}")))
}

/// The session a hop to `url` gets: the stored one of its host, only when the host is
/// covered by a declared domain.
fn hop_session(url: &Url, sessions: &SiteSessions, domains: &[String]) -> Option<SiteSession> {
    let host = host_of(url.as_str())?;
    if !covered(&host, domains) {
        return None;
    }
    sessions.for_url(url.as_str())
}

/// Makes `request`, following its redirects (unless `no_redirect`), with the session of
/// each hop's host when a declared domain covers it. Any status is an answer; an error is
/// an invalid request, a network failure, a timeout, too many redirects or a body over
/// the limit.
pub(crate) async fn http_request(
    client: &Client,
    sessions: &SiteSessions,
    domains: &[String],
    request: RsHttpRequest,
    limits: HttpLimits,
) -> Result<RsHttpResponse, String> {
    let timeout = limits.timeout;
    tokio::time::timeout(
        timeout,
        follow(client, sessions, domains, request, limits.max_body_bytes),
    )
    .await
    .map_err(|_| format!("timed out after {timeout:?}"))?
}

async fn follow(
    client: &Client,
    sessions: &SiteSessions,
    domains: &[String],
    request: RsHttpRequest,
    max_body_bytes: usize,
) -> Result<RsHttpResponse, String> {
    let mut method = match request.method.trim() {
        "" => Method::GET,
        method => Method::from_bytes(method.to_ascii_uppercase().as_bytes())
            .map_err(|_| format!("invalid method '{method}'"))?,
    };
    let mut url = http_url(&request.url)?;
    let origin = Origin::of(&url);
    for (name, value) in &request.headers {
        HeaderName::from_bytes(name.as_bytes()).map_err(|_| format!("invalid header '{name}'"))?;
        HeaderValue::from_str(value)
            .map_err(|_| format!("invalid value of the header '{name}'"))?;
    }
    let mut body = match &request.body {
        Some(body) => Some(
            STANDARD
                .decode(body)
                .map_err(|error| format!("the body isn't standard base64: {error}"))?,
        ),
        None => None,
    };
    let mut body_dropped = false;
    let mut jar = CallJar::default();
    let mut redirects = 0;
    loop {
        let session = hop_session(&url, sessions, domains);
        let hop = Hop {
            url: &url,
            origin: &origin,
            body_dropped,
        };
        let headers = hop_headers(&hop, &request.headers, &jar, session.as_ref())?;
        let mut builder = client.request(method.clone(), url.clone()).headers(headers);
        if let Some(body) = &body {
            builder = builder.body(body.clone());
        }
        let response = builder
            .send()
            .await
            .map_err(|error| format!("{} {url} failed: {}", method, error_chain(&error)))?;
        jar.store(&url, response.headers().get_all(header::SET_COOKIE).iter());
        let status = response.status();
        // A redirect without a usable location is an answer like another.
        let location = (!request.no_redirect && is_redirect(status))
            .then(|| response.headers().get(header::LOCATION))
            .flatten()
            .and_then(|location| location.to_str().ok());
        if let Some(location) = location {
            redirects += 1;
            if redirects > MAX_REDIRECTS {
                return Err(format!("more than {MAX_REDIRECTS} redirects"));
            }
            let next = url
                .join(location)
                .map_err(|_| format!("invalid redirect location '{location}'"))?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(format!("redirect to a scheme other than http(s): {next}"));
            }
            // 303 makes any method but HEAD a GET; 301 and 302 make a POST one (as
            // browsers do). 307 and 308 keep the method and the body.
            let to_get = (status == StatusCode::SEE_OTHER && method != Method::HEAD)
                || (matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND)
                    && method == Method::POST);
            if to_get {
                method = Method::GET;
                body = None;
                body_dropped = true;
            }
            url = next;
            continue;
        }
        return read_response(response, max_body_bytes).await;
    }
}

/// The URL of a call: http or https only.
fn http_url(url: &str) -> Result<Url, String> {
    let parsed = Url::parse(url.trim()).map_err(|error| format!("invalid URL '{url}': {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("only http and https URLs are allowed: '{url}'"));
    }
    if parsed.host_str().is_none() {
        return Err(format!("invalid URL '{url}': no host"));
    }
    Ok(parsed)
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

/// The error with its causes (a connection refused, a DNS failure).
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// The origin of a URL: its scheme, its host (as [`bare_host`] gives it) and its port, the
/// scheme's default one when the URL has none (`https://a.example` is port 443).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    scheme: String,
    host: String,
    port: Option<u16>,
}

impl Origin {
    fn of(url: &Url) -> Self {
        Self {
            scheme: url.scheme().to_string(),
            host: bare_host(url),
            port: url.port_or_known_default(),
        }
    }
}

/// One hop of a call: its link, the origin of the call's first link, and whether a
/// redirect dropped the body.
struct Hop<'a> {
    url: &'a Url,
    origin: &'a Origin,
    body_dropped: bool,
}

/// The headers of one hop, as [`hop_header_pairs`] gives them.
fn hop_headers(
    hop: &Hop,
    own: &[(String, String)],
    jar: &CallJar,
    session: Option<&SiteSession>,
) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for (name, value) in hop_header_pairs(hop, own, jar, session) {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("invalid header '{name}'"))?;
        let value = HeaderValue::from_str(&value)
            .map_err(|_| format!("invalid value of the header '{name}'"))?;
        // Appended: a name given several times sends each value.
        headers.append(name, value);
    }
    Ok(headers)
}

/// The headers of one hop, in order:
/// - the request's own, except its `Cookie`, `Authorization` and `Proxy-Authorization` on
///   a hop to another origin than the request's (another scheme, host or port: an https
///   link redirected to http drops them), its `Host` on a hop to another host or port,
///   and its body's headers once a redirect dropped the body;
/// - one `Cookie` header: the request's own cookies (on its origin only) and those set by
///   the earlier hops for this link, these winning for the same name; a cookie removed
///   along the way stops the request's own of its name on the links it covers;
/// - with a session: its cookies too, but those of a name removed along the way, those
///   above winning for the same name, and its user agent instead of any other
///   ([`apply_site_session`]);
/// - without one, the server's default user agent when the request has none.
fn hop_header_pairs(
    hop: &Hop,
    own: &[(String, String)],
    jar: &CallJar,
    session: Option<&SiteSession>,
) -> Vec<(String, String)> {
    let here = Origin::of(hop.url);
    let same_origin = here == *hop.origin;
    let same_host_and_port = here.host == hop.origin.host && here.port == hop.origin.port;
    let is = |name: &str, other: &str| name.trim().eq_ignore_ascii_case(other);
    let mut own_cookies = vec![];
    let mut headers: Vec<(String, String)> = vec![];
    for (name, value) in own {
        if is(name, "cookie") {
            if same_origin {
                own_cookies.extend(cookie_pairs(value));
            }
            continue;
        }
        if !same_origin && (is(name, "authorization") || is(name, "proxy-authorization")) {
            continue;
        }
        if !same_host_and_port && is(name, "host") {
            continue;
        }
        if hop.body_dropped && (is(name, "content-type") || is(name, "content-length")) {
            continue;
        }
        headers.push((name.clone(), value.clone()));
    }
    let set = jar.pairs_for(hop.url);
    let removed = jar.removed_for(hop.url);
    own_cookies.retain(|(name, _)| {
        !removed.contains(name) && !set.iter().any(|(set_name, _)| set_name == name)
    });
    let cookies: Vec<String> = own_cookies
        .into_iter()
        .chain(set)
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    if !cookies.is_empty() {
        headers.push(("Cookie".to_string(), cookies.join("; ")));
    }
    if let Some(session) = session {
        let session = SiteSession {
            cookies: session
                .cookies
                .iter()
                .filter(|cookie| !removed.contains(&cookie.name))
                .cloned()
                .collect(),
            ..session.clone()
        };
        return with_session(hop.url, headers, &session);
    }
    if !headers.iter().any(|(name, _)| is(name, "user-agent")) {
        headers.push(("User-Agent".to_string(), DEFAULT_USER_AGENT.to_string()));
    }
    headers
}

/// The headers with the session ([`apply_site_session`], the rules of the server's own
/// reads): its cookies that go to `url` join the `Cookie` header, after the request's,
/// which win for the same name; its user agent replaces any other.
fn with_session(
    url: &Url,
    headers: Vec<(String, String)>,
    session: &SiteSession,
) -> Vec<(String, String)> {
    let applied = apply_site_session(
        &RsRequest {
            url: url.to_string(),
            headers: Some(headers),
            ..Default::default()
        },
        session,
    );
    let mut headers = applied.headers.unwrap_or_default();
    let cookies: Vec<RsCookie> = applied
        .cookies
        .unwrap_or_default()
        .into_iter()
        .filter(|cookie| cookie_goes_to(cookie, Some(url)))
        .collect();
    if !cookies.is_empty() {
        headers.push(("Cookie".to_string(), cookies.header_value()));
    }
    headers
}

/// The `name=value` pairs of a `Cookie` header (`a=1; b=2`).
fn cookie_pairs(value: &str) -> Vec<(String, String)> {
    value
        .split(';')
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            let name = name.trim();
            (!name.is_empty()).then(|| (name.to_string(), value.trim().to_string()))
        })
        .collect()
}

/// A host as compared with cookie domains: lowercase, without its trailing dot.
fn bare_host(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
}

/// A cookie set by a hop of the call, or removed by one. Its identity is its name, domain
/// and path (RFC 6265 §5.3): a cookie set again with all three replaces it, host-only or
/// not.
#[derive(Debug, Clone)]
struct JarCookie {
    name: String,
    /// None once removed (`Max-Age` of 0 or less, a past `Expires`): a tombstone, which
    /// stops the request's own cookie and the session's of its name on the links it
    /// covers.
    value: Option<String>,
    /// Lowercase, without leading dot.
    domain: String,
    /// Set without a `Domain` attribute, or by an IP address: for its host only, not its
    /// subdomains.
    host_only: bool,
    /// Its `Path`, or the default path of the link that set it (RFC 6265 §5.1.4).
    path: String,
    /// `Secure`: to https links only.
    secure: bool,
    /// When it expires (a positive `Max-Age` from when it was set, a future `Expires`):
    /// from then on a tombstone too, the call outliving it.
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl JarCookie {
    /// Its value, unless it was removed or has expired at `now`.
    fn live_value(&self, now: chrono::DateTime<chrono::Utc>) -> Option<&str> {
        match self.expires_at {
            Some(expires_at) if expires_at <= now => None,
            _ => self.value.as_deref(),
        }
    }

    /// Whether it goes to `url`: its host is the cookie's domain, or a subdomain of it
    /// unless the cookie is host-only or the host an IP address; its path matches the
    /// cookie's; and it is https when the cookie is `Secure`.
    fn goes_to(&self, url: &Url) -> bool {
        let host = bare_host(url);
        let domain_matches = host == self.domain
            || (!self.host_only
                && !is_ip_host(&host)
                && host.ends_with(&format!(".{}", self.domain)));
        domain_matches
            && path_matches(url.path(), &self.path)
            && (!self.secure || url.scheme() == "https")
    }
}

/// The cookies set by the responses of one call, sent to the later hops of the links they
/// are for, and the tombstones of those removed. Never kept after the call.
#[derive(Debug, Default)]
struct CallJar(Vec<JarCookie>);

impl CallJar {
    /// Keeps the cookies of a response from `url` ([`parse_set_cookie`]). One with the same
    /// name, domain and path as a kept one replaces it; an expired one leaves a tombstone.
    fn store<'a>(&mut self, url: &Url, set_cookies: impl Iterator<Item = &'a HeaderValue>) {
        for set_cookie in set_cookies {
            let Ok(set_cookie) = set_cookie.to_str() else {
                continue;
            };
            let Some(cookie) = parse_set_cookie(set_cookie, url) else {
                continue;
            };
            let kept = self.0.iter_mut().find(|kept| {
                kept.name == cookie.name && kept.domain == cookie.domain && kept.path == cookie.path
            });
            match kept {
                Some(kept) => *kept = cookie,
                None => self.0.push(cookie),
            }
        }
    }

    /// The `name=value` pairs of the cookies for `url`, the longer paths first (RFC 6265
    /// §5.4), then in the order they were first set.
    fn pairs_for(&self, url: &Url) -> Vec<(String, String)> {
        self.pairs_at(url, chrono::Utc::now())
    }

    fn pairs_at(&self, url: &Url, now: chrono::DateTime<chrono::Utc>) -> Vec<(String, String)> {
        let mut cookies: Vec<(&JarCookie, &str)> = self
            .0
            .iter()
            .filter(|cookie| cookie.goes_to(url))
            .filter_map(|cookie| Some((cookie, cookie.live_value(now)?)))
            .collect();
        cookies.sort_by_key(|(cookie, _)| std::cmp::Reverse(cookie.path.len()));
        cookies
            .into_iter()
            .map(|(cookie, value)| (cookie.name.clone(), value.to_string()))
            .collect()
    }

    /// The names of the cookies removed along the way, or expired since, for `url`.
    fn removed_for(&self, url: &Url) -> Vec<String> {
        self.removed_at(url, chrono::Utc::now())
    }

    fn removed_at(&self, url: &Url, now: chrono::DateTime<chrono::Utc>) -> Vec<String> {
        self.0
            .iter()
            .filter(|cookie| cookie.live_value(now).is_none() && cookie.goes_to(url))
            .map(|cookie| cookie.name.clone())
            .collect()
    }
}

/// The cookie of a `Set-Cookie` header from `url` (RFC 6265 §5.2 and §5.3), its value None
/// when it is expired. None, ignored, when it has no name, when its `Domain` (one leading
/// dot stripped) isn't the host or one of its parents (an IP address only takes its exact
/// self), or when it is `Secure` and `url` isn't https.
fn parse_set_cookie(set_cookie: &str, url: &Url) -> Option<JarCookie> {
    let host = bare_host(url);
    let mut parts = set_cookie.split(';');
    let (name, value) = parts.next()?.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let mut domain = None;
    let mut path = None;
    let mut secure = false;
    let mut max_age = None;
    let mut expires = None;
    for attribute in parts {
        let (key, attribute_value) = attribute.split_once('=').unwrap_or((attribute, ""));
        let attribute_value = attribute_value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "domain" => {
                let value = attribute_value.strip_prefix('.').unwrap_or(attribute_value);
                let value = value
                    .strip_suffix('.')
                    .unwrap_or(value)
                    .to_ascii_lowercase();
                // An empty one is ignored.
                if !value.is_empty() {
                    domain = Some(value);
                }
            }
            // Not starting with a slash (or empty): the default path.
            "path" => {
                path = attribute_value
                    .starts_with('/')
                    .then(|| attribute_value.to_string())
            }
            "secure" => secure = true,
            "max-age" => {
                if let Ok(seconds) = attribute_value.parse::<i64>() {
                    max_age = Some(seconds);
                }
            }
            "expires" => {
                if let Some(date) = parse_cookie_date(attribute_value) {
                    expires = Some(date);
                }
            }
            _ => {}
        }
    }
    if secure && url.scheme() != "https" {
        return None;
    }
    // Max-Age wins over Expires.
    let now = chrono::Utc::now();
    let expires_at = match (max_age, expires) {
        // 0 or less: expired now; never a duration out of range.
        (Some(seconds), _) => Some(
            chrono::TimeDelta::try_seconds(seconds.clamp(0, i32::MAX as i64))
                .and_then(|lifetime| now.checked_add_signed(lifetime))
                .unwrap_or(now),
        ),
        (None, expires) => expires,
    };
    let expired = expires_at.is_some_and(|expires_at| expires_at <= now);
    let (domain, host_only) = match domain {
        None => (host.clone(), true),
        // An IP address has no parent: only its exact self, never its subdomains.
        Some(domain) if is_ip_host(&host) => {
            if domain != host && format!("[{domain}]") != host {
                return None;
            }
            (host.clone(), true)
        }
        // A public suffix (`co.uk`, `example`) is no site's: for its exact host only, else
        // ignored (RFC 6265 §5.3 step 5), so no site sets a cookie for another.
        Some(domain) if is_public_suffix(&domain) => {
            if domain != host {
                return None;
            }
            (host.clone(), true)
        }
        Some(domain) if domain == host => (domain, false),
        Some(domain) if host.ends_with(&format!(".{domain}")) => (domain, false),
        Some(_) => return None,
    };
    Some(JarCookie {
        name: name.to_string(),
        value: (!expired).then(|| value.trim().to_string()),
        domain,
        host_only,
        path: path.unwrap_or_else(|| default_path(url)),
        secure,
        expires_at,
    })
}

/// Whether `domain` is a public suffix (the Public Suffix List, a single label too):
/// a domain under which unrelated sites register.
fn is_public_suffix(domain: &str) -> bool {
    !domain.contains('.') || psl::suffix_str(domain) == Some(domain)
}

/// The default path of a cookie set by `url` (RFC 6265 §5.1.4): its path up to, not
/// including, its last slash; `/` when that is the first one.
fn default_path(url: &Url) -> String {
    let path = url.path();
    match path.rfind('/') {
        Some(index) if index > 0 && path.starts_with('/') => path[..index].to_string(),
        _ => "/".to_string(),
    }
}

/// Whether a request path matches a cookie path (RFC 6265 §5.1.4): the same, or the cookie
/// path followed in the request path by a slash (or ending with one).
fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    request_path == cookie_path
        || (request_path.starts_with(cookie_path)
            && (cookie_path.ends_with('/') || request_path[cookie_path.len()..].starts_with('/')))
}

/// A cookie date (RFC 6265 §5.1.1), read as browsers do: the first time (`hh:mm:ss`), day
/// of month (1 or 2 digits), month (its first three letters) and year (2 to 4 digits) among
/// the tokens, whatever their order and whatever else there is (a weekday, right or wrong,
/// short or full, `GMT`, `UTC`, an offset, which is ignored: the time is UTC). A two-digit
/// year is 1970 to 2069. None when one is missing or out of range.
fn parse_cookie_date(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    /// A number of `min` to `max` digits at the start of `text`, and what follows it (not
    /// a digit).
    fn digits(text: &str, min: usize, max: usize) -> Option<(u32, &str)> {
        let count = text.bytes().take_while(u8::is_ascii_digit).count();
        if count < min || count > max {
            return None;
        }
        Some((text[..count].parse().ok()?, &text[count..]))
    }
    fn time(token: &str) -> Option<(u32, u32, u32)> {
        let (hour, rest) = digits(token, 1, 2)?;
        let (minute, rest) = digits(rest.strip_prefix(':')?, 1, 2)?;
        let (second, _) = digits(rest.strip_prefix(':')?, 1, 2)?;
        Some((hour, minute, second))
    }
    fn month(token: &str) -> Option<u32> {
        const MONTHS: [&str; 12] = [
            "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
        ];
        let prefix = token.get(..3)?;
        MONTHS
            .iter()
            .position(|month| prefix.eq_ignore_ascii_case(month))
            .map(|index| index as u32 + 1)
    }
    let delimiter = |c: char| matches!(c, '\t' | ' '..='/' | ';'..='@' | '['..='`' | '{'..='~');
    let (mut found_time, mut found_day, mut found_month, mut found_year) = (None, None, None, None);
    for token in value.split(delimiter).filter(|token| !token.is_empty()) {
        if found_time.is_none()
            && let Some(value) = time(token)
        {
            found_time = Some(value);
        } else if found_day.is_none()
            && let Some((value, _)) = digits(token, 1, 2)
        {
            found_day = Some(value);
        } else if found_month.is_none()
            && let Some(value) = month(token)
        {
            found_month = Some(value);
        } else if found_year.is_none()
            && let Some((value, _)) = digits(token, 2, 4)
        {
            found_year = Some(value);
        }
    }
    let (hour, minute, second) = found_time?;
    let year = match found_year? {
        year @ 70..=99 => year + 1900,
        year @ 0..=69 => year + 2000,
        year => year,
    };
    let day = found_day?;
    if !(1..=31).contains(&day) || year < 1601 || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let date = chrono::NaiveDate::from_ymd_opt(year as i32, found_month?, day)?;
    Some(date.and_hms_opt(hour, minute, second)?.and_utc())
}

/// The answer, whatever its status: its final link, its headers in order (every
/// `Set-Cookie`), its body in base64, at most `max_body_bytes`.
async fn read_response(
    mut response: reqwest::Response,
    max_body_bytes: usize,
) -> Result<RsHttpResponse, String> {
    let too_large = || format!("the body is over {max_body_bytes} bytes");
    if response
        .content_length()
        .is_some_and(|length| length > max_body_bytes as u64)
    {
        return Err(too_large());
    }
    let status = response.status().as_u16();
    let url = response.url().to_string();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("reading the body of {url} failed: {}", error_chain(&error)))?
    {
        if body.len() + chunk.len() > max_body_bytes {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(RsHttpResponse {
        status,
        url,
        headers,
        body: STANDARD.encode(body),
        error: None,
    })
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{Arc, Mutex},
    };

    use axum::{
        Json, Router,
        body::Bytes,
        extract::Query,
        http::{HeaderMap as AxumHeaders, Method as AxumMethod, StatusCode as AxumStatus},
        response::{AppendHeaders, Response},
        routing::{any, get},
    };
    use serde_json::{Value, json};

    use super::*;

    /// What `/echo` saw.
    struct Echo {
        method: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Echo {
        /// Headers only, as a hop of `/redirect` recorded them.
        fn of_headers(headers: Vec<(String, String)>) -> Self {
            Self {
                method: String::new(),
                headers,
                body: vec![],
            }
        }

        fn read(response: &RsHttpResponse) -> Self {
            let value: Value = response.json().unwrap();
            Self {
                method: value["method"].as_str().unwrap().to_string(),
                headers: serde_json::from_value(value["headers"].clone()).unwrap(),
                body: STANDARD.decode(value["body"].as_str().unwrap()).unwrap(),
            }
        }

        fn values(&self, name: &str) -> Vec<&str> {
            self.headers
                .iter()
                .filter(|(header, _)| header.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
                .collect()
        }
    }

    async fn echo(method: AxumMethod, headers: AxumHeaders, body: Bytes) -> Json<Value> {
        let headers: Vec<(String, String)> = headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_string()))
            .collect();
        Json(json!({
            "method": method.as_str(),
            "headers": headers,
            "body": STANDARD.encode(body),
        }))
    }

    /// The headers each hop of `/redirect` received, in order.
    type Seen = Arc<Mutex<Vec<Vec<(String, String)>>>>;

    fn header_pairs(headers: &AxumHeaders) -> Vec<(String, String)> {
        headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_string()))
            .collect()
    }

    /// `/redirect?to=<url>&status=<code>&set=<set-cookie>…`: a redirect to `to` (302 by
    /// default), setting a host-only cookie, one for `a.example` and its subdomains, and
    /// each `set`. The headers it received are recorded in `seen`.
    async fn redirect(
        seen: Seen,
        headers: AxumHeaders,
        Query(query): Query<Vec<(String, String)>>,
    ) -> Response {
        seen.lock().unwrap().push(header_pairs(&headers));
        let value = |key: &str| {
            query
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        let status = value("status")
            .and_then(|status| status.parse().ok())
            .unwrap_or(302);
        let mut response = Response::new(axum::body::Body::empty());
        *response.status_mut() = AxumStatus::from_u16(status).unwrap();
        let answer = response.headers_mut();
        answer.insert(
            header::LOCATION,
            HeaderValue::from_str(&value("to").unwrap()).unwrap(),
        );
        let set = query
            .iter()
            .filter(|(name, _)| name == "set")
            .map(|(_, value)| value.as_str());
        for cookie in [
            "hop=1; Path=/",
            "wide=1; Domain=.a.example; Path=/; HttpOnly",
        ]
        .into_iter()
        .chain(set)
        {
            answer.append(header::SET_COOKIE, HeaderValue::from_str(cookie).unwrap());
        }
        response
    }

    /// A local server reached as `a.example`, `www.a.example` and `other.example` (the
    /// client resolves them to it) on two ports, the client, and what the hops of
    /// `/redirect` received.
    struct Site {
        client: Client,
        port: u16,
        other_port: u16,
        seen: Seen,
    }

    impl Site {
        async fn start() -> Self {
            let seen = Seen::default();
            let record = seen.clone();
            let router = Router::new()
                .route("/echo", any(echo))
                .route("/bytes", any(|body: Bytes| async move { body }))
                .route(
                    "/set-cookies",
                    get(|| async {
                        (
                            AppendHeaders([
                                (header::SET_COOKIE, "a=1; Path=/"),
                                (header::SET_COOKIE, "b=2; HttpOnly"),
                            ]),
                            "ok",
                        )
                    }),
                )
                .route(
                    "/redirect",
                    any(
                        move |headers: AxumHeaders, query: Query<Vec<(String, String)>>| {
                            redirect(record.clone(), headers, query)
                        },
                    ),
                )
                .route(
                    "/stream",
                    get(|| async {
                        // Chunked: no Content-Length.
                        let chunks = ["123", "456", "789"].map(|chunk| {
                            Ok::<_, std::io::Error>(Bytes::from_static(chunk.as_bytes()))
                        });
                        axum::body::Body::from_stream(futures::stream::iter(chunks))
                    }),
                )
                .route(
                    "/late-echo",
                    any(|method, headers, body| async move {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        echo(method, headers, body).await
                    }),
                )
                .route(
                    "/slow",
                    get(|| async {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        "late"
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address: SocketAddr = listener.local_addr().unwrap();
            let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let other_port = other.local_addr().unwrap().port();
            let other_router = router.clone();
            tokio::spawn(async move { axum::serve(listener, router).await });
            tokio::spawn(async move { axum::serve(other, other_router).await });
            let client = Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .gzip(true)
                .resolve("a.example", address)
                .resolve("www.a.example", address)
                .resolve("other.example", address)
                .build()
                .unwrap();
            Self {
                client,
                port: address.port(),
                other_port,
                seen,
            }
        }

        fn url(&self, host: &str, path: &str) -> String {
            format!("http://{host}:{}{path}", self.port)
        }

        /// `/redirect` from `host` to `to`.
        fn redirect(&self, host: &str, to: &str, status: u16) -> String {
            self.redirect_setting(host, to, status, &[])
        }

        /// `/redirect` from `host` to `to`, setting the cookies `set` too.
        fn redirect_setting(&self, host: &str, to: &str, status: u16, set: &[&str]) -> String {
            let mut path = format!("/redirect?status={status}&to={}", urlencoding::encode(to));
            for cookie in set {
                path.push_str(&format!("&set={}", urlencoding::encode(cookie)));
            }
            self.url(host, &path)
        }

        /// What the hops of `/redirect` received since the last time, in order.
        fn take_seen(&self) -> Vec<Echo> {
            std::mem::take(&mut *self.seen.lock().unwrap())
                .into_iter()
                .map(Echo::of_headers)
                .collect()
        }

        async fn call_with(
            &self,
            sessions: &SiteSessions,
            domains: &[&str],
            request: RsHttpRequest,
            limits: HttpLimits,
        ) -> Result<RsHttpResponse, String> {
            let mut http = PluginHttp::new(self.client.clone(), None, sessions.clone());
            http.declare_domains(&domains.iter().map(|d| d.to_string()).collect::<Vec<_>>());
            http_request(&self.client, sessions, &http.domains, request, limits).await
        }

        async fn call(&self, request: RsHttpRequest) -> Result<RsHttpResponse, String> {
            self.call_with(&SiteSessions::default(), &[], request, HttpLimits::plugin())
                .await
        }
    }

    fn session_cookie(name: &str, value: &str) -> RsCookie {
        RsCookie {
            domain: ".a.example".into(),
            name: name.into(),
            value: value.into(),
            path: "/".into(),
            ..Default::default()
        }
    }

    /// Sessions of this test only, with the session of `a.example`.
    fn sessions_with_a_example() -> (SiteSessions, impl Drop) {
        let sessions = SiteSessions::default();
        let guard = sessions.insert_for_tests(SiteSession {
            domain: "a.example".into(),
            user_agent: "Browser/1".into(),
            cookies: vec![
                session_cookie("clearance", "c"),
                session_cookie("sid", "session"),
            ],
            stored: 1,
        });
        (sessions, guard)
    }

    #[tokio::test]
    async fn repeated_headers_are_all_sent() {
        let site = Site::start().await;
        let response = site
            .call(
                RsHttpRequest::get(site.url("a.example", "/echo"))
                    .header("Accept", "text/html")
                    .header("Accept", "application/json")
                    .header("X-One", "1"),
            )
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        let echo = Echo::read(&response);
        assert_eq!(echo.method, "GET");
        assert_eq!(echo.values("accept"), ["text/html", "application/json"]);
        assert_eq!(echo.values("x-one"), ["1"]);
        // No user agent given, no session: the server's default one.
        assert_eq!(echo.values("user-agent"), [DEFAULT_USER_AGENT]);
    }

    #[tokio::test]
    async fn every_set_cookie_comes_back() {
        let site = Site::start().await;
        let response = site
            .call(RsHttpRequest::get(site.url("a.example", "/set-cookies")))
            .await
            .unwrap();
        assert_eq!(
            response.headers_named("set-cookie").collect::<Vec<_>>(),
            ["a=1; Path=/", "b=2; HttpOnly"]
        );
        assert_eq!(response.text(), "ok");
        assert_eq!(response.url, site.url("a.example", "/set-cookies"));
    }

    #[tokio::test]
    async fn the_body_goes_both_ways_in_base64() {
        let site = Site::start().await;
        let bytes: Vec<u8> = (0..=255).collect();
        let response = site
            .call(RsHttpRequest::new("post", site.url("a.example", "/bytes")).body(&bytes))
            .await
            .unwrap();
        assert_eq!(response.bytes(), bytes);
        let echoed = site
            .call(RsHttpRequest::new("PUT", site.url("a.example", "/echo")).body(&bytes))
            .await
            .unwrap();
        let echo = Echo::read(&echoed);
        assert_eq!(echo.method, "PUT");
        assert_eq!(echo.body, bytes);
    }

    #[tokio::test]
    async fn redirects_keep_their_cookies_and_the_requests_own_on_its_origin_only() {
        let site = Site::start().await;
        let request = |url: String| {
            RsHttpRequest::get(url)
                .header("Cookie", "own=1; hop=mine")
                .header("Authorization", "Bearer secret")
                .header("X-Kept", "1")
        };

        // Same host: its own cookies go, those set along the way win for their name.
        let same = site
            .call(request(site.redirect(
                "a.example",
                &site.url("a.example", "/echo"),
                302,
            )))
            .await
            .unwrap();
        assert_eq!(same.url, site.url("a.example", "/echo"));
        let echo = Echo::read(&same);
        assert_eq!(echo.values("cookie"), ["own=1; hop=1; wide=1"]);
        assert_eq!(echo.values("authorization"), ["Bearer secret"]);
        assert_eq!(echo.values("x-kept"), ["1"]);

        // Another host: the request's own cookie and authorization stay behind; the
        // cookie set for `a.example` and its subdomains goes, the host-only one doesn't.
        let other = site
            .call(request(site.redirect(
                "a.example",
                &site.url("www.a.example", "/echo"),
                301,
            )))
            .await
            .unwrap();
        assert_eq!(other.url, site.url("www.a.example", "/echo"));
        let echo = Echo::read(&other);
        assert_eq!(echo.values("cookie"), ["wide=1"]);
        assert!(echo.values("authorization").is_empty());
        assert_eq!(echo.values("x-kept"), ["1"]);

        // A host the cookies aren't for gets none of them.
        let unrelated = site
            .call(request(site.redirect(
                "a.example",
                &site.url("other.example", "/echo"),
                302,
            )))
            .await
            .unwrap();
        assert!(Echo::read(&unrelated).values("cookie").is_empty());
    }

    #[tokio::test]
    async fn redirects_follow_the_method_rules() {
        let site = Site::start().await;
        let post = |status: u16| {
            RsHttpRequest::new(
                "POST",
                site.redirect("a.example", &site.url("a.example", "/echo"), status),
            )
            .header("Content-Type", "application/json")
            .body("{}")
        };
        for status in [301, 302, 303] {
            let echo = Echo::read(&site.call(post(status)).await.unwrap());
            assert_eq!(echo.method, "GET", "{status}");
            assert!(echo.body.is_empty(), "{status}");
            assert!(echo.values("content-type").is_empty(), "{status}");
        }
        for status in [307, 308] {
            let echo = Echo::read(&site.call(post(status)).await.unwrap());
            assert_eq!(echo.method, "POST", "{status}");
            assert_eq!(echo.body, b"{}", "{status}");
            assert_eq!(
                echo.values("content-type"),
                ["application/json"],
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn no_redirect_answers_the_redirect_itself() {
        let site = Site::start().await;
        let target = site.url("a.example", "/echo");
        let mut request = RsHttpRequest::get(site.redirect("a.example", &target, 302));
        request.no_redirect = true;
        let response = site.call(request).await.unwrap();
        assert_eq!(response.status, 302);
        assert_eq!(response.header("location"), Some(target.as_str()));
        assert_eq!(response.headers_named("set-cookie").count(), 2);
    }

    #[tokio::test]
    async fn too_many_redirects_is_an_error() {
        let site = Site::start().await;
        // Each hop redirects to the next, one more than allowed.
        let mut url = site.url("a.example", "/echo");
        for _ in 0..=MAX_REDIRECTS {
            url = site.redirect("a.example", &url, 302);
        }
        let error = site.call(RsHttpRequest::get(url)).await.unwrap_err();
        assert!(error.contains("redirects"), "{error}");
        // At the limit, it is followed.
        let mut url = site.url("a.example", "/echo");
        for _ in 0..MAX_REDIRECTS {
            url = site.redirect("a.example", &url, 302);
        }
        assert_eq!(
            site.call(RsHttpRequest::get(url)).await.unwrap().status,
            200
        );
    }

    #[tokio::test]
    async fn a_session_goes_to_declared_domains_only() {
        let site = Site::start().await;
        let (sessions, _guard) = sessions_with_a_example();
        let request = |host: &str| {
            RsHttpRequest::get(site.url(host, "/echo"))
                .header("Cookie", "sid=own")
                .header("User-Agent", "Plugin/1")
        };

        // Declared: the domain and its subdomains get the session, the request's own
        // cookie winning for its name, the user agent always the session's.
        for host in ["a.example", "www.a.example"] {
            let response = site
                .call_with(
                    &sessions,
                    &["a.example"],
                    request(host),
                    HttpLimits::plugin(),
                )
                .await
                .unwrap();
            let echo = Echo::read(&response);
            assert_eq!(echo.values("cookie"), ["sid=own; clearance=c"], "{host}");
            assert_eq!(echo.values("user-agent"), ["Browser/1"], "{host}");
        }

        // Not declared (nothing, another site, or invalid domains): no session, even
        // though one is stored.
        for domains in [
            &[][..],
            &["other.example"][..],
            &["www.a.example"][..],
            &["127.0.0.1", "a example", "example"][..],
        ] {
            let response = site
                .call_with(
                    &sessions,
                    domains,
                    request("a.example"),
                    HttpLimits::plugin(),
                )
                .await
                .unwrap();
            let echo = Echo::read(&response);
            assert_eq!(echo.values("cookie"), ["sid=own"], "{domains:?}");
            assert_eq!(echo.values("user-agent"), ["Plugin/1"], "{domains:?}");
        }
    }

    #[tokio::test]
    async fn a_redirect_to_a_declared_domain_gets_its_session() {
        let site = Site::start().await;
        let (sessions, _guard) = sessions_with_a_example();
        let call = |request: RsHttpRequest| {
            site.call_with(&sessions, &["a.example"], request, HttpLimits::plugin())
        };

        // From an undeclared host to a declared one: the session only on the last hop.
        let response = call(
            RsHttpRequest::get(site.redirect(
                "other.example",
                &site.url("www.a.example", "/echo"),
                302,
            ))
            .header("Cookie", "sid=own"),
        )
        .await
        .unwrap();
        let [undeclared] = &site.take_seen()[..] else {
            panic!("one hop of /redirect");
        };
        assert_eq!(undeclared.values("cookie"), ["sid=own"]);
        assert_eq!(undeclared.values("user-agent"), [DEFAULT_USER_AGENT]);
        let echo = Echo::read(&response);
        // `sid=own` was for other.example only; `hop`/`wide` were set by other.example
        // (`wide` refused: its domain isn't other.example's).
        assert_eq!(echo.values("cookie"), ["clearance=c; sid=session"]);
        assert_eq!(echo.values("user-agent"), ["Browser/1"]);

        // From a declared host to an undeclared one: the session only on the first hop.
        let response = call(RsHttpRequest::get(site.redirect(
            "a.example",
            &site.url("other.example", "/echo"),
            302,
        )))
        .await
        .unwrap();
        let [declared] = &site.take_seen()[..] else {
            panic!("one hop of /redirect");
        };
        assert_eq!(declared.values("cookie"), ["clearance=c; sid=session"]);
        assert_eq!(declared.values("user-agent"), ["Browser/1"]);
        let echo = Echo::read(&response);
        assert!(echo.values("cookie").is_empty());
        assert_eq!(echo.values("user-agent"), [DEFAULT_USER_AGENT]);

        // A cookie of the site set along the way wins over the session's of its name.
        let response = call(RsHttpRequest::get(site.redirect_setting(
            "a.example",
            &site.url("www.a.example", "/echo"),
            302,
            &["sid=hop; Domain=.a.example; Path=/"],
        )))
        .await
        .unwrap();
        let echo = Echo::read(&response);
        assert_eq!(echo.values("cookie"), ["wide=1; sid=hop; clearance=c"]);
        assert_eq!(echo.values("user-agent"), ["Browser/1"]);
    }

    #[tokio::test]
    async fn invalid_calls_and_limits_are_errors() {
        let site = Site::start().await;
        for url in ["ftp://a.example/file", "not a url", "file:///etc/hosts"] {
            assert!(site.call(RsHttpRequest::get(url)).await.is_err(), "{url}");
        }
        let error = site
            .call(RsHttpRequest::get(site.url("a.example", "/echo")).header("Bad Name", "1"))
            .await
            .unwrap_err();
        assert!(error.contains("invalid header"), "{error}");
        let mut bad_body = RsHttpRequest::new("POST", site.url("a.example", "/echo"));
        bad_body.body = Some("not base64!".into());
        assert!(site.call(bad_body).await.is_err());

        // A network failure: nothing listens there.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_url = format!("http://{}/", closed.local_addr().unwrap());
        drop(closed);
        assert!(site.call(RsHttpRequest::get(closed_url)).await.is_err());

        let small = HttpLimits {
            max_body_bytes: 4,
            timeout: Duration::from_secs(10),
        };
        let error = site
            .call_with(
                &SiteSessions::default(),
                &[],
                RsHttpRequest::new("POST", site.url("a.example", "/bytes")).body("12345"),
                small,
            )
            .await
            .unwrap_err();
        assert!(error.contains("over 4 bytes"), "{error}");
        let exact = site
            .call_with(
                &SiteSessions::default(),
                &[],
                RsHttpRequest::new("POST", site.url("a.example", "/bytes")).body("1234"),
                small,
            )
            .await
            .unwrap();
        assert_eq!(exact.text(), "1234");
        // A streamed body, without Content-Length: over the limit as its chunks come.
        let no_sessions = SiteSessions::default();
        let stream = |limits| {
            site.call_with(
                &no_sessions,
                &[],
                RsHttpRequest::get(site.url("a.example", "/stream")),
                limits,
            )
        };
        let error = stream(small).await.unwrap_err();
        assert!(error.contains("over 4 bytes"), "{error}");
        let whole = stream(HttpLimits {
            max_body_bytes: 9,
            timeout: Duration::from_secs(10),
        })
        .await
        .unwrap();
        assert_eq!(whole.header("content-length"), None);
        assert_eq!(whole.text(), "123456789");

        let quick = HttpLimits {
            max_body_bytes: MAX_BODY_BYTES,
            timeout: Duration::from_millis(200),
        };
        let error = site
            .call_with(
                &SiteSessions::default(),
                &[],
                RsHttpRequest::get(site.url("a.example", "/slow")),
                quick,
            )
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_blocking_plugin_thread_gets_its_answer_from_the_runtime() {
        let site = Site::start().await;
        let (sessions, _guard) = sessions_with_a_example();
        let mut http = PluginHttp::new(
            site.client.clone(),
            Some(tokio::runtime::Handle::current()),
            sessions,
        );
        http.declare_domains(&["a.example".to_string()]);
        let url = site.url("www.a.example", "/echo");
        // As a plugin call runs: on a blocking thread.
        let response = tokio::task::spawn_blocking(move || {
            http.request_blocking(RsHttpRequest::get(url), None)
        })
        .await
        .unwrap();
        let echo = Echo::read(&response);
        assert_eq!(echo.values("user-agent"), ["Browser/1"]);

        let no_runtime = PluginHttp::new(site.client.clone(), None, SiteSessions::default());
        let url = site.url("a.example", "/echo");
        let response = tokio::task::spawn_blocking(move || {
            no_runtime.request_blocking(RsHttpRequest::get(url), None)
        })
        .await
        .unwrap();
        assert_eq!(response.status, 0);
        let error = response.error.unwrap_or_default();
        assert!(error.contains("no runtime"), "{error}");
    }

    /// A wasm plugin (text format) whose `infos` declare `domains` and allow two
    /// instances, and whose `fetch` passes its input to `rs_http_request` and answers what
    /// it returns.
    fn http_plugin_wat(domains: &[&str]) -> String {
        let infos = json!({
            "name": "http-test",
            "capabilities": [],
            "publisher": "test",
            "description": "test",
            "version": 1,
            "interfaceVersion": 1,
            "maxInstances": 2,
            "domains": domains,
        })
        .to_string();
        let length = infos.len();
        let data = infos.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            r#"(module
  (import "extism:host/env" "input_offset" (func $input_offset (result i64)))
  (import "extism:host/env" "output_set" (func $output_set (param i64 i64)))
  (import "extism:host/env" "alloc" (func $alloc (param i64) (result i64)))
  (import "extism:host/env" "store_u8" (func $store_u8 (param i64 i32)))
  (import "extism:host/env" "length" (func $length (param i64) (result i64)))
  (import "extism:host/user" "rs_http_request" (func $http (param i64) (result i64)))
  (memory (export "memory") 1)
  (data (i32.const 0) "{data}")
  (func (export "infos") (result i32)
    (local $out i64) (local $i i32)
    (local.set $out (call $alloc (i64.const {length})))
    (block $done (loop $copy
      (br_if $done (i32.ge_u (local.get $i) (i32.const {length})))
      (call $store_u8
        (i64.add (local.get $out) (i64.extend_i32_u (local.get $i)))
        (i32.load8_u (local.get $i)))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br $copy)))
    (call $output_set (local.get $out) (i64.const {length}))
    (i32.const 0))
  (func (export "fetch") (result i32)
    (local $out i64)
    (local.set $out (call $http (call $input_offset)))
    (call $output_set (local.get $out) (call $length (local.get $out)))
    (i32.const 0)))"#
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_plugin_gets_the_sessions_of_its_declared_domains_in_every_instance() {
        use crate::plugins::{compile_plugin, host::PluginHost};
        let site = Site::start().await;
        let (sessions, _guard) = sessions_with_a_example();
        let http = PluginHttp::new(
            site.client.clone(),
            Some(tokio::runtime::Handle::current()),
            sessions,
        );
        let wat = http_plugin_wat(&["a.example"]);
        let plugin = tokio::task::spawn_blocking(move || {
            let host = PluginHost::with_http(
                std::sync::Arc::new(crate::plugins::host::plugin_cache()),
                "http-test.wasm",
                http,
            );
            compile_plugin(
                extism::Manifest::new([extism::Wasm::data(wat.into_bytes())]),
                "http-test.wasm".to_string(),
                "http-test.wasm".into(),
                host,
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(plugin.infos.domains, ["a.example"]);

        // Two calls at once: the second runs on an instance made after the infos were
        // read. Both get the session.
        let call = |plugin: crate::domain::plugin::LoadedPlugin, url: String| async move {
            let extism::convert::Json(response) = plugin
                .call::<_, extism::convert::Json<RsHttpResponse>>(
                    "fetch",
                    extism::convert::Json(RsHttpRequest::get(url).header("User-Agent", "Plugin/1")),
                )
                .await
                .unwrap();
            response
        };
        let started = std::time::Instant::now();
        let first = tokio::spawn(call(
            plugin.clone(),
            site.url("www.a.example", "/late-echo"),
        ));
        let second = tokio::spawn(call(plugin.clone(), site.url("a.example", "/late-echo")));
        let responses = [first.await.unwrap(), second.await.unwrap()];
        // Each answer takes 300 ms: one instance would take 600 ms for both.
        assert!(started.elapsed() < Duration::from_millis(550));
        for response in responses {
            let echo = Echo::read(&response);
            assert_eq!(echo.values("user-agent"), ["Browser/1"]);
            assert_eq!(echo.values("cookie"), ["clearance=c; sid=session"]);
        }
        // A host not declared: the plugin's own user agent.
        let response = call(plugin.clone(), site.url("other.example", "/echo")).await;
        assert_eq!(Echo::read(&response).values("user-agent"), ["Plugin/1"]);

        // A call without answer is one the plugin gets: status 0 and why.
        let response = call(plugin.clone(), "ftp://a.example/".to_string()).await;
        assert_eq!(response.status, 0);
        assert_eq!(response.url, "ftp://a.example/");
        let error = response.error.unwrap_or_default();
        assert!(error.contains("only http and https"), "{error}");

        // So is an argument that isn't a JSON request.
        let extism::convert::Json(response) = plugin
            .call::<_, extism::convert::Json<RsHttpResponse>>("fetch", "not json".to_string())
            .await
            .unwrap();
        assert_eq!(response.status, 0);
        let error = response.error.unwrap_or_default();
        assert!(error.contains("isn't a JSON RsHttpRequest"), "{error}");
    }

    #[test]
    fn a_public_suffix_takes_no_cookie_for_other_sites() {
        let from = Url::parse("https://evil.co.uk/").unwrap();
        let mut jar = CallJar::default();
        jar.store(
            &from,
            [
                HeaderValue::from_static("sid=attacker; Domain=co.uk; Path=/"),
                HeaderValue::from_static("own=1; Domain=evil.co.uk; Path=/"),
            ]
            .iter(),
        );
        let to = Url::parse("https://bank.co.uk/").unwrap();
        assert!(jar.pairs_for(&to).is_empty());
        assert_eq!(jar.pairs_for(&from), [("own".into(), "1".into())]);
        // A registrable domain still covers its subdomains.
        let mut jar = CallJar::default();
        let www = Url::parse("https://www.a.example.co.uk/").unwrap();
        jar.store(
            &www,
            [HeaderValue::from_static("site=1; Domain=a.example.co.uk")].iter(),
        );
        let api = Url::parse("https://api.a.example.co.uk/").unwrap();
        assert_eq!(jar.pairs_for(&api), [("site".into(), "1".into())]);
    }

    #[test]
    fn a_cookie_expiring_during_the_call_is_no_longer_sent() {
        let url = Url::parse("https://a.example/").unwrap();
        let mut jar = CallJar::default();
        jar.store(
            &url,
            [
                HeaderValue::from_static("short=1; Max-Age=1"),
                HeaderValue::from_static("long=1; Max-Age=3600"),
                HeaderValue::from_static("dated=1; Expires=Fri, 01 Jan 2100 00:00:00 GMT"),
                HeaderValue::from_static("session=1"),
            ]
            .iter(),
        );
        let now = chrono::Utc::now();
        let names = |pairs: Vec<(String, String)>| {
            pairs.into_iter().map(|(name, _)| name).collect::<Vec<_>>()
        };
        assert_eq!(
            names(jar.pairs_at(&url, now)),
            ["short", "long", "dated", "session"]
        );
        // Any Max-Age of 0 or less removes it, the lowest too.
        let mut removed = CallJar::default();
        removed.store(
            &url,
            [
                HeaderValue::from_static("low=1; Max-Age=-9223372036854775808"),
                HeaderValue::from_static("high=1; Max-Age=9223372036854775807"),
            ]
            .iter(),
        );
        assert_eq!(removed.removed_at(&url, now), ["low"]);
        assert_eq!(names(removed.pairs_at(&url, now)), ["high"]);
        // Two seconds later: the short one is gone, and stops the others of its name.
        let later = now + chrono::TimeDelta::seconds(2);
        assert_eq!(
            names(jar.pairs_at(&url, later)),
            ["long", "dated", "session"]
        );
        assert_eq!(jar.removed_at(&url, later), ["short"]);
    }

    #[test]
    fn set_cookies_are_kept_for_their_hosts() {
        let url = |url: &str| Url::parse(url).unwrap();
        let value = |value: &'static str| HeaderValue::from_static(value);
        let mut jar = CallJar::default();
        jar.store(
            &url("https://www.a.example/"),
            [
                value("host=1; Path=/"),
                value("parent=1; Domain=a.example"),
                value("sub=1; Domain=.www.a.example"),
                // Not this host's domain, nor one of its parents: ignored.
                value("other=1; Domain=other.example"),
                value("child=1; Domain=x.www.a.example"),
                value("tld=1; Domain=example"),
                value("=nameless"),
            ]
            .iter(),
        );
        let names = |jar: &CallJar, at: &str| -> Vec<String> {
            jar.pairs_for(&url(at))
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        };
        assert_eq!(
            names(&jar, "https://www.a.example/x"),
            ["host", "parent", "sub"]
        );
        assert_eq!(
            names(&jar, "https://WWW.a.example./x"),
            ["host", "parent", "sub"]
        );
        assert_eq!(names(&jar, "https://cdn.www.a.example/"), ["parent", "sub"]);
        assert_eq!(names(&jar, "https://a.example/"), ["parent"]);
        assert!(names(&jar, "https://other.example/").is_empty());

        // A new value replaces the old one; an expired cookie removes it.
        jar.store(
            &url("https://www.a.example/"),
            [
                value("host=2"),
                value("parent=gone; Domain=a.example; Max-Age=0"),
                value("sub=gone; Domain=www.a.example; Expires=Thu, 01-Jan-1970 00:00:00 GMT"),
            ]
            .iter(),
        );
        assert_eq!(
            jar.pairs_for(&url("https://www.a.example/")),
            [("host".to_string(), "2".to_string())]
        );
    }

    #[tokio::test]
    async fn credentials_stay_on_the_requests_origin() {
        let site = Site::start().await;
        let request = |url: String, host: &str| {
            RsHttpRequest::get(url)
                .header("Cookie", "own=1")
                .header("Authorization", "Bearer secret")
                .header("Proxy-Authorization", "Basic secret")
                .header("Host", host)
        };

        // Another port of the same host: the request's credentials and its Host stay
        // behind; the cookies set along the way go (a cookie has no port).
        let own_host = format!("a.example:{}", site.port);
        let other_port = format!("http://a.example:{}/echo", site.other_port);
        let response = site
            .call(request(
                site.redirect("a.example", &other_port, 302),
                &own_host,
            ))
            .await
            .unwrap();
        assert_eq!(response.url, other_port);
        let echo = Echo::read(&response);
        assert_eq!(echo.values("cookie"), ["hop=1; wide=1"]);
        assert!(echo.values("authorization").is_empty());
        assert!(echo.values("proxy-authorization").is_empty());
        assert_eq!(
            echo.values("host"),
            [format!("a.example:{}", site.other_port)]
        );

        // The same origin: all of them go, its Host too.
        let response = site
            .call(request(site.url("a.example", "/echo"), "alias.example"))
            .await
            .unwrap();
        let echo = Echo::read(&response);
        assert_eq!(echo.values("cookie"), ["own=1"]);
        assert_eq!(echo.values("authorization"), ["Bearer secret"]);
        assert_eq!(echo.values("proxy-authorization"), ["Basic secret"]);
        assert_eq!(echo.values("host"), ["alias.example"]);
    }

    #[test]
    fn a_downgrade_to_http_drops_the_credentials() {
        let url = |url: &str| Url::parse(url).unwrap();
        let own = [
            ("Cookie", "own=1"),
            ("Authorization", "Bearer secret"),
            ("Proxy-Authorization", "Basic secret"),
            ("Host", "a.example"),
            ("X-Kept", "1"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()));
        let names = |origin: &str, at: &str| -> Vec<String> {
            let origin = Origin::of(&url(origin));
            let at = url(at);
            let hop = Hop {
                url: &at,
                origin: &origin,
                body_dropped: false,
            };
            hop_header_pairs(&hop, &own, &CallJar::default(), None)
                .into_iter()
                .map(|(name, _)| name.to_ascii_lowercase())
                .collect()
        };
        let everything = [
            "authorization",
            "proxy-authorization",
            "host",
            "x-kept",
            "cookie",
            "user-agent",
        ];
        assert_eq!(
            names("https://a.example/", "https://a.example:443/x"),
            everything
        );
        // https to http: another origin, and another port (443, 80).
        assert_eq!(
            names("https://a.example/", "http://a.example/x"),
            ["x-kept", "user-agent"]
        );
        // The same port: the Host stays, not the credentials.
        assert_eq!(
            names("https://a.example:8080/", "http://a.example:8080/x"),
            ["host", "x-kept", "user-agent"]
        );
    }

    #[tokio::test]
    async fn a_cookie_removed_along_the_way_stops_the_requests_own_and_the_sessions() {
        let site = Site::start().await;
        let (sessions, _guard) = sessions_with_a_example();
        let response = site
            .call_with(
                &sessions,
                &["a.example"],
                RsHttpRequest::get(site.redirect_setting(
                    "a.example",
                    &site.url("a.example", "/echo"),
                    302,
                    &[
                        "sid=; Max-Age=0",
                        "own=; Expires=Thu, 01 Jan 1970 00:00:00 UTC",
                        // Removed for another path only: the request's own still goes.
                        "keep=; Path=/elsewhere; Max-Age=0",
                    ],
                ))
                .header("Cookie", "own=1; keep=1; sid=mine"),
                HttpLimits::plugin(),
            )
            .await
            .unwrap();
        let [first] = &site.take_seen()[..] else {
            panic!("one hop of /redirect");
        };
        assert_eq!(
            first.values("cookie"),
            ["own=1; keep=1; sid=mine; clearance=c"]
        );
        let echo = Echo::read(&response);
        assert_eq!(
            echo.values("cookie"),
            ["keep=1; hop=1; wide=1; clearance=c"]
        );
        assert_eq!(echo.values("user-agent"), ["Browser/1"]);
    }

    #[test]
    fn a_secure_cookie_goes_to_https_only() {
        let url = |url: &str| Url::parse(url).unwrap();
        let value = |value: &'static str| HeaderValue::from_static(value);
        let mut jar = CallJar::default();
        jar.store(
            &url("https://a.example/"),
            [value("s=1; Secure; Path=/"), value("plain=1; Path=/")].iter(),
        );
        // A Secure cookie an http answer sets is ignored.
        jar.store(&url("http://a.example/"), [value("t=1; Secure")].iter());
        let names = |at: &str| -> Vec<String> {
            jar.pairs_for(&url(at))
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        };
        assert_eq!(names("https://a.example/x"), ["s", "plain"]);
        assert_eq!(names("http://a.example/x"), ["plain"]);
    }

    #[test]
    fn an_ip_address_takes_its_exact_self_only() {
        let url = |url: &str| Url::parse(url).unwrap();
        let value = |value: &'static str| HeaderValue::from_static(value);
        let mut jar = CallJar::default();
        jar.store(
            &url("http://127.0.0.1/"),
            [
                value("exact=1; Domain=127.0.0.1"),
                value("none=1"),
                value("suffix=1; Domain=0.0.1"),
                value("dot=1; Domain=.0.1"),
            ]
            .iter(),
        );
        jar.store(
            &url("http://[::1]/"),
            [value("v6=1; Domain=::1"), value("v6suffix=1; Domain=1")].iter(),
        );
        let names = |at: &str| -> Vec<String> {
            jar.pairs_for(&url(at))
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        };
        assert_eq!(names("http://127.0.0.1/"), ["exact", "none"]);
        assert_eq!(names("http://[::1]/"), ["v6"]);
        // A leading dot is stripped once, not more.
        let mut jar = CallJar::default();
        jar.store(
            &url("https://www.a.example/"),
            [
                value("one=1; Domain=.a.example"),
                value("two=1; Domain=..a.example"),
            ]
            .iter(),
        );
        let names: Vec<String> = jar
            .pairs_for(&url("https://www.a.example/"))
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["one"]);
    }

    #[test]
    fn cookies_go_to_their_paths_the_longer_first() {
        let url = |url: &str| Url::parse(url).unwrap();
        let value = |value: &'static str| HeaderValue::from_static(value);
        let mut jar = CallJar::default();
        jar.store(
            &url("https://a.example/dir/page"),
            [
                // No Path: the link's directory, /dir.
                value("d=1"),
                value("r=1; Path=/"),
                value("p=1; Path=/dir/sub"),
                // Not starting with a slash: the default path too.
                value("x=1; Path=nope"),
            ]
            .iter(),
        );
        let names = |jar: &CallJar, at: &str| -> Vec<String> {
            jar.pairs_for(&url(at))
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        };
        assert_eq!(
            names(&jar, "https://a.example/dir/sub/z"),
            ["p", "d", "x", "r"]
        );
        assert_eq!(names(&jar, "https://a.example/dir/page"), ["d", "x", "r"]);
        assert_eq!(names(&jar, "https://a.example/dir"), ["d", "x", "r"]);
        // `/dir` isn't a parent of `/dirt`.
        assert_eq!(names(&jar, "https://a.example/dirt"), ["r"]);
        assert_eq!(names(&jar, "https://a.example/"), ["r"]);

        // A removal takes the same name, domain and path: `d` at /dir (the default path
        // of /dir/other) goes; `r` removed at /dir only is another cookie, `r` at / stays.
        jar.store(
            &url("https://a.example/dir/other"),
            [value("d=; Max-Age=0"), value("r=; Path=/dir; Max-Age=0")].iter(),
        );
        assert_eq!(names(&jar, "https://a.example/dir/page"), ["x", "r"]);
        assert_eq!(
            jar.removed_for(&url("https://a.example/dir/page")),
            ["d", "r"]
        );
        assert!(jar.removed_for(&url("https://a.example/")).is_empty());
    }

    #[test]
    fn a_host_only_cookie_replaces_a_domain_one_of_the_same_name() {
        let url = |url: &str| Url::parse(url).unwrap();
        let value = |value: &'static str| HeaderValue::from_static(value);
        let mut jar = CallJar::default();
        let a = url("https://a.example/");
        let www = url("https://www.a.example/");
        jar.store(
            &a,
            [
                value("c=1; Domain=a.example"),
                value("e=1; Domain=a.example"),
            ]
            .iter(),
        );
        assert_eq!(jar.pairs_for(&www).len(), 2);
        // Host-only now: one cookie, for a.example only.
        jar.store(&a, [value("c=2"), value("e=; Max-Age=0")].iter());
        assert_eq!(jar.pairs_for(&a), [("c".to_string(), "2".to_string())]);
        assert!(jar.pairs_for(&www).is_empty());
        assert_eq!(jar.0.len(), 2);
    }

    #[test]
    fn cookie_dates_are_read_as_browsers_do() {
        let expected = chrono::NaiveDate::from_ymd_opt(2015, 10, 21)
            .unwrap()
            .and_hms_opt(7, 28, 0)
            .unwrap()
            .and_utc();
        for date in [
            "Wed, 21 Oct 2015 07:28:00 GMT",
            "Wed, 21 Oct 2015 07:28:00 UTC",
            // RFC 850: a full weekday, a two-digit year.
            "Wednesday, 21-Oct-15 07:28:00 GMT",
            // A wrong weekday is ignored.
            "Mon, 21 Oct 2015 07:28:00 GMT",
            // So is an offset: the time is UTC.
            "Wed, 21 Oct 2015 07:28:00 -0500",
            "Wed, 21-Oct-2015 07:28:00 +0100",
            // asctime.
            "Wed Oct 21 07:28:00 2015",
            "21 october 2015 7:28:0",
        ] {
            assert_eq!(parse_cookie_date(date), Some(expected), "{date}");
        }
        for date in [
            "",
            "tomorrow",
            "Wed, 21 Oct 2015",
            "Wed, 32 Oct 2015 07:28:00 GMT",
            "Wed, 21 Oct 2015 24:28:00 GMT",
            "Wed, 21 Oct 1600 07:28:00 GMT",
            "Wed, 31 Feb 2015 07:28:00 GMT",
        ] {
            assert_eq!(parse_cookie_date(date), None, "{date}");
        }
        assert_eq!(
            parse_cookie_date("Thu, 01-Jan-70 00:00:00 GMT"),
            chrono::DateTime::from_timestamp(0, 0)
        );

        // Any of them removes a cookie when past.
        let url = Url::parse("https://a.example/").unwrap();
        let mut jar = CallJar::default();
        jar.store(
            &url,
            [
                HeaderValue::from_static("a=1"),
                HeaderValue::from_static("b=1"),
            ]
            .iter(),
        );
        jar.store(
            &url,
            [
                HeaderValue::from_static("a=; Expires=Thursday, 01-Jan-70 00:00:00 UTC"),
                // Max-Age wins over Expires, in any order.
                HeaderValue::from_static("b=2; Max-Age=60; Expires=Thu, 01 Jan 1970 00:00:00 GMT"),
            ]
            .iter(),
        );
        assert_eq!(jar.pairs_for(&url), [("b".to_string(), "2".to_string())]);
    }

    #[test]
    fn a_call_never_outlasts_the_plugin_call() {
        let limit = Duration::from_secs(30);
        // No plugin time limit: the call's own.
        assert_eq!(call_timeout(limit, None), Some(limit));
        assert_eq!(
            call_timeout(limit, Some(Duration::from_secs(60))),
            Some(limit)
        );
        assert_eq!(
            call_timeout(limit, Some(Duration::from_millis(1500))),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(call_timeout(limit, Some(Duration::ZERO)), None);

        // No time left: answered at once, without making the call.
        let http = PluginHttp::new(server_http_client().unwrap(), None, SiteSessions::default());
        let response = http.request_blocking(
            RsHttpRequest::get("http://a.example/"),
            Some(Duration::ZERO),
        );
        assert_eq!(response.status, 0);
        assert_eq!(response.url, "http://a.example/");
        let error = response.error.unwrap_or_default();
        assert!(error.contains("no time left"), "{error}");
    }
}
