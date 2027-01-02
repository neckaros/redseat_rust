# Wasm plugins

Plugins are Extism wasm modules in the server's `plugins` folder, loaded by
`src/plugins/mod.rs` (`build_plugin`).

A loaded plugin (`LoadedPlugin`) has a runtime (`PluginRuntime`): a wasm module, a
gallery-dl site an admin added (plugin path `gallery-dl:<category>`), run by the server
with the same JSON in and out (`lookup` and `process` only), or a built-in tagging model
(plugin path `tagger:<id>`, `src/plugins/taggers.rs`). Callers don't tell them apart:
`LoadedPlugin::call_get_error_code` dispatches. See `docs/GALLERY_DL.md`.

The built-in tagging models are always loaded (a reload of the `plugins` folder keeps
them, like the gallery-dl sites), so the plugin list shows them, not installed, beside
the wasm files. Installing one gives it a plugin row whose `libraries` say where it runs.
They have no calls (every call answers 404): the media prediction runs them. See
`docs/TAGGING.md`.

## Instances

A wasm instance runs one call at a time. Each plugin is compiled once and the server
makes instances from it on demand (`src/plugins/instances.rs`), so calls to the same
plugin run side by side. A call waits at most 30 s for a free instance, then fails as a
timeout (504).

A plugin chooses how many instances it allows with `max_instances` in the
`PluginInformation` its `infos` export returns: from 1 (calls one at a time, for a
service allowing a single session) to 16. Without it, a plugin gets 4.

Instances share nothing: a value a plugin keeps with `var::set` is only seen by the
instance that set it. State that must outlive a call or be seen by every call belongs in
the server cache below.

## Credentials

A plugin row points at one credential (`/credentials`, admins only), and several
plugins may share it. The server sends it with each call (`credential` in the
request). A plugin tells the user what to do to connect it with
`credential_help` in its `PluginInformation`: which cookie to copy, where to find a
token. Clients read it as `credentialHelp` on the plugin (`GET /plugins`).

`CredentialType::Cookies { url }` is the cookies of a browser signed in to the site,
`url` being the site's sign-in page. The credential's `password` holds them as
Netscape cookies.txt text, and `settings.userAgent` the user agent of the browser
they came from (a site may end a session used with another one).

### A refused credential: 401

A plugin answers **401** when the site refused its credential (the session ended,
the token was revoked). Only 401 means this: 403 does not, as it is often a private
account or forbidden content. Then (`src/plugins/credentials.rs`):

- the credential is marked refused: `refused` (when, ms) and `refusedReason` (the
  plugin's message) on the credential, as admins read it with `GET /credentials`
  (there is no credentials event: the `library` event below tells it happened);
- no plugin call is made with it any more, by any plugin sharing it: a call answers
  401 `sign in again: <plugin>'s credential was refused` at once, without running
  the plugin. A dead session is never sent again to the site, which could flag the
  account;
- each library using a plugin with that credential lists it in its `signIn` (see
  `docs/LIBRARIES.md`), and its readers get a `library` event;
- any change of the credential (`PATCH /credentials/:id`, even with an empty body)
  is signing in again: it clears `refused`, and the libraries' `signIn` with it.
  A refusal is of the value the call was made with: a call still running with the
  old value when the credential changes can't refuse the new one. Storing a site
  session for a domain a plugin declares signs in again too, the value unchanged
  ("Site sessions" below): a 401 of a call made before it refuses nothing;
- the refusal is checked again once a call has its plugin instance, and recorded
  before it lets go of it: a call waiting for an instance behind one that got 401
  doesn't send the credential either;
- it opens a `signIn` blocker for the plugin (with the credential and the plugin's
  message as `reason`), and the work that met it waits on it instead of failing (see
  "Blockers" below). A plugin answering 401 while it has no credential opens one too,
  without `credential`: until it is given one (`PATCH /plugins/:id` with a non-empty
  `credential` and without `removeCredential`, which closes the blocker) or the
  blocker is dismissed, its calls made for a work answer 401 at once. Like the
  refusal, the blocker is checked again once a call has its plugin instance, and
  opened before it lets go of it. A 401 of a call made before the credential changed
  (or was given) opens nothing: the sign-in was done since (see "Blockers", stale
  signals).

Both rules hold for every call made with a credential (lookups, metadata, requests,
providers, conversions), wasm or gallery-dl, in one place: `LoadedPlugin::call_get_error_code`, on a plugin
resolved for the call with `PluginManager::for_call` (or `plugin_for_call`). Calls
made without the credential (`parse`, `expand`, `exchange_token`) are not concerned.

### An anti-bot check: 428

A plugin answers **428** when the site answered its request with an anti-bot check
page, the message being the URL where a person passes the check (`http` or `https`,
without user info; a 428 without such a URL is a failure like another). It opens a
`verify` blocker on that URL's domain: its host, without a leading `www.`, which must
be a domain a session can be stored for (see "Site sessions": two labels at least,
never an IP address or `localhost`; `https://www.com/` is no check of `com`). A check
whose domain isn't one is a failure like another. The work that met it waits on it
(see "Blockers" below). This is for every call but request processing: a request
plugin's `process` answers `requireUser` + `verify` instead (a 428 from `process`, as a
gallery-dl site's, is taken as that). Same place as 401:
`LoadedPlugin::call_get_error_code` (`model::blockers::BlockerGate`).

## Server cache (host functions)

The server offers a key/value cache to every plugin, in the default Extism host namespace
(`extism:host/user`). Keys are scoped to the plugin's file, so plugins never see each
other's entries.

| Function | Argument | Result |
|----------|----------|--------|
| `rs_cache_get` | key (string) | JSON: the value, or `null` when missing or expired |
| `rs_cache_set` | JSON `{"key": "…", "value": "…", "ttlSeconds": 60}` | nothing |
| `rs_cache_remove` | key (string) | nothing |

- A time to live is capped at 24 hours; `0` stores nothing.
- A value over 1 MiB is not stored. The whole cache holds 32 MiB, shared by all plugins:
  past that, the least recently used entries go first. A plugin must treat any entry as
  possibly gone.
- The cache lives in memory: it is empty after a restart.
- Put anything secret in the key only hashed (the pCloud plugin hashes the token into its
  link keys).

In a Rust plugin:

```rust
use extism_pdk::{host_fn, Json};
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CacheSet {
    key: String,
    value: String,
    ttl_seconds: u64,
}

#[host_fn]
extern "ExtismHost" {
    fn rs_cache_get(key: String) -> Json<Option<String>>;
    fn rs_cache_set(entry: Json<CacheSet>);
    fn rs_cache_remove(key: String);
}
```

A plugin that imports these functions only loads on a server that offers them.

Server code can use the same cache type, `tools::cache::MemoryCache`; the plugins' instance
is `PluginManager::cache`.

## HTTP calls (host function)

`rs_http_request` makes an HTTP call for the plugin, on the server, with reqwest
(`src/plugins/host/http.rs`). Same namespace as the cache functions. It does what
Extism's own HTTP can't: a header with several values, cookies kept across redirects
(Extism drops the `Cookie` header on a redirect), and the site session of a site the
plugin declares (see "Site sessions" below).

| Function | Argument | Result |
|----------|----------|--------|
| `rs_http_request` | JSON `RsHttpRequest` | JSON `RsHttpResponse` |

Both types are in the shared crate (`rs_plugin_common_interfaces::http`, also at its
root):

- `RsHttpRequest { method, url, headers, body, noRedirect }`: `method` is `GET` when
  empty (any case: `post` is `POST`); `url` is `http` or `https`; `headers` is a list of
  `[name, value]` pairs, sent in order, a name given twice sending both values; `body` is
  the body's bytes in standard base64 (`RsHttpRequest::body` encodes them); `noRedirect`
  answers a redirect itself instead of following it.
- `RsHttpResponse { status, url, headers, body, error }`: any status is an answer (a 404, a 500,
  a 3xx with `noRedirect`); `url` is the link that answered once redirects were followed;
  `headers` lists every header in order, each value of a name repeated (every
  `Set-Cookie`), names in lowercase; `body` is the body's bytes in standard base64
  (`RsHttpResponse::bytes`, `text`, `json` read it). A gzip body comes decoded. `error`
  is set, with status 0, only when the call got no answer (see Errors).

**Redirects** are followed by the server, 10 at most (more is an error). A 303 makes
any method but `HEAD` a `GET`, a 301 or 302 makes a `POST` one; such a hop sends no body
nor the request's `Content-Type`/`Content-Length`. A 307 or 308 keeps the method and the
body.

The request's own headers go to every hop, except:

- its `Cookie`, `Authorization` and `Proxy-Authorization`, sent only to hops of the
  request's own origin: same scheme, host and port (a missing port is the scheme's
  default one), so a redirect from `https` to `http`, or to another port, drops them;
