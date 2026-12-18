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
    model::site_sessions::{SiteSessions, apply_site_session, host_of, normalize_domain},
    plugins::{
        PLUGIN_CALL_TIMEOUT,
        sources::{DEFAULT_USER_AGENT, cookie_goes_to},
    },
};

/// Redirects followed in one call, at most.
const MAX_REDIRECTS: usize = 10;
/// A body beyond this is an error, never a cut one.
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
/// A call (all its hops) takes at most this, or the plugin call's timeout if shorter.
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
    /// waits for its answer. No runtime worker is blocked and no runtime is made. A call
    /// that gets no answer is one too: status 0 and its `error`, so the plugin handles it
    /// as a failed request of its own instead of its whole call failing.
    pub fn request_blocking(&self, request: RsHttpRequest) -> RsHttpResponse {
        let url = request.url.clone();
        let failed =
            |error: &str| RsHttpResponse::failed(&url, format!("rs_http_request: {error}"));
        let Some(runtime) = self.runtime.as_ref() else {
            return failed("no runtime to make the call");
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        let http = self.clone();
        runtime.spawn(async move {
            let result = http_request(
                &http.client,
                &http.sessions,
                &http.domains,
                request,
                HttpLimits::plugin(),
            )
            .await;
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
    let origin_host = url.host_str().map(str::to_string);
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
        let same_host = url.host_str().map(str::to_string) == origin_host;
        let session = hop_session(&url, sessions, domains);
        let headers = hop_headers(
            &url,
            &request.headers,
            same_host,
            body_dropped,
            &jar,
            session.as_ref(),
        )?;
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

/// The headers of one hop, as [`hop_header_pairs`] gives them.
fn hop_headers(
    url: &Url,
    own: &[(String, String)],
    same_host: bool,
    body_dropped: bool,
    jar: &CallJar,
    session: Option<&SiteSession>,
) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for (name, value) in hop_header_pairs(url, own, same_host, body_dropped, jar, session) {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("invalid header '{name}'"))?;
        let value = HeaderValue::from_str(&value)
            .map_err(|_| format!("invalid value of the header '{name}'"))?;
        // Appended: a name given several times sends each value.
        headers.append(name, value);
    }
    Ok(headers)
}

/// The headers of one hop to `url`, in order:
/// - the request's own, except its `Cookie` and `Authorization` on a hop to another host
///   than the request's, and its body's headers once a redirect dropped the body;
/// - one `Cookie` header: the request's own cookies (on its host only) and those set by
///   the earlier hops for this host, these winning for the same name;
/// - with a session: its cookies too, those above winning for the same name, and its user
///   agent instead of any other ([`apply_site_session`]);
/// - without one, the server's default user agent when the request has none.
fn hop_header_pairs(
    url: &Url,
    own: &[(String, String)],
    same_host: bool,
    body_dropped: bool,
    jar: &CallJar,
    session: Option<&SiteSession>,
) -> Vec<(String, String)> {
    let is = |name: &str, other: &str| name.trim().eq_ignore_ascii_case(other);
    let mut own_cookies = vec![];
    let mut headers: Vec<(String, String)> = vec![];
    for (name, value) in own {
        if is(name, "cookie") {
            if same_host {
                own_cookies.extend(cookie_pairs(value));
            }
            continue;
        }
        if !same_host && is(name, "authorization") {
            continue;
        }
        if body_dropped && (is(name, "content-type") || is(name, "content-length")) {
            continue;
        }
        headers.push((name.clone(), value.clone()));
    }
    let set = jar.pairs_for(url);
    own_cookies.retain(|(name, _)| !set.iter().any(|(set_name, _)| set_name == name));
    let cookies: Vec<String> = own_cookies
        .into_iter()
        .chain(set)
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    if !cookies.is_empty() {
        headers.push(("Cookie".to_string(), cookies.join("; ")));
    }
    if let Some(session) = session {
        return with_session(url, headers, session);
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

/// A cookie set by a hop of the call.
#[derive(Debug, Clone)]
struct JarCookie {
    name: String,
    value: String,
    /// Lowercase, without leading dot.
    domain: String,
    /// Set without a `Domain` attribute: for its host only, not its subdomains.
    host_only: bool,
}

impl JarCookie {
    fn goes_to(&self, host: &str) -> bool {
        host == self.domain || (!self.host_only && host.ends_with(&format!(".{}", self.domain)))
    }
}

/// The cookies set by the responses of one call, sent to the later hops of the hosts they
/// are for. Never kept after the call.
#[derive(Debug, Default)]
struct CallJar(Vec<JarCookie>);

impl CallJar {
    /// Keeps the cookies of a response from `url`: a `Domain` attribute must be the host
    /// or one of its parents (any other is ignored); none makes it a host-only cookie. A
    /// cookie already expired (`Max-Age` of 0 or less, an `Expires` past) removes the one
    /// of its name and domain.
    fn store<'a>(&mut self, url: &Url, set_cookies: impl Iterator<Item = &'a HeaderValue>) {
        let host = bare_host(url);
        for set_cookie in set_cookies {
            let Ok(set_cookie) = set_cookie.to_str() else {
                continue;
            };
            let Some(cookie) = parse_set_cookie(set_cookie, &host) else {
                continue;
            };
            self.0.retain(|kept| {
                !(kept.name == cookie.0.name
                    && kept.domain == cookie.0.domain
                    && kept.host_only == cookie.0.host_only)
            });
            if !cookie.1 {
                self.0.push(cookie.0);
            }
        }
    }

    /// The `name=value` pairs of the cookies for `url`'s host.
    fn pairs_for(&self, url: &Url) -> Vec<(String, String)> {
        let host = bare_host(url);
        self.0
            .iter()
            .filter(|cookie| cookie.goes_to(&host))
            .map(|cookie| (cookie.name.clone(), cookie.value.clone()))
            .collect()
    }
}

/// The cookie of a `Set-Cookie` header from `host`, and whether it is expired. None when
/// it has no name or its `Domain` isn't the host or one of its parents.
fn parse_set_cookie(set_cookie: &str, host: &str) -> Option<(JarCookie, bool)> {
    let mut parts = set_cookie.split(';');
    let (name, value) = parts.next()?.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let mut domain = None;
    let mut expired = false;
    let mut max_age_seen = false;
    for attribute in parts {
        let (key, attribute_value) = attribute.split_once('=').unwrap_or((attribute, ""));
        let attribute_value = attribute_value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "domain" => {
                let bare = attribute_value.trim_start_matches('.').to_ascii_lowercase();
                let bare = bare.strip_suffix('.').unwrap_or(&bare).to_string();
                if !bare.is_empty() {
                    domain = Some(bare);
                }
            }
            "max-age" => {
                if let Ok(seconds) = attribute_value.parse::<i64>() {
                    max_age_seen = true;
                    expired = seconds <= 0;
                }
            }
            // Max-Age wins over Expires.
            "expires" if !max_age_seen => {
                if let Ok(expires) =
                    chrono::DateTime::parse_from_rfc2822(&attribute_value.replace('-', " "))
                {
                    expired = expires < chrono::Utc::now();
                }
            }
            _ => {}
        }
    }
    let (domain, host_only) = match domain {
        Some(domain) if domain == host => (domain, false),
        Some(domain) if host.ends_with(&format!(".{domain}")) && domain.contains('.') => {
            (domain, false)
        }
        Some(_) => return None,
        None => (host.to_string(), true),
    };
    Some((
        JarCookie {
            name: name.to_string(),
            value: value.trim().to_string(),
            domain,
            host_only,
        },
        expired,
    ))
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
    use std::{collections::HashMap, net::SocketAddr};

    use axum::{
        Json, Router,
        body::Bytes,
        extract::Query,
        http::{HeaderMap as AxumHeaders, Method as AxumMethod, StatusCode as AxumStatus},
        response::AppendHeaders,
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

    /// `/redirect?to=<url>&status=<code>`: a redirect to `to` (302 by default), setting a
    /// host-only cookie and one for `a.example` and its subdomains.
    async fn redirect(
        Query(query): Query<HashMap<String, String>>,
    ) -> (AxumStatus, AppendHeaders<[(header::HeaderName, String); 3]>) {
        let status = query
            .get("status")
            .and_then(|status| status.parse().ok())
            .unwrap_or(302);
        (
            AxumStatus::from_u16(status).unwrap(),
            AppendHeaders([
                (header::LOCATION, query["to"].clone()),
                (header::SET_COOKIE, "hop=1; Path=/".to_string()),
                (
                    header::SET_COOKIE,
                    "wide=1; Domain=.a.example; Path=/; HttpOnly".to_string(),
                ),
            ]),
        )
    }

    /// A local server reached as `a.example`, `www.a.example` and `other.example` (the
    /// client resolves them to it), and the client.
    struct Site {
        client: Client,
        port: u16,
    }

    impl Site {
        async fn start() -> Self {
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
                .route("/redirect", any(redirect))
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
            tokio::spawn(async move { axum::serve(listener, router).await });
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
            }
        }

        fn url(&self, host: &str, path: &str) -> String {
            format!("http://{host}:{}{path}", self.port)
        }

        /// `/redirect` from `host` to `to`.
        fn redirect(&self, host: &str, to: &str, status: u16) -> String {
            self.url(
                host,
                &format!("/redirect?status={status}&to={}", urlencoding::encode(to)),
            )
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
    async fn redirects_keep_their_cookies_and_the_requests_own_on_its_host_only() {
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
        // From an undeclared host to a declared one: the session only on the last hop,
        // with the cookie set along the way for that host winning over the session's.
        let response = site
            .call_with(
                &sessions,
                &["a.example"],
                RsHttpRequest::get(site.redirect(
                    "other.example",
                    &site.url("www.a.example", "/echo"),
                    302,
                ))
                .header("Cookie", "sid=own"),
                HttpLimits::plugin(),
            )
            .await
            .unwrap();
        let echo = Echo::read(&response);
        // `sid=own` was for other.example only; `hop`/`wide` were set by other.example
        // (`wide` refused: its domain isn't other.example's).
        assert_eq!(echo.values("cookie"), ["clearance=c; sid=session"]);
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
        let response =
            tokio::task::spawn_blocking(move || http.request_blocking(RsHttpRequest::get(url)))
                .await
                .unwrap();
        let echo = Echo::read(&response);
        assert_eq!(echo.values("user-agent"), ["Browser/1"]);

        let no_runtime = PluginHttp::new(site.client.clone(), None, SiteSessions::default());
        let url = site.url("a.example", "/echo");
        let response = tokio::task::spawn_blocking(move || {
            no_runtime.request_blocking(RsHttpRequest::get(url))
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
}
