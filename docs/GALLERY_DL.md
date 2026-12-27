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

Each is downloaded again when it is a week old (checked at start and before each run):
in the background when both are there, runs going on meanwhile; a run waits only when
one is missing. A failed download is tried again after 15 minutes, the old files still
used. The new executable is downloaded first, then swapped in: the swap waits for the
runs, and new runs wait for the swap. On Windows the old executable is moved aside
before (a file still mapped by a process can't be replaced, but it can be renamed),
then deleted.

An admin can also update both at once (`docs/SERVER_TOOLS.md`).

The list skips the link shorteners (the `urlshortener` group: bit.ly, t.co) and any
row whose category isn't ASCII letters, digits, `-`, `_` and `.` (never `..`): a
category goes into file names and option keys.

A site of the list (`GalleryDlSite`, shared crate `domain::gallery_dl`) has its
`category` (gallery-dl's name, e.g. `twitter`), `name`, `domains` (root URLs),
`capabilities` (kinds of pages with an example URL), `login` and `credential_help`
(a short text for the sites we know, else gallery-dl's documentation link).

## The site of a link

The list names one domain per site, while gallery-dl's own patterns take every domain of
a site: one moving from domain to domain, mirrors, old names. So a link is a site's when
it is on one of the site's domains (its host is the domain's or a subdomain, `www.`
aside, and when the domain has a path, `https://www.pixiv.net/novel`, the link's path
starts with it), else when gallery-dl reads it as that site (`tools::gallery_dl::matcher`):
the category of its extractor, counted only for a site of the list (never `directlink`,
gallery-dl's reader of any link to a file). This is the site of a link everywhere: the
fallback, the links an added site's plugin takes (`process`), people's links.

gallery-dl is asked in its server mode, `-S -E` (`-E`: the extractor of a link, matched
offline, no request to any site): started on the first link asked, it listens on a free
local port (`server.port`, a random `server.key` for each start), and stops by itself
after 10 minutes without a link (`server.timeout`). A link is sent with a marker after
it (`redseat-match-end-<n>`, which no extractor reads); gallery-dl answers on its output
(stdout and stderr in one pipe), in order: the link's progress line
(`[server][info] [1/2] <link>`), then `Category / Subcategory` and the values for a link
it reads, an error line for one it doesn't; the marker's progress line ends the answer.
About 1 s to start, then 30 ms a link (200 ms the first link of a site: its code loads);
about 40 MB while it runs.

- One link at a time; each answer is kept (2000 at most, all forgotten past that) until
  the executable changes.
- Only http and https links, without control characters: a link is one line.
- No answer in 5 s (gallery-dl stopped, its listener broken), or a process 30 s from its
  idle stop: it is killed (its whole tree) and started again, once. Still nothing, or it
  doesn't start (not downloaded, no executable for the platform, not listening in 30 s):
  the link is no site's, logged, and for a minute links are no site's without asking
  (each would wait for it otherwise). Not downloaded yet: its download starts in the
  background, the link is no site's at once (a link never waits for a download). A
  platform with no executable never asks it: links are on the list's domains only.
  People's links tell this from a link of no site: those left unread are read again an
  hour later (the others are changed all the same), and a link added meanwhile is kept
  as it is with the library's links read again at the next look.
- The server stopping (Ctrl-C, the restart for the daemon) stops it: the exit runs no
  destructor, and on unix it is in a process group of its own. Killed otherwise (a
  crash), it stops by itself once idle; on Windows its job object goes with the server.
- The swap of the executable stops it (or the next link does, when one is being asked);
  it starts with the execution lock held, as runs do.
- Credentials don't follow: a link off the site's listed domains is read without the
  plugin's credential (a login or an API key isn't tied to a domain as cookies are, and
  a refusal there would say nothing of the credential on the site). A site that moves
  keeps its sign-in once gallery-dl's list names the new domain (refreshed weekly).
- A link on another domain is an account of the site only when gallery-dl reads it
  with the extractor of the site's profiles (the subcategory it gives the site's profile
  example, "User Profiles" else "Creators"): another page, a file or a short link of
  the site on that domain is no account.
- A link on the domains of a site of the list is that site's: an added plugin of another
  site doesn't ask gallery-dl about it, nor does a request aimed at a plugin.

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
401 is recorded before the turn is let go. The blockers too (`docs/PLUGINS.md`,
"Blockers"): an open check of the link's domain, or the plugin's open sign-in when it
has no credential, is checked again once the call has its turn, and the blocker a
failure needs (a run stopped after a few posts too) is opened before the turn is let
go: a call waiting for the turn behind one that met a check never reaches the site.

## A run

`gallery-dl --config-ignore --no-input -j -o output.jsonl=true -o output.private=true
--cache-file <config>/gallery-dl/cache/<category>.sqlite3 [--config-json <run config>]
...`: one JSON message per line, read as it comes. The site's options (its credential)
are never on the command line: they are written to the run's config file,
`<config>/gallery-dl/runs/<random>.json` (0600 on unix), as
`{"extractor": {"<category>": {...}}}` with every value a string as it is (`-o` would
read a password `123456` or `true` as JSON), and deleted after the run (one a crash
left goes a day later, `docs/MEDIA_FILES.md` "Temporary files").
`--config-ignore` skips only gallery-dl's default config files. `PYTHONUTF8=1` and
`PYTHONIOENCODING=utf-8` keep its output UTF-8; a line that still isn't is read with
its bad bytes replaced, and both pipes are read to their end. A Directory message starts a post (one with `count: 0` is
skipped), its files follow (`[3, url, {fields}]`, with `_http_headers` when a download
needs headers). A run reading no post but links to read instead (Queue messages, a
profile answering its media page) runs again on them, in order, until one reads posts:
gallery-dl's `-J` fails with `output.jsonl`. At most 4 links a level, 2 levels; the
links of every link of a level make the next. A refused credential, an anti-bot check,
a rate limit or the time limit (401, 428, 429, 504) ends it at once; another link's failure is kept and the next
link tried; nothing read: the last failure.

- One run at a time per site (the site's turn, which also guards its cookies file); a
  call waits for it at most 2 minutes (504), and a run lasts at most 2 minutes (504),
  the wait for the process's exit included.
- A link is read at most once every 5 minutes (`run_in_turn`, every site, in memory):
  a call made while the same run goes on (same site, link, posts asked, whether it
  keeps its cookies, and credential value) waits for that run instead of starting another, and a run's posts answer the
  same run for 5 minutes (file links stay valid for hours; a player asks for a video
  several times). At most 64 runs kept, the oldest first. A failure is never kept: it
  answers only the calls that waited for that run (a 401 refuses the credential once, a
  429 is seen by each of them), the next call runs again. A run lasts while a call
  waits for it: once none does, it is stopped (`tools::shared_runs`).
- The gdl-org builds are one-file executables whose bootloader starts gallery-dl as a
  child process: every stop (the time limit, a rate limit, the run dropped or
  cancelled) kills the whole tree, the run's process group on unix, its job object on
  Windows (`KILL_ON_JOB_CLOSE`; no console window either). `tools::process_tree`,
  shared with yt-dlp's downloads (its one-file build does the same).
- gallery-dl's own sleeps between requests (Instagram 6 to 12 s) are kept.
- `-o retries=0 -o sleep-429=0 -o extractor.twitter.ratelimit=abort`: a rate limit is
  answered at once. A run whose error output says it waits for a rate limit
  (`Waiting for` or `Waiting until`, with `429 Too Many Requests` or `rate limit`:
  `Waiting until 12:00:00 for rate limit reset`; Bluesky waits as long as the site
  says) is stopped and answers 429.
- `-o extractor.instagram.pinned=false`: the latest posts first.
- `-o extractor.twitter.previews=true -o extractor.tiktok.covers=true`: the covers of
  videos, off by default. Each comes as a file of its own after its video (`type`
  `preview` or `cover`): it is put on the video as its `display_url`, never counted as a
  file of the post (a post of one video stays a video, not an album).
- `-o extractor.tiktok.include=posts -o extractor.tiktok.audio=false`: a TikTok profile is
  its posts, not its picture first; the music of a post of photos is left out.
- A run that read posts answers them, even when it failed after them; a run that read
  nothing answers its failure.

### A run keeping its cookies

Some hosts answer a file only with the cookies its page gave (a guest account's token;
a video whose CDN wants the site's cookies and its referer). gallery-dl's `-j` mode
never writes its cookies anywhere, so a run of `process` without a credential (one
link, its files: requests, adds, previews, link pictures) runs as a download that
fetches nothing instead: `--no-download -d <run folder>/files -C <run folder>/cookies.txt
-o output.mode=false -o init=true -o children=false -o sleep=0
-o postprocessors=[...]`, the other flags as above, with `PYTHONUNBUFFERED=1` (the post
processors don't flush their lines: a run stopped keeps the posts printed). The run
folder is `<config>/gallery-dl/runs/<random>/` (0700 on unix), deleted after the run.
Lookups keep `-j`.

- Its post processors (`metadata`, to stdout) print a line per post, file and link to
  read instead: `redseat:post`, `redseat:file` or `redseat:child`, a tab, then the
  fields as JSON (private ones too: a file's link is its `_url`), read as the `-j`
  messages they stand for. Any other line is skipped.
- `init=true` sets the post processors up before the first message (a profile answers
  links to read instead before any post); `children=false` prints those links instead
  of reading them: they are followed as above, each its own run.
- A download logs its failure instead of printing it and exits with a status other
  than 0: the failure is its last `[<site>][error]` line (`Class: message` for one of
  gallery-dl's failure classes, else the message of an `AbortExtraction`), with the
  codes below. Lines that aren't the site's are skipped: gallery-dl's own
  (`[gallery-dl]`), its downloaders' and post processors', and its cookies file's
  (`cookies: ...`, written after the failure). Exit 64 is still a link it doesn't read.
- Its cookies file (`-C`) is a copy of the cookies given to the run (the site session's
  of the link's host, when it has one: `cookies` in the site's options, left out of
  the run's config), where gallery-dl writes its cookies back at the end
  (`cookies-update`, on by default). `--cookies-export` is not used: with `init=true` it
  breaks the run of a profile (gallery-dl's profile extractors have no cookies to
  write).
- Its cookies: those of that file whose name no cookie given to the run has, of any
  domain (a site may give one again on its host or its parent domain). The cookies
  given are read before the run starts (a site session removed meanwhile removes their
  file); when that file can't be read, the run has none and keeps none.
- Not with a credential: a signed-in run's cookies are the account's. A link off the
  site's listed domains is read without the credential ("The site of a link"), so it
  keeps them.

### Errors

In `-j` mode gallery-dl exits with 0 even on errors (64 for a link it doesn't read):
the failure is the `[-1, {"error", "message"}]` message.

| Code | gallery-dl |
|---|---|
| 401 | `AuthenticationError`, `AuthRequired`; `AbortExtraction` with `redirect to login`, `challenge page` or `home page`; `HttpError` `'401` |
| 404 | `NotFoundError`; `HttpError` `'404`; `AbortExtraction` with `NotFound` or `Unable to resolve handle`; a link it doesn't read (exit 64) |
| 428 | `ChallengeError`: an anti-bot check page. The message is the link that met it (where a person passes the check), as plugins answer it: see docs/PLUGINS.md "An anti-bot check: 428" |
| 429 | `HttpError` `'429`; `Rate limit exceeded`; a rate limit wait (above) |
| 403 | `AuthorizationError` (a private or protected resource, the session valid); `HttpError` `'403` (not a refused credential, see docs/PLUGINS.md) |
| 504 | the 2-minute limit |
| 500 | anything else |

A check, like a refused credential, a rate limit and the time limit, ends the reads of
the run at once (no other queued link is tried). A run stopped by a check or a refused
credential (428, 401) after a few posts answers that failure, not the posts it read: a
lookup's partial page is never kept as what the person has (`docs/PLUGINS.md`, "Medias
of a person, kept"), and the work waits for the blocker. Like any failed run, it is
never kept for the next calls: once the blocker is solved, the same run runs again. A
run stopped by a rate limit or the time limit keeps what it read. A site plugin's lookup answering 428 opens a
verify blocker on the link's domain; its `process` answering 428 is the request waiting
for the check (`requireUser` + `verify`), as is the fallback's (below). While that check
is awaited, a run of a link of its domain answers 428 at once, gallery-dl not started.
See docs/PLUGINS.md "Blockers".

## Lookup

`RsLookupQuery::Person` only (else not applicable): the person's social links whose
platform is the site's category (case aside; `x` is `twitter`), links of a post or
a file aside, one for each of their accounts on the site (an account written in two ways
is one). The profile link is the site's "User Profiles"
example (else "Creators", else "Media Files") with the link's id in place of its one
placeholder (`USER`, `USERNAME`,
`HANDLE`, `NAME`, `MODEL`, `BLOG` or `12345`; a page with two, like `SERVICE`, is
skipped); an id that is already a link is used as it is. The profile link must be on
the site (see Process): an id that is a link elsewhere, or that has `/ ? # @ : \` or a
space (a leading `@` aside), is left out. No link: not applicable.

On Twitter a profile is its media tab, which the site answers empty for some accounts
whose posts hold files: a profile that lists no post (and wasn't stopped) is read again
from all its posts (`<profile>/tweets`, only then: more calls to the site). Its posts
without files count too (`text-tweets`), so a page is the 12 latest posts, some with no
file, and costs a few calls however long the account posted no file.

### Links of people

A link pasted on a person (`add_social_url`, and the library's `plugins/url/parse`) is
read by the library's URL plugins, else as an account of a site of the list ("The site of
a link"), whether it is added as a plugin or not (`platform` its category, `type`
profile), else kept as it is
(`platform` `link`), and no lookup reads it. A profile a plugin reads counts only when its
id is one and it opens (the plugin, or the list of sites, gives its address).

An account takes the place of the link, so in doubt a link stays as it is. One of a site
of the list must be on the host and have the path of the site's "User Profiles" example
(else "Creators"; `twitter.com` is `x.com`), any host when gallery-dl reads the link as
the site, with:

- an id of letters, digits, `.`, `_`, `-` and `~`, a number where the example has `12345`;
- no page of the site at its place: one its other examples name (`/photos`,
  `/photo_12345`), a usual one (`/search`, `/home`), a file (`.php`);
- no parameter but those added by sharing (`igsh`, `_t`, `utm_...`), left out.

`src/model/person_links.rs` reads the plain links again when what reads them changes: the
list of sites, gallery-dl's executable (replaced: it may read a site on more domains), or
the library's URL plugins (added, removed, another version). It looks
every minute, and reads them once the change is the same at two looks (plugins load one
after the other); also once after the server starts; an hour later after a failure. A link
that is now a profile is replaced, at its place, by its account, on the person's links as
they are then; `people` events tell of it, up to 100 people each, and the person is tagged
on the medias the account posted (`docs/MEDIA_FILES.md` "The account a media comes
from"). Libraries encrypted by their clients (`crypt`) are left alone.

An account no URL plugin gives the address of opens on its profile link.

### Pages

12 posts a page (`--post-range`; for TikTok its own `tiktok-range`, as with the other it
lists the whole profile before its first post); the page key is the first post of the next page,
given while a page is full (`--post-range 13-24` reads the first pages again; fine). A
key that isn't a number from 1, or would overflow, reads the first page.

Several accounts are read one after the other (the site's turn), a run each: up to 12
posts a page of each, in one list, newest first, a post of two accounts once. The page
key is `13` while each of them has more, else it names those that do
(`13:5f3a9c01,c2d47e80`, the start of the SHA-256 of their links): the others are not
read again. An account that fails (renamed, private) is logged and the others answer. A
401, 429 or 504 fails the lookup at once, also one met after a few posts of an account
when another is left to read. No account gives a post: the failure, one that isn't a 404
first (a 404 is kept as "nothing found").

One request per post, newest first:

- `url` and `origin_url`: the post key (below), `permanent`, `unprocessed`: adding it
  processes it;
- `kind` Album when it has several files, else Photo or Video (with `filename` and
  `mime`); `file_count`: how many adding it gives (one without a page link);
- `thumbnail`: its first photo, else a video's cover (`display_url`: Instagram,
  Twitter, TikTok; else the file's `thumbnail`, as file hosts give it), with the file's headers (a file read alone too); `created` from `date`;
  `title`: the post's title, else the first line of its text; `description`: its text
  (`content`, `text`, `description`, `caption` or `desc`).

A post without a link (its key isn't one) is its first file, with the headers it
needs, not permanent.

### Post key

What tells a post from another, day after day (a follow's "seen"): its first link
among `post_url`, `url`, `permalink`; else for Bluesky
`https://bsky.app/profile/{author.handle}/post/{post_id}`, for Twitter
`https://x.com/{author.name}/status/{tweet_id}`, for TikTok
`https://www.tiktok.com/@{author.uniqueId}/video/{id}`; else `{category}:{post_id or id}`.
Instagram's is `https://www.instagram.com/p/{code}/`, the key of the Instagram wasm
plugin too.

## Process

Only a link of the site ("The site of a link": one of its domains, or read as the site
by gallery-dl, then without the credential). Anything else answers 404 at once, no run. Its files (every post's):

- one file: the file;
- several: `needFileSelection` with `files` (named `{filename}.{extension}`, with
  their `mime`, and their `size` when the site gives one), unless `selectedFile` names
  one.

A file's size is its `size`, else `filesize` field (file hosts give one), in bytes: a
whole number, or one written as text; none otherwise.

The file: its link, its headers (`_http_headers`), `filename`, `mime`, `kind`, its
`size` when the site gives one (never the page's), not permanent; the page's referer and cookies dropped; the cookies the site set during the
run ("A run keeping its cookies") for the file's host (their domain is the host or one
of its parents; a secure one only over https; its path the file's or a parent of it),
but a name the file already has, and
when some were added, the page's site (`https://<page host>/`) as referer unless its
headers name one (the file's picture, when it is the file itself or its cover, gets
them the same way); `finalPublic`
when it needs no headers, else `finalPrivate`. A file still without a referer that its
host refuses (401 or 403 to a quick `HEAD`) and answers with the page's site as
referer (some image hosts refuse any other, gallery-dl sends it) gets that referer and
is `finalPrivate`: a file answered without one stays as it is, a redirect when it
was one. Its picture the same, checked on its own unless it is the file's link. A video gallery-dl
leaves to yt-dlp (`ytdl:<link>`) is that link, `finalPrivate`: the readers hand a page
or a playlist to yt-dlp.

A video left to yt-dlp with a streaming manifest (`_ytdl_manifest`: `dash` or `hls`)
carries it in the request's `manifest` (`docs/PLUGINS.md`, "A streaming manifest"), so
yt-dlp reads the manifest, as gallery-dl's own downloader does, never the site's page:

- `_ytdl_manifest_data` (the MPD or M3U8 text) is its `data`; the link is then only a
  name, never opened (Instagram's is a made-up `.../p/<code>/1.mp4`). Without it, the
  link is the manifest's own.
- the manifest's headers (`_ytdl_manifest_headers`) go with the file's
  (`_http_headers`), over one of the same name; its cookies (`_ytdl_manifest_cookies`,
  an object or name and value pairs) go to the link's host, and only there: the
  server sends a cookie only to its domain, so the fallback, on another host, reads
  without them.
- the first `_fallback` link is its `fallback`: the plain file read when reading the
  manifest fails (Instagram's merged 720p MP4 under its DASH 1080p).
- `_ytdl_manifest_remux` is not read: yt-dlp's output is always remuxed to MP4.

Of gallery-dl's sites, only Instagram gives a manifest's data, a DASH MPD whose links
are absolute. The others give the manifest's link (HLS mostly, DASH for Reddit). A
manifest's data must name absolute links: a relative one would have no base (see
`docs/PLUGINS.md`), and its file is read through the fallback. Data naming a link of
another scheme (`file:`…), or over 512 KiB, is refused before yt-dlp runs
(`docs/PLUGINS.md`, "Safety"): the fallback is read.

## Credentials

The plugin's credential becomes options for its site only (`extractor.<category>` in
the run's config file; a key without the site would apply to every site):

- **Cookies**: the credential's `password` is written to
  `<config>/gallery-dl/cookies/<credential id>/<category>.txt` when it differs from the
  file (a temporary file moved in place; 0600 on unix), passed as `cookies`, with
  `settings.userAgent` as `user-agent`. Netscape cookies.txt text is written as it is;
  a cookie header (`name=value; name2=value2`) becomes a line per cookie for each of
  the site's domains and their subdomains: one file per site, so two sites sharing a
  credential never write the same file. Deleting the credential deletes its folder.
- **Password**: `username` and `password`.
- **Token**: `api-key`.

Limits:

- gallery-dl doesn't write cookies back: in `-j` mode it never does, and a run keeping
  its cookies writes them to its own copy, never to the credential's file. A site
  rotating its cookies ends the session once the browser's copy moved on; sign in
  again (change the credential).
- OAuth sign-in is not offered yet.

## Fallback

A request no plugin takes (`PluginManager::request`, see `docs/PLUGINS.md`
"Requests"), when it is not a plain file and it is a link of a site of the list ("The
site of a link": the most specific of the sites whose domains it is on, else the site
gallery-dl reads it as): processed by gallery-dl, without credential.
Not when the request was aimed at a plugin, nor when a plugin of that site
(`gallery-dl:<category>`) is among the plugins the request could use: its answer (a
refused credential, a rate limit, a failure) stands, the fallback never goes around
it. A challenge page (428) makes the request wait for the check (`requireUser` +
`verify` on the link), its blocker opened before the site's turn is let go of, as a
plugin's run does: a fallback run waiting for the turn doesn't ask the site (a 401
opens nothing: the fallback has no sign-in). When gallery-dl can't read it, the usual fallback (yt-dlp for a
page). A link on no site's domain waits for gallery-dl's answer: about 30 ms, 1 s when
gallery-dl has to start.