- its `Host`, dropped on a hop to another host or port.

**Cookies set along the way** go to the later hops of the same call, as a browser sends
them (RFC 6265):

- **domain**: with a `Domain` attribute (one leading dot stripped; the host or one of
  its parents, any other ignored) to that domain and its subdomains, without one to
  their host only. An IP address (v4 or v6) takes only a `Domain` that is itself, and
  never gets the cookies of a parent. A public suffix (the Public Suffix List: `co.uk`,
  a top-level domain alone) is no site's: a `Domain` of one is ignored, unless it is the
  host itself, then host-only;
- **path**: a `Path` attribute, or, without one (or one not starting with `/`), the
  directory of the link that set it (`/dir` for `/dir/page`). A cookie goes to its path
  and the paths below it (`/dir` and `/dir/x`, not `/dirt`), the longer paths first;
- **`Secure`**: to `https` hops only; one an `http` answer sets is ignored;
- **identity**: a cookie is its name, domain and path. One set again with all three
  replaces it, with a `Domain` or without (a host-only cookie replaces a `Domain=` one of
  the same domain);
- **expiry**: an expired one (`Max-Age` of 0 or less, a past `Expires`; `Max-Age` wins)
  removes the one of its name, domain and path, and stops the request's own cookie and
  the session's of that name on the hops it would have gone to. One that expires during
  the call (a short `Max-Age`) does the same on the hops after. `Expires` is read as
  browsers do (RFC 6265 §5.1.1): a weekday right or wrong, short or full, `GMT` or
  `UTC`, a two-digit year, an offset ignored.

They are never kept after the call: a plugin keeps what it needs from the `Set-Cookie`
headers it gets back. Each hop sends one `Cookie` header: the request's own cookies,
then those set along the way, these winning for the same name.

**Sessions.** A hop to a host covered by one of the domains the plugin declares in its
infos (`PluginInformation::domains`, each covering its subdomains: `a.example` covers
`www.a.example`) gets the session stored for that host, if any
(`SiteSessions::for_url`), as the server's own reads do (`apply_site_session`): its
cookies join the `Cookie` header, the request's own and those set along the way winning
for the same name, and its user agent replaces any other. A host no declared domain
covers gets no session, even when one is stored. A declared domain that isn't one a
session can be stored for (an IP address, `localhost`, a top-level domain alone) is
ignored. Without a session, a hop without `User-Agent` gets the server's default one.
The plugin never sees the session: only the answer comes back.

The domains are read from the plugin's `infos` once it is compiled (`compile_plugin` in
`src/plugins/mod.rs`): a call made by `infos` itself gets no session. The host
functions' context is shared by every instance of the plugin, so all of them see the
domains.

