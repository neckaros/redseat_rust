# gallery-dl sites

[gallery-dl](https://codeberg.org/mikf/gallery-dl) reads the posts and files of
hundreds of sites (Instagram, X/Twitter, Bluesky, Reddit...). The server runs it for:

- the sites an admin adds: each is a plugin, enabled per library like any other, with
  a credential, that finds and follows people (lookup) and reads the site's links
  (request);
- page links of any gallery-dl site no plugin takes (the fallback, below).

Code: `src/tools/gallery_dl/` (the binary, the list of sites, a run; free of
`crate::model`, routes and store) and `src/plugins/gallery_dl.rs` (the plugin calls and
the fallback).

## Binary and list of sites

At start, in the background, the server downloads into its `tools` folder:

- the one-file executable of [gdl-org/builds](https://github.com/gdl-org/builds)
  (`gallery-dl.exe` on Windows, `gallery-dl` on Linux x86_64 and macOS arm64);
- gallery-dl's list of supported sites (`docs/supportedsites.md`), saved parsed as
  `gallery-dl-sites.json`.

Each is downloaded again when it is a week old (checked at start and before each run);
a failed download is tried again after 15 minutes, the old files still used. A run
waits for a replacement of the executable, and a replacement for the runs.

A site of the list (`GalleryDlSite`, shared crate `domain::gallery_dl`) has its
`category` (gallery-dl's name, e.g. `twitter`), `name`, `domains` (root URLs),
`capabilities` (kinds of pages with an example URL), `login` and `credential_help`
(a short text for the sites we know, else gallery-dl's documentation link).

## Adding a site

Admins only:

| Route | Answer |
|---|---|
| `GET /plugins/gallerydl/sites` | every site; `plugin` is the id of its plugin when added. 503 while the list is not downloaded yet |
| `POST /plugins/gallerydl/sites/:category` | adds the site: a plugin row (path `gallery-dl:<category>`), loaded; answers the plugin. A site already added answers its plugin |
| `DELETE /plugins/:id` | removes it, as any plugin |

The plugin's infos come from the site: name `<Site> (gallery-dl)`, capabilities
Lookup and Request, credential from `login` (Cookies: `CredentialType::Cookies` with
the first domain; Supported/Required login: `Password`; API key: `Token`; OAuth and
none: no credential for now).

## Runtime

A loaded plugin (`LoadedPlugin`) has a runtime: a wasm module, or a gallery-dl site
(`PluginRuntime::GalleryDl`). `LoadedPlugin::call_get_error_code` dispatches on it: a
gallery-dl site's call takes and answers the same JSON a wasm plugin's does, so every
caller is the same. Only `lookup` and `process` exist; any other function answers 404,
like a function a wasm plugin doesn't export.

The refused credential rule (`docs/PLUGINS.md`, "A refused credential: 401") applies
as for wasm: checked before the call, and again once the call has its site's turn; a
401 is recorded before the turn is let go.

## A run

`gallery-dl --config-ignore --no-input -j -o output.jsonl=true -o output.private=true
--cache-file <config>/gallery-dl/cache/<category>.sqlite3 ...`: one JSON message per
line, read as it comes. A Directory message starts a post (one with `count: 0` is
skipped), its files follow (`[3, url, {fields}]`, with `_http_headers` when a download
needs headers). A run reading no post but links to read instead (Queue messages, a
profile answering its media page) runs again on them, in order, until one reads posts:
gallery-dl's `-J` fails with `output.jsonl`.

- One run at a time per site (the site's turn, which also guards its cookies file); a
  call waits for it at most 2 minutes (504), and a run lasts at most 2 minutes (504).
- gallery-dl's own sleeps between requests (Instagram 6 to 12 s) are kept.
- `-o retries=0 -o sleep-429=0 -o extractor.twitter.ratelimit=abort`: a rate limit is
  answered at once. A run whose error output says it waits for a rate limit
  (`Waiting for ... (429 Too Many Requests)` or `(rate limit)`, Bluesky waits as long as
  the site says) is stopped and answers 429.
- `-o extractor.instagram.pinned=false`: the latest posts first.
- A run that read posts answers them, even when it failed after them; a run that read
  nothing answers its failure.

### Errors

In `-j` mode gallery-dl exits with 0 even on errors (64 for a link it doesn't read):
the failure is the `[-1, {"error", "message"}]` message.

| Code | gallery-dl |
|---|---|
| 401 | `AuthenticationError`, `AuthorizationError`, `AuthRequired`; `AbortExtraction` with `redirect to login`, `challenge page` or `home page`; `HttpError` `'401` |
| 404 | `NotFoundError`; `HttpError` `'404`; `AbortExtraction` with `NotFound` or `Unable to resolve handle`; a link it doesn't read (exit 64) |
| 429 | `HttpError` `'429`; `Rate limit exceeded`; a rate limit wait (above) |
| 403 | `ChallengeError` (an anti-bot page); `HttpError` `'403` (not a refused credential, see docs/PLUGINS.md) |
| 504 | the 2-minute limit |
| 500 | anything else |

## Lookup

`RsLookupQuery::Person` only (else not applicable): the person's social link whose
platform is the site's category (case aside; `x` is `twitter`), post links aside. The
profile link is the site's "User Profiles" example (else "Creators", else "Media
Files") with the link's id in place of its one placeholder (`USER`, `USERNAME`,
`HANDLE`, `NAME`, `MODEL`, `BLOG` or `12345`; a page with two, like `SERVICE`, is
skipped); an id that is already a link is used as it is. No link: not applicable.

12 posts a page (`--post-range`); the page key is the first post of the next page,
given while a page is full (`--post-range 13-24` reads the first pages again; fine).

One request per post, newest first:

- `url` and `origin_url`: the post key (below), `permanent`, `unprocessed`: adding it
  processes it;
- `kind` Album when it has several files, else Photo or Video (with `filename` and
  `mime`);
- `thumbnail`: its first picture (with its headers); `created` from `date`; `title`:
  the post's title, else the first line of its text; `description`: its text
  (`content`, `text`, `description` or `caption`).

A post without a link (its key isn't one) is its first file, not permanent.

### Post key

What tells a post from another, day after day (a follow's "seen"): its first link
among `post_url`, `url`, `permalink`; else for Bluesky
`https://bsky.app/profile/{author.handle}/post/{post_id}`, for Twitter
`https://x.com/{author.name}/status/{tweet_id}`; else `{category}:{post_id or id}`.
Instagram's is `https://www.instagram.com/p/{code}/`, the key of the Instagram wasm
plugin too.

## Process

Only a link whose host is one of the site's domains (or a subdomain, `www.` aside):
anything else answers 404 at once, no run. Its files (every post's):

- one file: the file;
- several: `needFileSelection` with `files` (named `{filename}.{extension}`), unless
  `selectedFile` names one.

The file: its link, its headers (`_http_headers`), `filename`, `mime`, `kind`, not
permanent; `finalPublic` without headers, else `finalPrivate`. A video gallery-dl
leaves to yt-dlp (`ytdl:<link>`) is that link, `finalPrivate`: the readers hand a page
or a playlist to yt-dlp.

## Credentials

The plugin's credential becomes options for its site only (`extractor.<category>.*`;
a key without the site would apply to every site):

- **Cookies**: the credential's `password` is written to
  `<config>/gallery-dl/cookies/<credential id>.txt` when it differs from the file,
  passed as `cookies`, with `settings.userAgent` as `user-agent`. Netscape cookies.txt
  text is written as it is; a cookie header (`name=value; name2=value2`) becomes a line
  per cookie for each of the site's domains and their subdomains. Deleting the
  credential deletes its file.
- **Password**: `username` and `password`.
- **Token**: `api-key`.

Limits:

- gallery-dl doesn't write cookies back in `-j` mode: a site rotating its cookies ends
  the session once the browser's copy moved on; sign in again (change the credential).
- the cookies files of removed credentials stay (small, overwritten when the id is
  used again).
- OAuth sign-in is not offered yet.

## Fallback

A request no plugin takes (`PluginManager::request`, see `docs/PLUGINS.md`
"Requests"), when it is not a plain file and its host is one of a gallery-dl site's
domains, added or not: processed by gallery-dl, without credential. When gallery-dl
can't read it, the usual fallback (yt-dlp for a page). The host is looked up in the
list of sites: other links never wait for gallery-dl.