**Limits.** A call, all its hops, takes at most 60 s, or what is left of the plugin
call when that is shorter (its timeout is 30 s, `PLUGIN_CALL_TIMEOUT`; the time left is
Extism's `CurrentPlugin::time_remaining`, as for Extism's own HTTP). Extism can't stop a
plugin while a host function waits for its answer, so this keeps a call from outlasting
the plugin call. With no time left, the call isn't made: the plugin gets status 0 and
an error at once (see Errors). A body over 32 MiB is an error, never a cut one, with or
without a `Content-Length`.

**Errors.** An invalid request (an argument that isn't a JSON `RsHttpRequest`, a URL
that isn't `http` or `https`, an invalid method, header or base64 body), a network
failure, a timeout, no time left in the plugin call, too many redirects, a redirect to
another scheme or a body over the limit is a call without answer: status 0, `url` the
request's (empty when the argument isn't a request), and `error` saying why
(`rs_http_request: …`). The plugin handles it as a failed request of its own: the host
function itself never fails, so neither does the plugin's whole call (Extism can't let
a plugin catch a host function's error). Nothing else is: a 428 or a 401 is an answer,
which the plugin reads and answers with its own code as before ("Credentials" above).
There is no host filtering: a plugin reaches any host, as with Extism's HTTP.

The call runs as a task of the server's runtime; the plugin's thread, a blocking one
(calls run in `spawn_blocking`), waits for its answer. One client serves every plugin
(redirects followed by the code above, gzip on).

In a Rust plugin:

```rust
use extism_pdk::{host_fn, Json, WithReturnCode};
use rs_plugin_common_interfaces::{RsHttpRequest, RsHttpResponse};

#[host_fn]
extern "ExtismHost" {
    fn rs_http_request(req: Json<RsHttpRequest>) -> Json<RsHttpResponse>;
}

let Json(response) = unsafe {
    rs_http_request(Json(
        RsHttpRequest::get("https://www.a.example/api")
            .header("Accept", "application/json")
            .header("Cookie", "lang=en"),
    ))
}?;
if let Some(error) = response.error {
    // No answer: a network failure, a timeout...
    return Err(WithReturnCode::new(extism_pdk::Error::msg(error), 500));
}
let value: serde_json::Value = response.json()?;
```

And in its infos, the sites it reads, and how much it needs the user signed in on them
(`sign_in`: `None` by default, when its domains serve only for the sessions of anti-bot
checks; `Optional` when the site shows more signed in; `Required` when it is read only
signed in):

```rust
PluginInformation {
    domains: vec!["a.example".to_string()],
    sign_in: PluginSignIn::Required,
    ..Default::default()
}
```

The server's plugin list (`GET /plugins`, `Plugin`) reports both (`domains`, `signIn`),
read from the loaded plugin's infos: an app shows the plugin's Sign in by default when it
is `required`, signing in on the site through a session stored for one of its domains.

**Adding a page with its plugin.** `GET /libraries/:id/plugins/pages` (write role on the
library) lists the library's request plugins that name their sites, as
`[{"id", "name", "domains"}]` (`PagePlugin`): the `domains` of a wasm plugin's infos, or the
sites of a gallery-dl plugin (one with a path, `a.example/novel`, covers only the pages
under it). An app with a browser gets the list once, looks for the open page's site itself
(the server isn't told the pages the user opens) and offers to add the page with that
plugin: it sends the page's link, which the server's plugins read as any link. A request
plugin should then declare the `domains` it reads, also when it needs no session there.
The list ends with the gallery-dl sites that need no account and that none of these
plugins reads: the server reads their pages without a plugin (`docs/GALLERY_DL.md`,
"Fallback"). Their `id` is their plugin path (`gallery-dl:<category>`), no plugin's id.
Until the server downloaded gallery-dl's list (the first minutes of a new one), the
gallery-dl sites are left out, not an error: the library's other plugins are still told.
An app asks again each time its browser opens.

A plugin that imports this function only loads on a server that offers it.


## Site sessions

Some sites answer automated clients with an anti-bot check page. A browser that passed
the check holds cookies that work only with that browser's exact user agent, and only
from the IP address it passed it from: the check must be passed from the server's own
connection. The server keeps such a **site session** per domain
(`SiteSession { domain, userAgent, cookies, stored }` of the shared crate,
`src/model/site_sessions.rs`), in the server database (`SiteSessions` table) and in
memory, written through on every change: requests read the memory copy only.

Admins manage them (a share token is never enough):

| Route | What it does |
|-------|--------------|
| `GET /sessions` | Every session, by domain |
| `PUT /sessions` | Stores the `SiteSession` of the body, replacing the one of its domain; answers the session stored |
| `DELETE /sessions/:domain` | Removes the session of the domain (404 when there is none), and the gallery-dl cookies files holding cookies of it or of its subdomains (the next run of their site writes them again); answers the session removed |

A session stored:

- its `domain` is trimmed, lowercased and loses its leading dot (`.A.Example` is
  `a.example`). It must be a bare domain: an empty one, or one with a scheme, a path, a
  port or a space is refused (400). Only ASCII letters, digits, `-`, `_` and `.` between
  non-empty labels: a domain of other letters is given in its `xn--` form, as browsers
  show it in `location.hostname`. At least two labels, the last not only digits: an IP
  address, `localhost` or a top-level domain alone (`com`) is refused;
- its `userAgent` is trimmed, and must be there and be a valid header (400 otherwise);
- each cookie must be sendable in a `Cookie` header and writable in a Netscape cookies
  file (tab separated), 400 otherwise:
  - its `name` is trimmed, and must be there without spaces, control characters, `=`
    or `;`;
  - its `value` has no tab, line break or `;`;
  - its `domain` is trimmed and lowercased. Without one it is the session's
    (`.domain`: it and its subdomains); else it must be the session's domain or one of
    its subdomains, with at most one leading dot (`a.example` stores no cookie of
    `other.example` nor of `example`);
  - its `path` is `/` without one, else it starts with `/` and has no control
    character;
- `stored` is set by the server (ms) when it writes it, whatever the body says.

A change is written by its own task, the database then memory: a request cancelled
meanwhile never leaves them different.

**Matching.** A session is used for a host that is its domain or a subdomain of it, the
longest domain winning: with sessions for `b.example` and `a.b.example`, `c.a.b.example`
takes `a.b.example`'s, `c.b.example` takes `b.example`'s, and `xb.example` takes neither
(a suffix that isn't a parent domain never matches). The host is that of an `http` or
`https` URL, or of a bare host (`a.example:8080/x`), without its trailing dot
(`a.example.` is `a.example`); another scheme (`mailto:`, `ftp://`) or a bare host with
a user has none. An IP address takes no session.

**Plugins** never see a session: its cookies stay on the server. A plugin gets one only
through `rs_http_request`, for the domains it declares in its infos
(`PluginInformation::domains`): the server adds it to the calls it makes for the plugin
to those hosts, and the plugin gets the answer only ("HTTP calls (host function)"
above). Its calls through Extism's own HTTP never carry one. The server's own reads send
them too (below).

**The server's own reads** use the session of the host of the request's link, with the
same two rules everywhere: reqwest reads (`add_request_headers` in
`src/plugins/sources/mod.rs`: files, ranges, thumbnails, probes, uploads), yt-dlp
(`YtDlCommandBuilder::for_request`) and gallery-dl (`credential_options`, the session
given by `src/plugins/gallery_dl.rs`):

- **cookies**: the session's are added to the request's. A cookie the request already
  carries with the same name and domain (a leading dot and case aside), or with the same
  name and no domain (it goes to every host), is kept: the request's own wins. A
  `Cookie` header in the request's `headers` counts as its own cookies, of the link's
  host only (path `/`: yt-dlp's cookies file needs a domain), winning over the
  session's of the same name whatever their domain, and leaves its headers, so one
  `Cookie` header goes with all of them. A cookie goes to its domain and subdomains, a
  trailing dot on either side aside. For gallery-dl the request's cookies are those of
  the site's cookies credential, and both go in the site's cookies file (a session's
  cookie without expiry, or with one that isn't a positive time such as `0`, a
  browser's session cookie, gets a far one: gallery-dl drops it otherwise);
- **user agent**: the session's is always sent to a host that has one, instead of the
  server's default one and of any the request or the credential carries: the check
  needs that exact one.

A gallery-dl run is told from another with its session too: a run kept from before a
session was stored doesn't answer the reads after it. The same goes for a yt-dlp
download, whose session is read once for its key and its command; a manifest's fallback
is the request's own, never given the session of the manifest's host.

**Signing a plugin in.** A plugin declaring a domain gets its session on its
`rs_http_request` calls, so it can work without any token: a person signs in once in
the app's browser, which stores the site session. Storing a session for a domain
(`PUT /sessions`) therefore signs in the plugins whose calls it reaches: those
declaring that domain, a parent of it (a plugin declaring `a.example`, a session of
`www.a.example`) or a subdomain of it (a plugin declaring `www.a.example`, a session
of `a.example`), the declared domains normalized as `rs_http_request` does them
(invalid ones ignored). A plugin declaring nothing, or another site, is not
concerned. A plugin row is matched to its loaded plugin by its `path`, as for its
calls. For each plugin row signed in:

- its `signIn` blocker is solved, open or not, and its waiting work runs again; a
  `signIn` met with its credential by another plugin is solved too, as when the
  credential changes;
- its credential, when it has one, is no longer refused: `refused` and
  `refusedReason` cleared in memory and in the database, the libraries' `signIn`
  read again (their `library` event), so its calls run again at once. Its value is
  unchanged;
- a 401 of a call that started before is stale: it opens nothing, and refuses the
  credential again neither (a refusal of a call checks it with the blockers' lock, and
  the refusal is cleared in memory with it held, see "Blockers").

Removing a session (`DELETE /sessions/:domain`), or a session dropped because its
check came back, changes nothing for sign-ins: the plugin's next 401 opens its
sign-in again, as before.

**Solving a check.** Storing a session (`PUT /sessions`) closes the `verify` blockers
its reads would use it for (`SiteSessions::for_url`): those of its domain and of its
subdomains. One plain rule, no `www.` special case: a session of `www.a.example`
doesn't solve a check of `a.example` (the check's domain drops a leading `www.`, so the
app stores the session under the bare domain). Their waiting work runs again (see
"Blockers" below). A check met by a call that started before the session was stored is
stale: it opens nothing (see "Blockers").

**A session that stopped working.** When a `verify` blocker opens, the session the
reads of its domain use (`SiteSessions::for_url`) went with the request and the site
asked for the check again: that session is dropped, from memory and the database, with
the gallery-dl cookies files holding its cookies (as `DELETE /sessions/:domain` does).
Only a session stored before the failing call started: one stored since (a person just
passed the check) is never dropped, by a late answer nor by a blocker written after it.

**Never a redirect.** A request to a host with a session is never `finalPublic`: only
the server can pass that site's check, so a client sent to the site would get the check
page. `PluginManager::request` turns such an answer (a plugin's, the fallback's, or a
request final already) into `finalPrivate`, and a read of a `finalPublic` request to
such a host streams it instead of redirecting (`SourceRead::into_response`). Nor is a
request to a host whose check is awaited a redirect: it waits for the check (below).

## Blockers

A **blocker** is something only a person can do before some server work can go on
(`src/model/blockers.rs`, `Blocker` of the shared crate):

- `verify`: pass the anti-bot check of a domain (`{type: "verify", domain, url}`),
  solved by storing a site session for it (above);
- `signIn`: sign in for a plugin (`{type: "signIn", plugin, credential?, reason?}`),
  its credential refused (401, above) or missing, solved by changing the credential
  (any `PATCH /credentials/:id` closes the `signIn` blockers of the plugins using it),
  by giving the plugin one (`PATCH /plugins/:id` with `credential`), or by storing a
  site session for a domain the plugin declares (`PUT /sessions`, "Signing a plugin
  in" above), which also clears the refusal of its credential.

**Where they come from.** Few places:

- request processing answering `requireUser` + `verify` (`PluginManager::request`, a
  plugin's answer, a gallery-dl site's `process` or the fallback meeting a challenge
  page, see `docs/GALLERY_DL.md`): it opens the blocker, and a read of that request
  answers 409 as before (a player shows Verify), with no waiting work;
- request processing where a request plugin claiming the link answers 401 and no
  plugin takes it: the request waits for the plugin's sign-in (`Error::Blocked`),
  never read by the fallback without the credential. Only a plugin run for that link
  counts: one whose credential is refused, or that waits for its sign-in without one,
  answers 401 at once for any link without running, which tells nothing of the link,
  so it doesn't (the call says so: `plugins::plugin_ran`, the gate's answer being an
  `AnsweredAtOnce` error, whenever it was checked, at the call's start or once it had
  its instance or turn). A plugin's `request_permanent` answering 401 or 428 makes a
  link to keep (a virtual library) wait the same way when no plugin makes it
  permanent, and a link to keep on a domain whose check is awaited waits for it, no
  plugin run;
- a plugin call answering 401 or 428 (above);
- the reads and calls stopped at once while a blocker is open (below).

**Stale signals.** A call, a request or a work notes when it starts: each request of a
download (an album as a whole), each search and each item imported of a follow's
check, each import of the queue. What it met is stale when its need was closed since:
its blocker solved or dismissed, its plugin's credential changed or given (open or
not), the credential it was met with changed (whichever plugin used it: a library's or
a backup's credential for a provider too), a session stored for its domain or a parent
of it, a session signing its plugin in (as a change of its credential). The latest of these says how: a session stored or a credential changed after a
dismissal solves it, a dismissal after them dismisses it. A stale signal opens no
blocker and drops no session: work that met it runs again at once when the need was
solved, and fails at once when it was dismissed, and says nothing of waiting (its run
again or its failure tells). So a late 428 from a call that started before
`PUT /sessions`, or a 401 of a call made with the old credential (or before a session
signed its plugin in), never closes the door that was just opened, nor refuses the
credential again.

**One per need.** There is one open blocker per domain (`verify`) or plugin (`signIn`),
whatever the work that meets it. It lists the work waiting on it (`waiting`: its kind,
library and name). The server keeps, beside each, what runs it again (a download, an
import of the queue, a follow's check); the same job meeting it twice waits once. The
open blockers are kept in memory and in the server database (`Blockers` table), so
waiting work survives a restart.

**Stopped at once.** While a `verify` blocker is open, nothing is asked of its domain
or its subdomains: request processing of a link there answers `requireUser` + `verify`
without running a plugin (checked before each pass of the plugins, so a pass moving
the link there stops too, and on the answer's own link, a final request included), the
server's reads (files, ranges, thumbnails, probes, uploads), yt-dlp's reads (a link or
a manifest, `YydlContext::request` and `download_to`) and gallery-dl's runs answer that
they wait for it (a read answers 409 with a readiness waiting for the check), a
`finalPublic` request there is never a redirect, and yt-dlp's infos of a download are
not read. Plugin
calls other than request processing don't say which site they ask, so a lookup still
runs; a follow's check waiting on a blocker is not checked again until it closes. While
a `signIn` blocker is open, a refused credential stops the calls (above), and a plugin
without credential answers 401 at once.

**Solving and restarting.** When a person solves a blocker, the server closes it and
runs its waiting work again by itself, in the background: in order, one at a time for
each blocker, through the same code as the first time. Work meeting a blocker again
just waits on it again. A download runs again as the user who asked for it, looked up
again then: the job keeps only who it was (the server admin, a user's id, an upload
key's id), never their record; a user deleted or no longer allowed to add to the
library, or an upload key removed or expired, fails it as a dismissal does. A download
by a share token, a guest or an anonymous user can't be run again as them: its event
says what it met, but it doesn't wait (it is asked again once the blocker is solved). A blocker stored that can't be read (written by another
version) is left out at startup, logged.

**Dismissing.** An admin can close a blocker without solving it: its waiting work then
fails as it did before blockers (a download's `Failed` event, an import of the queue
failing with why, a follow's check counting a failure).

| Route | What it does |
|-------|--------------|
| `GET /blockers` | The open blockers, oldest first, with their waiting work |
| `DELETE /blockers/:id` | Dismisses the blocker (404 when it is not open); answers the blocker closed |

Admins only (`is_admin`, as `/sessions`: a share token of a file is never enough). The
`blockers` SSE event tells when one opens, its waiting work changes, or it closes
(`docs/SSE.md`, "Blockers"), as does how each kind of work behaves while it waits.

## Lookup plugins and people followed

A person can be followed on a plugin of their searches (`src/model/person_follows.rs`,
`docs/SSE.md` "People followed on a lookup plugin"): in a library of photos, a lookup
plugin answering a person (`RsLookupQuery::Person`, the person's media lookup
`/people/:id/search`); in a library of books, movies or shows, a metadata plugin
answering a title search filtered on the person (`RsLookupQuery::Book`, `Movie` or
`Serie` with `people`, as Found Online asks). Once a day the server calls its `lookup`
(or `lookup_metadata`) on its own, the first page only, and queues or adds the items it
has not seen yet. For this to work a plugin should:

- list the newest items first, and say an item by something that stays the same from
  day to day: a post by its link (`origin_url`, else `url`), a title by its ids (the
  best is what a follow remembers as seen; a title without ids is left out);
- give a post's `title` and `thumbnail` (or the group's `group_thumbnail`), and a
  title's poster in `ext_images`: the import queue shows them (see "Thumbnails" below);
- keep a check to one request when it can: it runs unattended, every day;
- answer a title search by its ids (`ids` set, no name) with the title's details,
  people included: a title is imported from these (the search's people, tags, series
  and images fill what they lack; the person followed is added to its people), else
  from the search's result;
- answer 429 when the site rate limits it: the server then leaves the plugin's follows
  alone for 12 hours (a 429 to a title's details while importing too: the other
  titles wait, and the queue's imports from it fail until then). Any other error counts as a failed check (the follow shows it),
  for a metadata plugin too, and 404 as finding nothing;
- answer 401 when the site refused its credential (see "A refused credential"
  above), and 428 with the check's URL when the site wants an anti-bot check ("An
  anti-bot check: 428"): its follows then wait on the blocker, due, with no failure
  counted, and are checked again once it is solved.

## Requests

A request (`RsRequest`) is a link to read. Its `status` says what reading it takes next,
one meaning each:

| Status | Meaning | Who acts |
|---|---|---|
| `unprocessed` | not readable yet | the server: request plugins, then the fallback (below) |
| `needFileSelection` | several files (`files`), one must be picked | the app (best file, or the user) sets `selectedFile`, then the plugins again |
| `requireAdd` | a service must fetch it first (takes time, may use a slot) | the user chooses; then the plugin's `request_add`, progress, `process` again |
| `requireUser` | a person must act first: `requireUser` gives the action and the URL | the user chooses; the app does the action |
| `finalPrivate` | readable, only through the server (token in the URL, referer, cookies, headers) | the server streams it |
| `finalPublic` | readable by anyone | a redirect |

A page link a plugin hands to another plugin is `unprocessed`.

`requireUser` comes with `requireUser: {action, url}`:

- `verify`: an anti-bot check on the URL's domain. It opens a `verify` blocker on that
  domain ("Blockers" above). Once solved (a session stored for the domain), the same
  request is processed again: a download waiting on it is run again by the server.
- `browser`: only the user's own browser can get the file (a login, a site that blocks
  servers). The app opens the URL in the user's browser; the request stops there.

### What reading a request takes

One function decides it for every path (`PluginManager::request`, reached through
`ModelController::exec_request`): `POST .../plugins/requests/process` and
`.../process/stream`, the download reader (`SourceRead::into_reader`), virtual libraries
and thumbnails.

- A final request (`finalPrivate`, `finalPublic`) is kept as it is: no plugin runs.
- Otherwise the request plugins run (`process`). An answer still `unprocessed` with a
  changed `url` runs them again, at most 4 passes; one whose link doesn't change stops
  there. Any other status is the answer.
- **Fallback**, when no plugin takes it: a page (not a plain file) on a domain of a
  gallery-dl site is processed by gallery-dl without credential (`docs/GALLERY_DL.md`,
  "Fallback"), unless the request was aimed at a plugin or a plugin of that site
  (`gallery-dl:<category>`) is among the plugins it could use: that plugin's answer (a
  refused credential, a rate limit, a failure) stands. The link is looked up in the list
  of sites, so other links never wait for it. Otherwise, or when gallery-dl can't read
  it: a plain file (known by what its URL answers to a quick `HEAD`, or by its
  extension) is `finalPublic`, unless it carries a referer, cookies or headers (a
  client can't send them) or its host has a site session ("Site sessions" above).
  Anything else is `finalPrivate`, read by the server: a page
  (`text/html`) or a playlist (`.m3u8`, `.mpd`) goes to yt-dlp. A request with a
  `manifest` goes to yt-dlp without being opened ("A streaming manifest", below).

The readers never stream a page or a playlist as a file: a final request whose answer is
`text/html` or a playlist goes to yt-dlp. A client's range is of the video it plays, not
of the page: with a range, a download of the request going on or kept ("A yt-dlp read")
answers it without opening the link, and a ranged answer that isn't a success (a page's
`416`) is asked again without the range to know what the link is; a file's error stays
the answer. The cookies sent with a link are only those of its host: a cookie with a
domain goes to that host and its subdomains (a leading dot changes nothing), a secure
one only over https, one without a domain everywhere. A request waiting for the user (`requireAdd`,
`requireUser`) is never read: the read answers 409 with a `MediaReadiness` body
(`docs/MEDIA_FILES.md`, "Virtual libraries: readiness"), and `needFileSelection` without
`selectedFile` asks for a file. Nothing is added to a service unless the user chooses
to (`POST .../plugins/requests/add`).

A file its host cuts (the connection closed, or idle 5 minutes, or its body ending
cleanly, before its last byte) goes on where it stopped (`resuming_body` in
`src/plugins/sources/mod.rs`): the server asks for the rest as a range of the same file
(`Range` from the next byte, `If-Range` with its strong ETag, quoted, else its
Last-Modified) and takes only a `206` that starts at that byte, ends where the file does,
has the same total size, a `Content-Length` that is its range's, and the same validator
when it says one (a host ignoring `If-Range` answers with the new file's). It asks up to 5
times in a row with no byte coming in between, 1 then 2… seconds apart; past that, or
when the host answers anything else, the cut is the read's error. A body going past its
last byte fails. An answer of unknown length or compressed (reqwest takes the length away
from an answer it decompresses) can't be placed in its file, and one with neither a strong
ETag nor a Last-Modified can't ask for the rest of that same file only (a file changed at
the same size would be joined to the old one): a cut ends them. A reader dropped stops
the read at once, a rest being asked included.

### A streaming manifest

A request with a `manifest` (`{kind: "dash" | "hls", data?, fallback?}`) is a video
yt-dlp reads from a streaming manifest instead of opening its `url`, with the request's
headers, cookies and referer. It is final (gallery-dl's sites give it, `finalPrivate`),
and the readers (`into_reader`, `into_response`) hand it to yt-dlp at once
(`YydlContext::request`): never streamed from its link, never redirected to. yt-dlp's generic extractor reads it (`--force-generic-extractor`):

- with `data` (the MPD or M3U8 text): the `url` is only a name, never opened. The data
  goes to yt-dlp as a `data:` URL in a batch file (`--batch-file`) of the server's temp
  folder, removed with the run.
- without: the `url` is the manifest's link.

When yt-dlp fails and the manifest has a `fallback` (a plain file link), that link is
read instead, the same request without the manifest (`RsRequest::manifest_fallback`).
Downloads skip yt-dlp's infos (`fill_infos`) for a manifest: it names no tags or
uploader.

**Safety.** Clients send requests too, so a manifest's data is never trusted: yt-dlp
always runs without `--enable-file-urls`, and is given only `http(s)` links (a `file:`
URL or an option in a request's `url` is refused, manifest or not). The data is not
written as a manifest file (`file:` URL): yt-dlp prefixes a relative link with the
manifest's base, so a relative link in a file manifest (read with file URLs enabled)
reads a server file. In a `data:` URL, file links stay disabled and a relative link
resolves against the `data:` URL and fails: a manifest's links only reach `http(s)`, as
a client's plain `url` already does. So the data must name absolute links; of
gallery-dl's sites only Instagram gives data, a DASH MPD with absolute links.

The data is also checked before yt-dlp gets it (`ytdl::check_manifest`; a refused
manifest is a failure: its fallback is read, or the read fails): at most 512 KiB, and
every link it names is `http(s)` or relative (an `http(s)` link once resolved against
one): an HLS playlist's lines that aren't tags and its `URI` attributes (variables,
`EXT-X-DEFINE`, are refused); a DASH manifest's `BaseURL`, `Location` and
`PatchLocation`, its `media`, `initialization`, `sourceURL`, `index`,
`bitstreamSwitching` and `xlink:href` attributes, a `UTCTiming`'s `value` and its
`Representation` ids (a `$RepresentationID$` template puts them in a link); a DASH
manifest with a document type, or that isn't XML, is refused. And yt-dlp's ffmpeg
downloader (an HLS stream yt-dlp can't read itself, a live one…) opens only network
links: `--downloader-args "ffmpeg_i:-protocol_whitelist
http,https,tls,tcp,crypto,httpproxy,data"` on every yt-dlp command, so a playlist (in
the data or on a host) naming a `file:` segment never reads a server file. ffmpeg
merging the downloaded files is not concerned.

### A yt-dlp read

yt-dlp downloads the video (a page, a playlist, a manifest) into a folder of the
server's temp folder (`YydlContext::request`); the reader then reads that file, by
ranges (`206`, `Accept-Ranges: bytes`) when asked. One download per video at a time,
whatever asks (a player, a download, a thumbnail): a read of the same request (its
link, manifest, headers, cookies and referer, hashed: `download_key`) while it
downloads waits for that download, and the file answers the same request for 5 minutes
(the range requests of one playback). At most 8 files kept, the oldest first; a file is
removed once it is no longer kept and its last reader is dropped (each reader holds the
download, however it is used). The folder (`.cache/ytdl_*`) is removed off the async
threads, tried again for a few seconds on Windows (a file just closed can stay busy);
what is left goes at the next start (`cleanup_orphaned_dirs`). A failure is never kept.
A download lasts while a read waits for it: once none does, yt-dlp is stopped, its whole
process tree (`tools::process_tree`: yt-dlp's one-file build runs a worker process, and
ffmpeg), so nothing keeps writing into the folder. A read that follows its progress (a
download into a library) downloads on its own, its progress sent as before.

### Sharing a request with a player

A player can't send the user's token: it opens a share URL, usable by anyone for 6
hours.

- `GET .../plugins/requests/url/sharetoken?url=` then
  `.../requests/url/stream?url=&sharetoken=`: the link only, bound to it; the stream
  runs the plugins on it again.
- `POST .../plugins/requests/sharetoken` with a processed request (its JSON body) then
  `GET .../plugins/requests/shared/stream?sharetoken=`: the server keeps the request as
  it is (url, headers, cookies, manifest) and reads that request, no plugin run again
  (`model::shared_requests`). The token (`ClaimsLocalType::SharedRequest`, library and
  id) reads only that request, only in its library, nothing else of it; a share token
  can't make one. A client's request is untrusted: only a final one (`finalPrivate`,
  `finalPublic`) whose `url` and manifest `fallback` are `http(s)` and whose manifest
  passes yt-dlp's check ("Safety") is kept (400 otherwise), and yt-dlp's rules apply
  when it is read. Kept in memory while its token is valid, at most 256 (the least
  recently read goes first: a playback reading it stays): after a restart its token
  answers 404 and the client shares it again.

The request routes (`/libraries/:id/plugins/...`) take a body of at most 1 MiB (413
otherwise): a request as JSON is far smaller. The server's other routes take any size
(uploads).

### `permanent`

`permanent` only says the link stays valid and can be stored: true for a page link or a
magnet, false for a signed or expiring file link, or a search result's token link.
Plugins say the truth.

It is checked only when the server stores a link: a virtual library stores the request's
permanent form (`ModelController::exec_permanent`): the request itself when `permanent`,
else what a plugin's `request_permanent` export makes of it (a plugin that can turn its
links into permanent ones implements it). When no plugin can, adding answers 422 "This
link can't be kept". The chosen file is stored with the link (`url|selectedFile`); a
link that needs a file and has none chosen answers `{"needFileSelection": true,
"request": ...}`. Apps never ask for a permanent link: there is no route for it.

## Thumbnails

A thumbnail is a request (`RsRequest::thumbnail`, `RsGroupDownload::group_thumbnail`,
`PersonQueued::thumbnail`, `ExternalImage::url`), so one that loads only with headers
carries them: its `referer`, `cookies` or `headers`. A plain one is `RsRequest::from_url`.

A client loads a thumbnail's `url` itself, unless it needs headers
(`RsRequest::needs_headers`): a browser can't set a referer or cookies on an image, so
it shows it through the server:

```
GET /libraries/:libraryid/plugins/requests/thumbnail?request=<the thumbnail request as JSON, URL-encoded>
```

The server fetches it as it is, with its headers (no plugin runs; `GET` only, its
`status` ignored), and streams the answer: `Content-Type`, `Content-Length` and the
site's status. Like the other request routes, it needs read access to the library.

A thumbnail with a `savedPicture` (an id) is one the server keeps a small copy of
(below): a client shows it through the server too, sending it as it is. This route and
`POST .../requests/process/stream` answer the copy (WebP, 512 pixels at most), which
still shows once the site's link has expired, or read the link when there is no copy.

A final request is read as it is (no plugin runs): a private one (`finalPrivate`) is
streamed with its headers, cookies and referer; only a public one answers with a
redirect to its URL, which a host that wants a referer would refuse.

A queued post's thumbnail is its group's, else the first of its requests'; a title's,
its poster (`docs/SSE.md`, "People import queue"). A media added from a request gets its
group's thumbnail, loaded with the headers it carries.

## Medias of a person, kept

What lookup plugins find of a person in their media lookup (`/people/:id/search` and
`/searchstream`) is kept by the server (`src/model/person_lookups.rs`), so that opening
a person again doesn't read the sites again:

- One entry per plugin, credential and query (the person's name, ids, links and the
  page), in the library's database (`person_lookups`), for 26 hours: a little more than
  the day between two checks of a follow (`docs/SSE.md`). Whoever reads the plugin fills
  it, a person's page or a follow's check; a check always reads the plugin.
- `refresh=true` reads the plugins whatever is kept. When that fails, what was kept is
  answered. Each source's results say when it was read (`checked`, ms). A gallery-dl
  site's own 5 minutes still apply (`docs/GALLERY_DL.md`).
- A first page read again drops the plugin's other pages of the person; one being read
  meanwhile is not kept.
- "Nothing found" (a 404 included) is kept; any other error is not. A page holding a
  file link that may expire is not kept: a request not `permanent` that is final, or
  that has no `origin_url`. So give a post's page link, and its `origin_url`.
- The picture shown for each post (the group's thumbnail, and the first of its
  requests') is fetched at once (4 at a time for each plugin), made small, and kept in
  `.cache/lookup_pictures/{library}`, named after the plugin, the post's `origin_url`
  (else its `url`) and the path of the picture's link (not its host or query, which
  change from read to read): the next read of the same posts fetches only the new ones.
  Its id is the thumbnail's `savedPicture`.
- A post showing no picture whose request is a link read when added (`unprocessed`: a
  file host's page a forum post links to) gets the picture of its link: a thumbnail
  that is the link itself (`finalPrivate`, so it is never read for a whole file) with a
  `savedPicture` named after the link alone. Nothing is read until a client shows it
  (`/requests/thumbnail` or `/requests/process/stream`, as any `savedPicture`): then the
  link goes through the request plugins, gallery-dl's sites included (4 links at a
  time over the libraries, 60 seconds at most), and the thumbnail of the file they give
  (else the file itself when it is a photo) is kept as the other pictures. The file's
  title, else its name without extension, becomes the title of the results kept that
  show that picture and have none: the next answer of what is kept shows it. It is kept
  beside the picture, as long as it: results read again, or another page showing the
  link, take it. One read at a time per link: a client that stops waiting leaves it
  running, and the next one showing the picture waits for it. A link
  that gives no picture, or fails, answers 404, and is read again an hour later at the
  earliest. A plugin leaves a post's `title` empty when the post gives the link no
  name, so the file's name can take its place.
- An hourly task drops what is past 26 hours, then the pictures that neither the results
  kept nor the import queue use.
- Each answer marks the posts the library already has, tagged with the person
  (`RsGroupDownload`'s `inLibrary`): worked out every time, never kept, so a media added
  or removed shows at once. A media holds its post's link as its origin, as the URL
  parsers read it or as it is; both count together. A post is marked when the library has
  all its files: as many as its `fileCount`, else its `files`, else two for an album and
  one for anything else, or one album holding that many (how many an album holds is all
  it says, so it never stands for a `selectedFile`). A request that is one file of a post (a
  `selectedFile`, a `url` that isn't its `origin_url`, or an `origin_url` with a fragment)
  needs that very file, known by its name: the `selectedFile`, else the last part of its
  `url`. An item of several requests needs them all. A link the
  parsers read as a profile marks nothing. In doubt an item is not marked. When the
  parsers take more than 2 seconds for a page of results, only the links as they are
  count.
- Nothing is kept for a library encrypted by its clients (`crypt`). For a library the
  server protects, results and pictures are kept unencrypted: the protection
  hides files from their storage provider, and these never leave the server's folder.

The titles of a person (the metadata search of a library of books, movies or shows) are
not kept.

## Provider plugins

`src/plugins/provider.rs` calls the provider exports (`download_request`, `upload_request`,
`upload_response`, `remove_file`, `file_info`, optional `storage_info` and `list_path`). Each call gets the
plugin's settings as `plugin_settings` and the library's or backup's credential.

An upload is sent only once the server's writer is shut down: a write stopped before
fails the upload rather than storing a partial file (`docs/MEDIA_FILES.md` "A file
written but not saved").

`list_path` gives what is in the folder of a backup, to restore it (`docs/BACKUPS.md`
"Restore"): an `RsProviderPath` with the folder as `source` (and `root`), answered by a list of
`RsProviderEntry` whose `source` is the one `download_request` takes. Without it the plugin
stores backups that can't be restored from their place alone.

A provider answers **404** when the file is not on the storage: the server turns it into
`SourcesError::NotFound` (an HTTP 404 for clients; "already gone" when removing). Any
other code comes back as a plugin error with the plugin's message, and a timeout as 504.
