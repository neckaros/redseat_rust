# Server-Sent Events (SSE) API

This document describes the SSE endpoint for receiving real-time events from the server. SSE provides an alternative to Socket.IO for clients that prefer a simpler, HTTP-native approach.

## Overview

- **Endpoint**: `GET /sse`
- **Authentication**: Requires valid authentication (same as other API endpoints)
- **Protocol**: Standard SSE (EventSource API)
- **Direction**: Server-to-client only (one-way)
- **Compression**: none. The server compresses only `application/json` answers, so events are never held back in a compressor's buffer

Both SSE and Socket.IO broadcast the same events. Choose SSE when you need:
- Simpler client implementation
- HTTP/2 multiplexing benefits
- Native browser EventSource support
- One-way server push only

## Query Parameters

| Parameter | Type | Description |
|-----------|------|-------------|
| `libraries` | string (optional) | Comma-separated list of library IDs to filter events |

Example: `/sse?libraries=lib1,lib2` will only receive events for those libraries.

## Book, movie, and show deletion

`DELETE /libraries/{libraryId}/books/{bookId}`,
`DELETE /libraries/{libraryId}/movies/{movieId}`, and
`DELETE /libraries/{libraryId}/series/{serieId}` accept `?deleteMedias=true`.
The default is `false`: media entries and files are kept, with links to the
removed book, movie, or show detached. Book and movie deletion emits a `medias`
event with action `updated` for the detached entries before the title deletion
event. Show deletion also removes its episode records.

With `deleteMedias=true`, library admin permission is required. All directly
associated media entries are deleted through the normal media lifecycle, emitting
one `medias` event with action `deleted` per item before the final `books`, `movies`, or
`series` deletion event. Non-virtual libraries also delete the source files;
virtual libraries keep external files untouched. File deletion failures stop the
operation; previously deleted media remain deleted and the title can be retried.
Missing files do not prevent entry deletion. Event payloads are unchanged.

## Event Types

| Event Name | Description | Required Permission |
|------------|-------------|---------------------|
| `heartbeat` | Transport keepalive emitted every 30 seconds; clients should ignore its `{}` payload | None beyond SSE authentication |
| `library` | Library created/updated/deleted, and its plugins to sign in again changed (`signIn`), or it was restored (`toRestore`) | Library read access |
| `library-status` | Library status changes | Library admin |
| `medias` | Media items created/updated/deleted | Library read access |
| `upload_progress` | Upload progress | Library read access |
| `convert_progress` | Video conversion progress | Library read access |
| `episodes` | Episodes created/updated/deleted | Library read access |
| `series` | Series created/updated/deleted | Library read access |
| `movies` | Movies created/updated/deleted | Library read access |
| `books` | Books created/updated/deleted, including metadata and relationship refreshes | Library read access |
| `people` | People created/updated/deleted | Library read access |
| `tags` | Tags created/updated/deleted | Library read access |
| `channels` | IPTV channels created/updated/deleted | Library read access |
| `backups` | Backup job events | Library admin (without the `password`) or server admin |
| `backups-files` | Backup file progress | Server admin only |
| `restores` | Progress of a restore, at most every 500 ms in a phase | Server admin only |
| `media_progress` | Playback position tracking | User-specific (only progress owner) |
| `media_rating` | Rating changes (media, movies, series, episodes, books, people) | User-specific (only rating owner) |
| `watched` | Content marked as watched | User-specific (only watched owner) |
| `unwatched` | Content unmarked as watched | User-specific (only watched owner) |
| `view_progress` | Resume position saved for a movie or episode | User-specific (only progress owner) |
| `request_processing` | Request processing status updates | Library read access |
| `embedding_progress` | Progress of a background media embedding pass | Library read access |
| `tagging_progress` | Progress of a background tagging pass of one model over a library | Library read access |
| `person_follows` | People followed on a lookup plugin: followed, unfollowed, mode changed, checked (with what a check added) | Library read access |
| `person_queue` | The people import queue: items queued, being imported or failing to, imported or dismissed | Library read access |
| `blockers` | Something only a person can do (an anti-bot check, a sign-in) met by server work: opened, its waiting work changed, closed (solved or dismissed) | Server admin only (`is_admin`, a share token is never one) |

`GET /libraries/:libraryId/books/:id/metadata/refresh` refreshes a book from
metadata plugins and emits a `books` event with `action: "Updated"` when scalar
metadata, tags, or people relationships change. Newly created tag entities also
emit their normal `tags` `Added` events, and a newly resolved series emits its
normal `series` `Added` event. The refresh requires library Write access and
matches provider results against the book's known IDs when present; books
without an external ID accept the first matching book result so they can be
enriched.

The endpoint sends `Cache-Control: no-cache, no-transform` and
`X-Accel-Buffering: no` so reverse proxies flush heartbeat and data events
immediately instead of buffering an otherwise idle stream.

When an authorized server administrator connects or reconnects, the server first
emits an `updated` `backups` event for every configured backup with its current
in-memory status. This snapshot clears stale `inProgress` client state after a
server restart or a missed terminal event. Live events that occur while the
snapshot is assembled are queued; backup updates are coalesced into the snapshot
so it cannot be followed by older backup state, and other events are delivered
afterward.

## Entity search streams

The following entity-scoped endpoints stream source lookup results as SSE:

- `GET /libraries/{libraryId}/books/{bookId}/searchstream`
- `GET /libraries/{libraryId}/movies/{movieId}/searchstream`
- `GET /libraries/{libraryId}/series/{serieId}/seasons/{season}/searchstream`
- `GET /libraries/{libraryId}/series/{serieId}/seasons/{season}/episodes/{number}/searchstream`
- `GET /libraries/{libraryId}/people/{personId}/searchstream`: media of the
  person (photos they posted, ...). Plugins get a person query with the
  person's name, ids and `socials` links; every result is tagged with the
  person. `POST /libraries/{libraryId}/people/{personId}/search` with one
  result's request adds it to the library, tagged with the person; a result
  already in the library answers its media, tagged with the person when it is
  not yet (`docs/MEDIA_FILES.md`). When the
  result holds several files (an Instagram carousel), it answers
  `{"needFileSelection": true, "request": ...}` with the files in
  `request.files`: resend the request with `selectedFile` set to one name.

All entity lookup endpoints, including their non-streaming `/search` variants,
accept these optional query parameters:

- `name`: a non-empty title/name override to use for the plugin lookup instead of
  the entity's stored title/name.
- `source`: a plugin/source path or stored plugin ID (or a comma-separated list
  when requesting the first page) to query.
- `pageKey`: an opaque provider-specific page key passed through to the selected
  plugin. A request with `pageKey` must identify exactly one non-empty `source`,
  because page keys are not portable across providers. Non-blank page keys are
  preserved verbatim, including leading or trailing whitespace.

The medias of a person are kept by the server for 26 hours (`docs/PLUGINS.md`, "Medias of
a person, kept"): each source's results then have `checked`, when the source was read
(ms), in the stream's events and in `/search`. `refresh=true` reads the sources again.
Each of their `downloads` the library already has says so (`inLibrary`).

For example, the next page of movie results from one lookup plugin can be
requested with:

```text
GET /libraries/{libraryId}/movies/{movieId}/searchstream?name={alternateTitle}&source={pluginId}&pageKey={pageKey}
```

The server does not impose the current 25-result page size. Each plugin decides
its page size and how its page key is encoded; plugins that ignore `pageKey`
remain single-page sources. A non-streaming `/search` response is grouped by
source so every provider can return its own continuation cursor:

```typescript
interface LookupSourceResults {
  sourceId: string;
  sourceName: string;
  results: RsGroupDownload[];
  nextPageKey?: string;
  checked?: number; // ms, medias of a person only
}

type LookupResponse = LookupSourceResults[];
```

`sourceId` is the unique stored plugin ID, so it identifies one installation
even when multiple installed plugins use the same WASM path.

Lookup plugins can advertise another page by wrapping their existing result:

```json
{
  "result": { "requests": [] },
  "nextPageKey": "provider-defined-opaque-cursor"
}
```

The `result` value uses the existing `RsLookupSourceResult` representation, so
`groupRequest`, `notFound`, and `notApplicable` remain valid alternatives.
Unwrapped legacy plugin responses are still accepted, but cannot advertise a
continuation cursor.

Each source emits a `results` event with both the legacy flattened requests and
the complete grouped downloads:

```typescript
interface LookupSearchEvent {
  sourceId: string;
  sourceName: string;
  // Backward-compatible flattened view: one entry per request.
  results: Array<{
    request: RsRequest;
    matchType?: RsLookupMatchType;
  }>;
  // Group-aware view: preserves provider grouping and group metadata.
  downloads: RsGroupDownload[];
  nextPageKey?: string;
  checked?: number; // ms, medias of a person only
}

interface RsGroupDownload {
  group: boolean;
  groupThumbnailUrl?: string;
  groupFilename?: string;
  groupMime?: string;
  requests: RsRequest[];
  infos?: MediaForUpdate;
  matchType?: RsLookupMatchType;
  inLibrary?: boolean; // already in the library, medias of a person only
}
```

Existing clients can continue consuming `results` unchanged. Group-aware
clients should consume `downloads` instead and must not render both views. A
provider result that is not grouped is still represented in `downloads` with
`group: false`. The server adds the searched book, movie, series, season, and
episode association to each download before emitting it, so a grouped download
can be posted to `POST /libraries/{libraryId}/medias/download` without losing
its entity relationship.

`library-status` is also used for async library deletion lifecycle updates. Current messages include:
- `delete-started`
- `delete-removing-tracked-media`
- `delete-media-progress:{current}/{total}`
- `delete-cleaning-local-cache`
- `delete-cleaning-database-files`
- `delete-completed`
- `delete-failed: ...`

Protecting a library, or stopping to (`docs/LIBRARIES.md` "Protection by the server"),
emits these messages. The library stays usable all along:

- `encryption-running`: its files start to be converted
- `encryption-retry: ...`: some couldn't be, and are tried again later
- `encryption-completed`

A `library` event comes when the change is asked for, and when it is done. The conversion of
the files earlier servers encrypted sends none.

A `channels` event carries `{ library, channels: [{ action, channel }] }`. The
channel object is the one returned by `GET /libraries/{libraryId}/channels`: it
has `id`, `name`, and when known `tvgId` (EPG id), `country` (the prefix
of the playlist names, `FR` for `|FR| TF1 HD`: a country or a region such as
`AR`, not the language), `tags`, `channelNumber`, `posterv`, `modified` and
`added`. A playlist refresh groups the entries of a channel by country and name
without the quality: `|FR| TF1 HD` and `|FR| TF1 FHD` are variants of one channel,
`|BE| AB3` and `|FR| AB3` are two channels.

Each channel comes whole, with its `variants` (its streams). A playlist refresh
tells only the channels it added, changed (name, EPG id, logo URL, groups or
streams) or removed: a refresh of the same playlist sends no `channels` event, and
a channel's `modified` moves only when it changes, its streams and groups
included. A new logo URL
raises `posterv` and drops the stored logo, so the next image request fetches the
new one.

An IPTV playlist refresh (`POST /libraries/{libraryId}/channels/import`,
`/channels/refresh` or the daily scheduled refresh) reports its progress with
`Fetching M3U playlist...`, `Parsed {n} entries, importing...` and
`Import complete: ...`. A refresh refused because the provider answered an HTTP
error, something that is not an M3U playlist, or a playlist without live channels
while the library has some, sends `M3U refresh refused, channels kept: {reason}`;
no channel is changed and no `channels` event is sent.

Background media embedding (see `docs/EMBEDDINGS.md`) does not use
`library-status`. It has its own `embedding_progress` event:

```json
{
  "embeddingProgress": {
    "library": "<library id>",
    "state": "running",
    "embedder": "embeddinggemma-2/q4/t140",
    "processed": 12,
    "embedded": 11,
    "total": 5400
  }
}
```

- `total` is the number of medias the pass covers: those pending when it started,
  kept in step with uploads and deletions since, so it is never below `processed`.
- `processed` is how many were tried so far, and `embedded` how many of those
  succeeded (the others failed).
- A pass over a library sends `started` once, before the model is loaded (and, the
  first time, downloaded), then `running` after each media, then exactly one of
  `completed`, `paused` (the library was paused; resuming starts a new pass),
  `stopped` (embeddings were turned off for the library, or it was removed),
  `interrupted` (left after repeated failures, a later pass carries
  on) or `failed` (it could not run, for example the model cannot be loaded; the
  reason is in the server log).
- Nothing is sent for a library with no pending media.
- A stored vector sends no `medias` event, though it moves the media's `modified`
  forward. A client keeping the vectors (`embedding=true` on the media listing, see
  `docs/EMBEDDINGS.md`) syncs by modified date again on these events.

The background tagging pass (see `docs/TAGGING.md` "The tagging pass") has its own
`tagging_progress` event, one pass per model and library:

```json
{
  "taggingProgress": {
    "library": "<library id>",
    "model": "tagger:wd-v3",
    "state": "running",
    "processed": 12,
    "tagged": 11,
    "total": 5400
  }
}
```

- `model` is the plugin path of the model (`tagger:wd-v3`, `tagger:ram-plus`, or the
  file of a model installed by hand, `wd-v1-4-tags.onnx`).
- `total` is the number of medias the pass covers: those pending when it started,
  kept in step with uploads and deletions since, so it is never below `processed`.
- `processed` is how many were tried so far, and `tagged` how many of those
  succeeded (the others failed).
- A pass sends `started` once, before the model is loaded, then `running` after each
  media, then exactly one of `completed`, `stopped` (the model was taken off the
  library, or the library removed or being deleted), `interrupted` (left after
  repeated failures or on medias it could not read, a later pass carries on) or
  `failed` (it could not run, for example the model cannot
  be loaded; the reason is in the server log).
- Nothing is sent for a model with no pending media, nor for a built-in model whose
  files are still downloading (its medias wait for a later pass).
- Each media tagged also sends one `medias` event (`Updated`) with its new tags (the
  tags the model gave it before taken off), each score with its `model`.

Removing a model's tags from a library
(`DELETE /libraries/{libraryId}/medias/tagging/models/{pluginId}/tags`, see
`docs/TAGGING.md` "Removing a model's tags") can change tens of thousands of medias and
delete thousands of tags at once, so it sends few events rather than one per item:

- `tags` events (`Deleted`) with the tags deleted, up to 100 tags each, folders last.
  Each also gets a deletion record (`/deleted`) for clients that sync.
- Then `medias` events (`Updated`) with the medias that lost tags, up to 100 medias
  each, as for the medias tagged with the people of their account. They are sent in
  the background once the route has answered, the medias of each read just before it
  is sent (one event's medias in memory at a time). Their `modified` moved forward, so a
  client that missed them gets them by syncing on modified dates.
- `tags` events (`Updated`) with the tags kept that lost the model's ids (a person's
  tags, tags another model shares), up to 100 tags each.
- No event when nothing changed.

The management of a model's tags (`docs/TAGGING.md` "Managing a model's tags") sends the
usual tag events: moving a model's id or copying another model's choices sends `tags`
(`Updated`) with the tags whose ids changed, and a merge of a model's own tag into a
person's sends `tags` (`Deleted`) with the merged tag and (`Updated`) with the tag that
received it, as a merge through the tags route does.

Any tag merge (the tags route, a move, a copy), and an edit moving a tag's relations to
another (`migrateTo`), then sends `medias` events (`Updated`)
with the medias that had the merged tag, now on the tag that received it, and `books`
events (`Updated`) with the books that had it (`people` events first, for the people who
had it), up to 100 each, in the background once
the merge is done, as for a removal of a model's tags. Their `modified` moved forward
too. The merged tag's descendants are not deleted: they move under the tag that
received it and come in the `tags` (`Updated`) events with it, up to 100 tags each.

### People followed on a lookup plugin

A person can be followed on a plugin of the person's searches: in a library of
photos, a lookup plugin of their media lookup (`/people/:id/search`, Instagram for
their Instagram link); in a library of books, movies or shows, a metadata plugin of the
search of their titles (Found Online: an author's books, an actor's movies), by its
source id in that search (`sourceId`).
`GET /libraries/:libraryId/people/:id/follows` lists the follows,
`POST .../follows` with `{"plugin": "<source id>", "mode": "queue"}` follows (library
Write access, a person saved in the library; following again answers the same follow,
in the mode asked), and `DELETE .../follows/:followId` stops. The server then checks
each follow once a day (see `src/model/person_follows.rs`): it reads the plugin's first
page and takes what it has not seen yet; what the plugin found when the person was
followed counts as seen, and so does a post published (`created`) more than two days before
that (an account added to the person's links later). By the follow's `mode`:

- `queue` ("Follow"): it waits in the library's import queue (below) for the user;
- `import` ("Auto import", what a follow made before the modes does): it is added at
  once, a post tagged with the person, a title with its people, series and tags. An
  item already in the library is not an error: a post is the media there, tagged
  with the person when it is not yet, and listed in `added`.

Each change sends a `person_follows` event:

```json
{
  "personFollows": {
    "library": "<library id>",
    "follows": [{
      "action": "updated",
      "follow": {
        "id": "<follow id>", "person": "<person id>", "plugin": "<source id>",
        "mode": "import", "created": 1765000000000, "lastChecked": 1765086400000,
        "added": 3, "failures": 0
      },
      "added": ["<media id>"]
    }]
  }
}
```

- `added` (in the follow) counts what its checks added or queued since it was
  followed; `added` beside it lists the medias or titles this check just added (left
  out when none, and when it queues). Those also send their usual `medias`, `books`,
  `movies` or `series` events.
- A check that failed (the plugin unreachable, rate limited) has `failures` (in a row)
  and `lastError`; the next check waits longer each time, up to 8 days. A follow whose
  person was deleted is removed (`deleted`).
- A check meeting a blocker (the plugin's credential refused or missing, 401, or an
  anti-bot check, 428, see `docs/PLUGINS.md`) waits on it ("Blockers" below): the
  follow stays due, with no failure and no event, is not checked again meanwhile, and
  is checked as soon as the blocker is solved. A refused credential is also named in
  the library's `signIn`. An auto import meeting one stops there (the items not added
  stay unseen) and waits on it the same way. When it met it partway through a post,
  the post is seen and the rest of it is queued (import queue below), waiting on the
  blocker as a queued import does, so it is not added twice.

### People import queue

What `queue` follows found waits in the library's import queue until the user imports
or dismisses it: `GET /libraries/:libraryId/people/queue` lists it (library Read
access), oldest found first. `POST .../people/queue/import` and
`POST .../people/queue/dismiss` with `{"ids": ["<queued id>"]}` (library Write access)
import or dismiss items: one, or all of a person's. A dismissed item stays seen: no
check queues it again. Imports run one after the other in the background; the answer
is the items being imported (those importing already left out). Dismissing leaves out
the items being imported. Each change sends a `person_queue` event:

```json
{
  "personQueue": {
    "library": "<library id>",
    "items": [{
      "action": "added",
      "item": {
        "id": "<queued id>", "person": "<person id>", "follow": "<follow id>",
        "plugin": "<source id>", "key": "https://www.instagram.com/p/ABC/",
        "found": 1765086400000, "name": "A caption", "thumbnail": {"url": "https://…"},
        "date": 1765000000000,
        "content": {"type": "requests", "requests": [{"url": "…"}]},
        "importing": false
      }
    }]
  }
}
```

- `added`: a check queued it. `updated`: its import started (`importing`), or failed
  (`lastError`, it stays queued). `deleted`: imported or dismissed, or its person was
  deleted.
- An import meeting a blocker (an anti-bot check, a sign-in) waits on it ("Blockers"
  below): it stays queued, `updated` with `lastError` saying what it waits for
  (`Waiting for an anti-bot check on a.example`), and is imported again by the server
  once the blocker is solved. The requests of a post added before the blocker leave
  its `content` (of a post of several files, the files added), only the rest is imported
  again. Dismissing the blocker fails it (`lastError`
  `Dismissed: ...`).
- `content` is what importing adds: `requests` (a post, added as the person's lookup
  add does, tagged with them) or `metadata` (`result`, a book, movie or show found by
  a metadata source, created with its people, series and tags).
- `thumbnail` is a request on the plugin's site, which may expire: a client loads its
  `url`, or, when it carries a `referer`, `cookies` or `headers`, shows it through
  `GET /libraries/{id}/plugins/requests/thumbnail?request={JSON}` (`docs/PLUGINS.md`,
  "Thumbnails").

### Preparing a media (request processing)

`request_processing` events follow the adds a plugin runs (`request_add`, the status
`requireAdd`): `added` when one starts, `updated` when its `status` or `progress`
changes (checked every 30 seconds), `deleted` once done.

An add started with a `mediaRef` is **Prepare** for a virtual library's media
(`docs/MEDIA_FILES.md`, "Virtual libraries: readiness"): while it runs, the media's
readiness and reads answer `preparing` with this processing. When it finishes, nothing
is downloaded: the processing is `deleted`, and the media reads now (ask its readiness
again, or play it). An add without `mediaRef` downloads the finished request into the
library, then is `deleted`.

### Downloading requests into a library

`POST /libraries/{libraryId}/medias/download` (an `RsGroupDownload`), and the adds of
a file found online (`POST .../movies/{id}/search`,
`POST .../series/{id}/seasons/{season}/episodes/{number}/search`,
`POST .../people/{id}/search`, an `RsRequest`), run
each download in a task of its own: a caller that stops waiting (a closed connection, a
proxy's time limit) never stops it. With `?spawn=true` they answer at once:
`{"downloading": true, "medias": [...]}`. Without, they answer once done, with what they
added.

The server gives each media a download makes its id when it accepts the download
(`RsRequest.mediaId`; a client's is replaced), and creates the media under it. `medias`
lists those ids in the requests' order. An album (`group: true`) is one media, with its
first request's id, except in a virtual library, which stores each request as a media of
its own.

Either way each request's download is followed by `upload_progress` events carrying its
`uploadId` (set one on the request to recognize it; else the media's id) and `media`, the
id given up front. A file downloaded sends its progress, then `Finished`, or `Duplicate`
(whose `media` names the media already in the library), or `Failed` with its message;
that end is its last event. A
virtual library stores the link without downloading: its only event is its end, `Finished`
or `Failed`. A request of several files with none chosen
downloads nothing: its event is `{"needFileSelection": request}`, the request's `files`
and what names it (`filename`, `title`). Every reader of the library gets it, so its link,
headers, cookies and body stay on the server: the client sends its own request again with
`selectedFile` set. A spawned download answers
nothing else, so a client follows these events. An album (`group: true`) is
followed as one download: its events carry the `uploadId` and `media` of its first
request, `Failed` when it could not be saved or none of its files could be read (a file
missing among others is only logged).

A request meeting a blocker (an anti-bot check on its site, a sign-in for its plugin,
"Blockers" below) is not failed: it waits on the blocker and the server downloads it
again, under the same `uploadId` and media id, once the blocker is solved. Its event is
`Failed` with a message saying what it waits for (`Waiting for an anti-bot check on
a.example`, `Waiting for a sign-in for the plugin <id>`), the event having no other way
to say it, sent only once it waits: a request whose blocker was closed since it started
sends none, its download again (solved) or its `Failed` (`Dismissed: ...`) tells; a download answering at once answers 409 (a check, as a request waiting for
the user, `docs/PLUGINS.md`). An album waits as a whole, told once: nothing of it
is saved (its partial file is removed). A link added to a virtual library waits the
same way, nothing stored. It runs again as the user who asked, looked up again (a user
deleted or no longer allowed to add to the library, or an upload key removed or
expired, gets `Failed` instead); a download by a share token, a guest or an anonymous
user doesn't wait. Dismissing the blocker sends the usual `Failed` (`Dismissed: ...`).

### Blockers

What only a person can do before some server work can go on (`docs/PLUGINS.md`,
"Blockers"): pass an anti-bot check on a domain (`verify`), or sign in for a plugin
(`signIn`). `GET /blockers` lists the open ones (admins only). Each change sends a
`blockers` event, to admins only:

```json
{
  "blockers": {
    "blockers": [{
      "action": "added",
      "blocker": {
        "id": "<blocker id>",
        "need": {"type": "verify", "domain": "a.example", "url": "https://www.a.example/check"},
        "opened": 1765086400000,
        "waiting": [{"kind": "queueImport", "library": "<library id>", "name": "A post"}]
      }
    }]
  }
}
```

- `added`: work met it for the first time. `updated`: work joined it (the same work
  twice is listed once). `deleted`: it was solved (a session stored for the domain or a
  parent of it, the credential changed, a credential given to the plugin, a session
  stored for a domain the plugin declares) and its work
  restarted, or an admin dismissed it (`DELETE /blockers/:id`) and its work failed.
- Work that met a blocker closed since it started (a stale signal, `docs/PLUGINS.md`
  "Blockers") opens nothing and sends no event: it runs again at once when the blocker
  was solved, and fails at once when it was dismissed.
- A `signIn` need is `{"type": "signIn", "plugin": "<plugin id>", "credential":
  "<credential id>", "reason": "<the site's message>"}`, without `credential` when the
  plugin has none. It is solved by changing the plugin's credential
  (`PATCH /credentials/:id`), by giving the plugin one (`PATCH /plugins/:id`), or by
  storing a site session (`PUT /sessions`) for a domain the plugin declares in its
  infos (`domains`), a parent or a subdomain of one: the session carries the sign-in to
  its `rs_http_request` calls, so a plugin without token signs in once in the app's
  browser. That last one also clears the refusal of the plugin's credential
  (`refused`, the libraries' `signIn` and their `library` event). Removing the session
  changes nothing: the plugin's next 401 opens its sign-in again.

How each kind of waiting work (`kind`) behaves:

| Kind | While it waits | Once solved | Dismissed |
|---|---|---|---|
| `download` | `upload_progress` `Failed` saying what it waits for (above) | downloaded again, same ids | `Failed` |
| `queueImport` | stays queued, `lastError` saying what it waits for | imported again | `lastError`, as a failed import |
| `autoImport` | the follow stays due, the rest of its items unseen | the follow is checked again | its check counts a failure (none when a check runs then or ran since) |
| `followCheck` | the follow stays due, not checked, no failure | checked again | its check counts a failure (none when a check runs then or ran since) |
| `personSearch` | the plugin's results are left out of the answer (what was kept answers) | nothing runs: the blocker's `deleted` tells a client to search again | nothing |

A read meeting a `verify` blocker (playing a source) answers 409 with a readiness
waiting for the check (`docs/MEDIA_FILES.md`); it opens the blocker but doesn't wait on
it: the player asks again.

## TypeScript Client Examples

### Basic Connection

```typescript
const eventSource = new EventSource('/sse', {
  // Include credentials if using cookies for auth
  withCredentials: true
});

// Or with token-based auth (depends on your auth setup)
// You may need to pass the token via query param or use fetch-event-source library
const eventSource = new EventSource('/sse?token=' + authToken);

eventSource.onopen = () => {
  console.log('SSE connection established');
};

eventSource.onerror = (error) => {
  console.error('SSE error:', error);
  // EventSource will automatically reconnect
};
```

### Type Definitions

```typescript
// Base action type for CRUD events
type ElementAction = 'Deleted' | 'Added' | 'Updated';

// Library events
interface LibraryMessage {
  action: ElementAction;
  library: ServerLibrary;
}

// In `library`: the plugins whose credential was refused. Sent again (`updated`)
// when the list changes; left out when empty.
interface LibrarySignIn {
  plugin: string; // plugin id
  name: string;
  since: number; // ms since epoch
}
// ServerLibrary.signIn?: LibrarySignIn[]
// ServerLibrary.toRestore?: true while the library waits for its backup: it may have no
// database yet. See docs/BACKUPS.md "Restore".
// ServerLibrary.keyring?: string, the keys of a library encrypted by its clients; sent
// again (`updated`) when they change. See docs/LIBRARIES.md "The keyring of a library".
// In such a library, Media.record?: string and Media.recordRevision?: number, see
// docs/MEDIA_FILES.md "Libraries with a keyring".

interface LibraryStatusMessage {
  message: string;
  library: string;
  progress?: number;
}

// Media events
interface MediasMessage {
  library: string;
  medias: MediaWithAction[];
}

interface MediaWithAction {
  action: ElementAction;
  // All Media fields are present at the top level (flattened), plus optional relations
  media: Media & { relations?: Relations };
}

interface Relations {
  people?: MediaItemReference[];
  peopleDetails?: (Person & { roles?: string[]; characters?: string[]; rank?: number; conf?: number })[];
  tags?: MediaItemReference[];
  tagsDetails?: Tag[];
  series?: FileEpisode[];
  seriesDetails?: Serie[];
  movies?: string[];
  moviesDetails?: Movie[];
  books?: string[];
  booksDetails?: Book[];
}

interface MediaItemReference {
  id: string;
  conf?: number;   // a score (2-100); left out for a person's choice
  model?: string;  // of a tag: the id prefix of the model whose score `conf` is
                   // (`wd-v3`, `ram-plus`, a model installed by hand's file name);
                   // left out for a person's choice or an import's
}

type RsProgressType =
  | 'download'
  | 'transfert'
  | 'analysing'
  | 'finished'
  | { duplicate: string }
  | { failed: string }
  | { needFileSelection: RsRequest };

interface RsProgress {
  id: string;
  total?: number;
  current?: number;
  filename?: string;
  type: RsProgressType;
}

interface UploadProgressMessage {
  library: string;
  progress: RsProgress;
  remainingSecondes?: number;
}

interface ConvertProgress {
  id: string;
  filename: string;
  convertedId?: string | null;
  done: boolean;
  percent: number;
  status: string; // queued | pending | downloading | processing | completed | failed | canceled
  // Seconds left of the current step (downloading, measuring or converting), once known:
  // told by the plugin, else estimated by the server from how fast `percent` moves.
  remainingSecondes?: number | null;
  request?: VideoConvertRequest | null;
  // True while the server measures the quality to keep for a request's `vmaf`, before
  // converting: status `processing`, `percent` how far the measure is (never going
  // back). Left out otherwise; the conversion's own events then start again from 0. A
  // plugin's job is measured too, before its plugin converts it: it is `queued` again until its plugin
  // takes it.
  measuring?: boolean;
  // On the last event (`done`), the percent of the source's size the conversion saved
  // (negative when larger): with `completed`, or with `canceled` when it saved less than
  // the request's `minGain` (the source kept, no new media). Left out otherwise.
  gain?: number;
}

interface ConvertMessage {
  library: string;
  progress: ConvertProgress;
}

// Content events
interface EpisodesMessage {
  library: string;
  episodes: EpisodeWithAction[];
}

interface SeriesMessage {
  library: string;
  series: SerieWithAction[];
}

interface SerieWithAction {
  action: ElementAction;
  // All Serie fields are present at the top level (flattened), plus optional relations.
  // Optional fields are omitted when empty, including:
  //   lang?: string;      original language (ISO 639-1, e.g. "en")
  //   original?: string;  original title
  //   overview?: string;
  serie: Serie & { relations?: Relations };
}

interface MoviesMessage {
  library: string;
  movies: MovieWithAction[];
}

interface BooksMessage {
  library: string;
  books: BookWithAction[];
}

interface PeopleMessage {
  library: string;
  people: PersonWithAction[];
}

interface TagMessage {
  library: string;
  tags: TagWithAction[];
}

// Backup events
interface Backup {
  id: string;
  name: string;
  source: string;
  plugin?: string;
  credentials?: string;
  library?: string;
  path: string;
  schedule?: string;
  filter?: MediaQuery;
  last?: number;
  password?: string;
  size: number;
  maxVersions: number;
  maxDatabaseVersions: number;
}

interface BackupWithStatus {
  backup: Backup;
  status?: BackupProcessStatus;
}

interface BackupMessage {
  backup: BackupWithStatus;
}

// A restore (docs/BACKUPS.md "Restore"). `GET /backups/restore` lists them.
interface RestoreStatus {
  library?: string; // none for a backup given by its place
  phase: 'listing' | 'database' | 'files' | 'restarting' | 'done' | 'stopped' | 'failed';
  current: number; // files read, or medias looked at, in this phase
  total: number;
  restored: number; // files written to the library
  missing: number; // medias whose file is nowhere
  failed: number; // files to try again
  failure?: 'wrongPassword' | 'nothingFound' | 'newerServer' | 'alreadyThere' | 'files' | 'other';
  error?: string;
}

interface BackupFileProgress {
  library?: string;
  file: string;
  progress: number;
}

// Media progress (user-specific)
interface MediaProgress {
  userRef: string;
  mediaRef: string;
  progress: number;
  modified: number;
}

interface MediasProgressMessage {
  library: string;
  progress: MediaProgress;
}

// Rating events (user-specific)
// Supports rating media, movies, series, episodes, and books.
// The `type` field indicates the entity type being rated.
// For episodes, `refId` uses the format "serieRef:season:number".
interface Rating {
  type: string;   // ElementType: "media", "movie", "serie", "episode", "book", "person"
  refId: string;  // Reference ID of the rated entity
  userRef: string;
  rating: number;
  modified: number;
}

interface MediasRatingMessage {
  library: string;
  rating: Rating;
}

// Watched events (user-specific). IDs include the media type and identity scheme.
interface Watched {
  type: string;  // MediaType: "movie", "episode", etc.
  id: string;    // e.g. "movie:imdb/tt1234567" or "episode:imdb/tt0108778/1/2"
  userRef?: string;
  date: number;  // Timestamp when content was watched
  modified: number;
}

// Unwatched events (user-specific)
// NOTE: Different structure from Watched because the delete API accepts multiple IDs.
interface Unwatched {
  type: string;     // MediaType: "movie", "episode", etc.
  ids: string[];    // History IDs marked as deleted
  userRef?: string;
  modified: number;
}

// View progress events (user-specific): the stored resume position of a title.
interface ViewProgress {
  type: string;     // MediaType: "movie", "episode", etc.
  id: string;       // Typed history ID, same format as Watched
  userRef: string;
  progress: number; // Resume position
  parent?: string;  // Series history ID for episodes, e.g. "series:imdb/tt0108778"
  modified: number; // When this user's position last changed (unix ms)
}

// Request processing events
interface RequestProcessingMessage {
  library: string;
  processings: RequestProcessingWithAction[];
}

interface RequestProcessingWithAction {
  action: ElementAction;
  processing: RsRequestProcessing;
}

interface RsRequestProcessing {
  id: string;           // Internal nanoid for this processing record
  processingId: string; // Plugin's processing ID
  pluginId: string;     // ID of the plugin handling this request
  progress: number;     // 0-100 progress percentage
  status: string;       // "pending", "processing", "paused", "finished", "error"
  error?: string;       // Error message if status is "error"
  eta?: number;         // UTC timestamp (ms) for estimated completion
  mediaRef?: string;    // The media being prepared (Prepare): finished, nothing is downloaded
  originalRequest?: RsRequest; // The original request that started this processing
  modified: number;     // Last modified timestamp
  added: number;        // Creation timestamp
}

// Background media embedding progress
interface EmbeddingProgressMessage {
  library: string;
  state: 'started' | 'running' | 'completed' | 'paused' | 'stopped' | 'interrupted' | 'failed';
  embedder: string;   // e.g. "embeddinggemma-2/q4/t140"
  processed: number;  // Medias tried so far in this pass
  embedded: number;   // Of which embedded; the others failed
  total: number;      // Medias the pass covers; follows uploads and deletions
}

// Background tagging progress, one pass per model and library
interface TaggingProgressMessage {
  library: string;
  model: string;      // Plugin path of the model, e.g. "tagger:wd-v3"
  state: 'started' | 'running' | 'completed' | 'stopped' | 'interrupted' | 'failed';
  processed: number;  // Medias tried so far in this pass
  tagged: number;     // Of which tagged; the others failed
  total: number;      // Medias the pass covers; follows uploads and deletions
}

// Wrapper type matching the SSE event structure
type SseEvent =
  | { Library: LibraryMessage }
  | { LibraryStatus: LibraryStatusMessage }
  | { Medias: MediasMessage }
  | { UploadProgress: UploadProgressMessage }
  | { ConvertProgress: ConvertMessage }
  | { Episodes: EpisodesMessage }
  | { Series: SeriesMessage }
  | { Movies: MoviesMessage }
  | { Books: BooksMessage }
  | { People: PeopleMessage }
  | { Tags: TagMessage }
  | { Backups: BackupMessage }
  | { BackupsFiles: BackupFileProgress }
  | { Restores: RestoreStatus }
  | { MediaProgress: MediasProgressMessage }
  | { MediaRating: MediasRatingMessage }
  | { Watched: Watched }
  | { Unwatched: Unwatched }   // Note: different structure than Watched
  | { viewProgress: ViewProgress }
  | { RequestProcessing: RequestProcessingMessage }
  | { embeddingProgress: EmbeddingProgressMessage }
  | { taggingProgress: TaggingProgressMessage }
  | { personFollows: PersonFollowsMessage }
  | { personQueue: PersonQueueMessage };
```

### Listening to Events

```typescript
// Listen to specific event types
eventSource.addEventListener('medias', (event) => {
  const data: SseEvent = JSON.parse(event.data);
  if ('Medias' in data) {
    const message = data.Medias;
    console.log(`Library ${message.library} medias updated:`, message.medias);

    message.medias.forEach(({ action, media }) => {
      switch (action) {
        case 'Added':
          console.log('New media:', media.id);
          break;
        case 'Updated':
          console.log('Updated media:', media.id);
          break;
        case 'Deleted':
          console.log('Deleted media:', media.id);
          break;
      }
    });
  }
});

eventSource.addEventListener('library-status', (event) => {
  const data: SseEvent = JSON.parse(event.data);
  if ('LibraryStatus' in data) {
    const { library, message, progress } = data.LibraryStatus;
    console.log(`Library ${library}: ${message} (${progress}%)`);
  }
});

eventSource.addEventListener('convert_progress', (event) => {
  const data: SseEvent = JSON.parse(event.data);
  if ('ConvertProgress' in data) {
    const { library, progress } = data.ConvertProgress;
    const eta = progress.remainingSecondes ? `, ~${progress.remainingSecondes}s remaining` : '';
    console.log(`Converting in ${library}: ${progress.filename} ${(progress.percent * 100).toFixed(2)}% - ${progress.status}${eta}`);
  }
});

eventSource.addEventListener('media_progress', (event) => {
  const data: SseEvent = JSON.parse(event.data);
  if ('MediaProgress' in data) {
    const { library, progress } = data.MediaProgress;
    console.log(`Progress update in ${library}: ${progress.mediaRef} at ${progress.progress}ms`);
  }
});

eventSource.addEventListener('watched', (event) => {
  const data: SseEvent = JSON.parse(event.data);
  if ('Watched' in data) {
    const watched = data.Watched;
    console.log(`Marked as watched: ${watched.type} ${watched.id} on ${new Date(watched.date)}`);
  }
});

eventSource.addEventListener('unwatched', (event) => {
  const data: SseEvent = JSON.parse(event.data);
  if ('Unwatched' in data) {
    const unwatched = data.Unwatched;
    // Unwatched events contain the history IDs marked as deleted
    console.log(`Unmarked as watched: ${unwatched.type} with IDs: ${unwatched.ids.join(', ')}`);
  }
});
```

### Library Filtering

```typescript
// Only receive events for specific libraries
const libraries = ['photo-library', 'video-library'];
const eventSource = new EventSource(`/sse?libraries=${libraries.join(',')}`);

eventSource.addEventListener('medias', (event) => {
  // Will only receive medias events for the specified libraries
  const data: SseEvent = JSON.parse(event.data);
  // ...
});
```

### Reconnection Handling

```typescript
class SseClient {
  private eventSource: EventSource | null = null;
  private reconnectAttempts = 0;
  private maxReconnectAttempts = 5;
  private baseDelay = 1000;

  connect(url: string) {
    this.eventSource = new EventSource(url);

    this.eventSource.onopen = () => {
      console.log('Connected');
      this.reconnectAttempts = 0;
    };

    this.eventSource.onerror = (error) => {
      console.error('Connection error:', error);

      // EventSource auto-reconnects, but you can add custom logic
      if (this.eventSource?.readyState === EventSource.CLOSED) {
        this.handleReconnect(url);
      }
    };

    // Add your event listeners
    this.setupEventListeners();
  }

  private handleReconnect(url: string) {
    if (this.reconnectAttempts >= this.maxReconnectAttempts) {
      console.error('Max reconnection attempts reached');
      return;
    }

    const delay = this.baseDelay * Math.pow(2, this.reconnectAttempts);
    this.reconnectAttempts++;

    console.log(`Reconnecting in ${delay}ms (attempt ${this.reconnectAttempts})`);
    setTimeout(() => this.connect(url), delay);
  }

  private setupEventListeners() {
    if (!this.eventSource) return;

    const events = [
      'library', 'library-status', 'medias', 'upload_progress',
      'convert_progress', 'episodes', 'series', 'movies', 'books',
      'people', 'tags', 'backups', 'backups-files', 'media_progress',
      'media_rating', 'watched', 'unwatched', 'view_progress',
      'request_processing', 'embedding_progress', 'tagging_progress',
      'person_follows', 'person_queue'
    ];

    events.forEach(eventName => {
      this.eventSource!.addEventListener(eventName, (event) => {
        this.handleEvent(eventName, JSON.parse(event.data));
      });
    });
  }

  private handleEvent(eventName: string, data: SseEvent) {
    // Dispatch to your application's event handlers
    console.log(`Received ${eventName}:`, data);
  }

  disconnect() {
    this.eventSource?.close();
    this.eventSource = null;
  }
}

// Usage
const client = new SseClient();
client.connect('/sse');
```

### React Hook Example

```typescript
import { useEffect, useState, useCallback } from 'react';

interface UseSseOptions {
  libraries?: string[];
  onEvent?: (eventName: string, data: SseEvent) => void;
}

function useSse(options: UseSseOptions = {}) {
  const [isConnected, setIsConnected] = useState(false);
  const [error, setError] = useState<Event | null>(null);

  useEffect(() => {
    const params = new URLSearchParams();
    if (options.libraries?.length) {
      params.set('libraries', options.libraries.join(','));
    }

    const url = `/sse${params.toString() ? '?' + params.toString() : ''}`;
    const eventSource = new EventSource(url);

    eventSource.onopen = () => {
      setIsConnected(true);
      setError(null);
    };

    eventSource.onerror = (err) => {
      setError(err);
      if (eventSource.readyState === EventSource.CLOSED) {
        setIsConnected(false);
      }
    };

    // Subscribe to all event types
    const eventTypes = [
      'library', 'library-status', 'medias', 'upload_progress',
      'convert_progress', 'episodes', 'series', 'movies', 'books',
      'people', 'tags', 'backups', 'backups-files', 'media_progress',
      'media_rating', 'watched', 'unwatched', 'view_progress',
      'request_processing', 'embedding_progress', 'tagging_progress',
      'person_follows', 'person_queue'
    ];

    eventTypes.forEach(eventName => {
      eventSource.addEventListener(eventName, (event) => {
        const data = JSON.parse(event.data);
        options.onEvent?.(eventName, data);
      });
    });

    return () => {
      eventSource.close();
    };
  }, [options.libraries?.join(',')]);

  return { isConnected, error };
}

// Usage in a component
function MediaLibrary({ libraryId }: { libraryId: string }) {
  const [medias, setMedias] = useState<Media[]>([]);

  const handleEvent = useCallback((eventName: string, data: SseEvent) => {
    if (eventName === 'medias' && 'Medias' in data) {
      const { medias: updates } = data.Medias;
      setMedias(current => {
        // Apply updates to current state
        const updated = [...current];
        updates.forEach(({ action, media }) => {
          const index = updated.findIndex(m => m.id === media.id);
          if (action === 'Added' && index === -1) {
            updated.push(media);
          } else if (action === 'Updated' && index !== -1) {
            updated[index] = media;
          } else if (action === 'Deleted' && index !== -1) {
            updated.splice(index, 1);
          }
        });
        return updated;
      });
    }
  }, []);

  const { isConnected } = useSse({
    libraries: [libraryId],
    onEvent: handleEvent
  });

  return (
    <div>
      <span>Status: {isConnected ? 'Connected' : 'Disconnected'}</span>
      {/* Render medias */}
    </div>
  );
}
```

## Search Stream Endpoints

Search endpoints support SSE streaming so clients receive results progressively as each provider responds, instead of waiting for all providers to finish.

### Endpoints

| Endpoint | Query Parameters | Description |
|----------|-----------------|-------------|
| `GET /libraries/:libraryId/series/searchstream` | `name`, `ids`, `filters`, `source`, `pageKey` (optional) | Stream series search results |
| `GET /libraries/:libraryId/movies/searchstream` | `name`, `ids`, `filters`, `source`, `pageKey` (optional) | Stream movie search results |
| `GET /libraries/:libraryId/books/searchstream` | `name`, `author`, `isbn13`, `filters` (at least one search field required); `source`, `pageKey` (optional) | Stream book search results; supplied fields are passed to plugins together |
| `GET /libraries/:libraryId/people/searchstream` | `name` (required), `ids`, `source`, `pageKey` (optional) | Stream people search results |

`filters` is a URL-encoded JSON object containing optional `people`, `series`,
and `tags` arrays. People accept `name`, `ids`, and `role`; omitting `role`
requests a broad match across any role. Series and tags accept `name` and
`ids`, so plugins can use provider-specific external identifiers when they are
available. For example:

```json
{
  "people": [{ "name": "Ursula K. Le Guin" }],
  "series": [{ "name": "Hainish Cycle" }],
  "tags": [{ "ids": { "openlib-tag": "science_fiction" } }]
}
```

The same `filters` parameter is available on the corresponding non-streaming
search endpoints. Filters are forwarded to every selected plugin; provider
support depends on the metadata exposed by that source.

### How It Works

Each SSE event has event type `results` and contains one metadata plugin's
result page. `sourceId` is the value to send as `source` when requesting that
plugin's next page. If `nextPageKey` is present, send it back as `pageKey`.

### Event Format

Each `results` event contains one provider's results:

```json
{
  "sourceId": "tmdb.wasm",
  "sourceName": "TMDB",
  "results": [{"metadata": {"serie": { ... }}}],
  "nextPageKey": "2"
}
```

Then a second event for the next provider:

```json
{
  "sourceId": "anilist.wasm",
  "sourceName": "Anilist",
  "results": [{"metadata": {"serie": { ... }}}]
}
```

The `metadata` field is a tagged enum with one of: `serie`, `movie`, `book`, `episode`, `person`, `media`.

### TypeScript Example

```typescript
const params = new URLSearchParams({ name: 'one piece' });
const eventSource = new EventSource(
  `/libraries/${libraryId}/series/searchstream?${params}`
);

// Accumulate results and pagination cursors by provider.
const resultsByProvider: Record<string, SearchResult[]> = {};
const nextPageByProvider: Record<string, string> = {};

eventSource.addEventListener('results', (event) => {
  const data = JSON.parse(event.data);
  resultsByProvider[data.sourceId] = data.results;
  if (data.nextPageKey) {
    nextPageByProvider[data.sourceId] = data.nextPageKey;
  }
  renderResults(resultsByProvider);
});

eventSource.onerror = () => {
  // Stream finished or errored — close the connection
  eventSource.close();
};
```

To load another page, open a new request for only that provider:

```typescript
const nextParams = new URLSearchParams({
  name: 'one piece',
  source: 'tmdb.wasm',
  pageKey: nextPageByProvider['tmdb.wasm']
});
const nextPage = new EventSource(
  `/libraries/${libraryId}/series/searchstream?${nextParams}`
);
```

Page keys are opaque and provider-specific. A provider that omits
`nextPageKey` has no advertised next page.

### Non-Streaming Alternative

The same search is available as a regular JSON endpoint that returns all providers at once:

| Endpoint | Description |
|----------|-------------|
| `GET /libraries/:libraryId/series/search` | Returns all results grouped by provider |
| `GET /libraries/:libraryId/movies/search` | Returns all results grouped by provider |
| `GET /libraries/:libraryId/books/search` | Returns all results grouped by provider |
| `GET /libraries/:libraryId/people/search` | Returns all results grouped by provider |

Response format (an array with one entry per provider):

```json
[
  {
    "sourceId": "tmdb.wasm",
    "sourceName": "TMDB",
    "results": [{"metadata": {"movie": { ... }}}],
    "nextPageKey": "2"
  }
]
```

## Keepalive

The server sends a keepalive ping every 30 seconds to prevent connection timeouts. The ping is sent as a comment (`:ping`) which is ignored by the EventSource API.

## Error Handling

When a client falls behind and misses events (lag), the server will skip the missed events and continue with new ones. Consider implementing periodic full-sync if you need guaranteed delivery of all events.

## Watched/Unwatched Events

### Understanding the ID Format

History IDs include the media type so IDs from different domains cannot collide.

| Content | Format | Example |
|---------|--------|---------|
| Movie with IMDb ID | `movie:imdb/<imdbId>` | `movie:imdb/tt1234567` |
| Movie without IMDb ID | `movie:redseat/<movieId>` | `movie:redseat/abc123` |
| Series progress parent | `series:imdb/<seriesImdbId>` | `series:imdb/tt0108778` |
| Episode | `episode:imdb/<seriesImdbId>/<season>/<episode>` | `episode:imdb/tt0108778/1/2` |
| Episode fallback | `episode:redseat/<seriesId>/<season>/<episode>` | `episode:redseat/series123/1/2` |
| Book with ISBN-13 | `book:isbn13/<isbn13>` | `book:isbn13/9783161484100` |
| Book provider fallback | `book:<provider>/<providerId>` | `book:oleid/OL123M` |
| Series-backed installment | `book:<provider>/<providerId>\|volume:<volume>\|chapter:<chapter>` | `book:olwid/OL123W\|volume:2\|chapter:2.5` |
| Book local fallback | `book:redseat/<bookId>` | `book:redseat/book123` |

Episode IDs use the series IMDb ID and numeric season/episode tuple so watched state follows the same show across libraries. Series without an IMDb ID temporarily use the RedSeat fallback; if IMDb metadata is added later, the server migrates watched state and progress immediately.

Book IDs prefer ISBN-13, Open Library edition, Google Books volume, ASIN, Open Library work, another stable provider ID, and finally the RedSeat-local ID. Series-level providers include the volume/chapter tuple as ID details so separate installments do not share watched state. The watched row remains in per-user global history; library book rows do not store it. Book list and detail responses expose `watched` only as a request-user-specific projection hydrated from matching history aliases. When metadata enrichment changes the preferred ID, the server rewrites existing watched rows to the new ID without changing their per-user timestamps.

### REST API Endpoints

#### Mark as Watched

**Movies**: `POST /libraries/:libraryId/movies/:id/watched`
```json
{ "date": 1705766400000 }
```

**Episodes**: `POST /libraries/:libraryId/series/:serieId/seasons/:season/episodes/:number/watched`
```json
{ "date": 1705766400000 }
```

**Books**: `POST /libraries/:libraryId/books/:id/watched`
```json
{ "date": 1705766400000 }
```

**Direct History**: `POST /users/me/history`
```json
{
  "type": "movie",
  "id": "movie:imdb/tt1234567",
  "date": 1705766400000
}
```

For compatibility, raw movie and book provider IDs such as `imdb:tt1234567` and `isbn13:9783161484100` are normalized to their typed forms. Other media should send the typed history ID returned by the history API or SSE event.

#### Unmark as Watched (Remove from History)

**Movies**: `DELETE /libraries/:libraryId/movies/:id/watched`

**Episodes**: `DELETE /libraries/:libraryId/series/:serieId/seasons/:season/episodes/:number/watched`

**Books**: `DELETE /libraries/:libraryId/books/:id/watched`

**Direct History**: `DELETE /users/me/history`
```json
{
  "type": "movie",
  "ids": ["movie:imdb/tt1234567"]
}
```

The delete endpoint accepts an array so clients can delete more than one known history ID in one request.

### Example: Handling Watch State Changes

```typescript
// Track local watch state
const watchedItems = new Map<string, boolean>();

eventSource.addEventListener('watched', (event) => {
  const data = JSON.parse(event.data);
  if ('Watched' in data) {
    const { type, id, date } = data.Watched;
    console.log(`Marked as watched: ${type} ${id} on ${new Date(date)}`);
    watchedItems.set(id, true);
    // Update UI to show as watched
  }
});

eventSource.addEventListener('unwatched', (event) => {
  const data = JSON.parse(event.data);
  if ('Unwatched' in data) {
    const { type, ids } = data.Unwatched;
    console.log(`Unmarked as watched: ${type} with IDs: ${ids.join(', ')}`);
    // Remove all matching IDs from watched state
    ids.forEach(id => watchedItems.delete(id));
    // Update UI to show as unwatched
  }
});
```

### Matching SSE Events to Local Content

Match SSE events against the same typed history ID used by the REST API:

```typescript
interface LocalMovie {
  id: string;        // Local database ID
  imdb?: string;     // "tt1234567"
}

function isMatchingWatchedEvent(movie: LocalMovie, eventId: string): boolean {
  const historyId = movie.imdb
    ? `movie:imdb/${movie.imdb}`
    : `movie:redseat/${movie.id}`;
  return eventId === historyId;
}

// For Unwatched events (array of IDs)
function isMatchingUnwatchedEvent(movie: LocalMovie, eventIds: string[]): boolean {
  return eventIds.some(eventId => isMatchingWatchedEvent(movie, eventId));
}
```

## View Progress Events

Saving a resume position broadcasts a `view_progress` event with the stored
row, so a movie or episode resumed on one device updates the others without a
full sync. `media_progress` covers the position inside a media file;
`view_progress` covers the position of a title, keyed by its typed history ID.

The event is emitted by:

**Movies**: `POST /libraries/:libraryId/movies/:id/progress`
```json
{ "progress": 1200000 }
```

**Episodes**: `POST /libraries/:libraryId/series/:serieId/seasons/:season/episodes/:number/progress`
```json
{ "progress": 1200000 }
```

**Direct History**: `POST /users/me/history/progress`
```json
{
  "type": "movie",
  "id": "movie:imdb/tt1234567",
  "progress": 1200000
}
```

Payload (the wrapper key is `viewProgress`):

```json
{
  "viewProgress": {
    "type": "movie",
    "id": "movie:imdb/tt1234567",
    "userRef": "user-a",
    "progress": 1200000,
    "modified": 1725000000456
  }
}
```

- The event is sent only to the user named by `userRef`. When a library merges
  progress between users, each merged user gets their own event with their own
  row.
- `modified` is per user and is the time the position was last saved. A history
  ID rewrite keeps it; when a rewrite merges two rows, the kept position keeps
  its own time. Movies expose the same value as `progressModified`.
- Marking a title as watched deletes its resume position. When a position was
  removed, the server sends a `view_progress` event with `progress: 0` (and the
  time it was marked watched as `modified`) alongside the `watched` event:
  treat `progress: 0` as "no resume position".

```typescript
eventSource.addEventListener('view_progress', (event) => {
  const { viewProgress } = JSON.parse(event.data);
  console.log(`Resume ${viewProgress.type} ${viewProgress.id} at ${viewProgress.progress}`);
});
```

## Offline Sync for Watch History

Unwatching content permanently deletes its history row. The server does not retain deletion tombstones.

### Client Sync Flow

```typescript
// Replace local watched state with a complete server snapshot.
async function syncHistory() {
  const response = await fetch('/users/me/history');
  const items: Watched[] = await response.json();
  replaceLocalWatched(items);
}
```

Connected clients can apply live `watched` and `unwatched` SSE events. After being offline, clients must perform this full reload because incremental history queries cannot report deletions.

### API Query Parameters

| Parameter | Type | Description |
|-----------|------|-------------|
| `after` | number | Only return watched items modified after this timestamp (milliseconds). This does not report deletions. |
| `types` | string[] | Filter by content types (e.g., `movie`, `episode`) |

### Tag parent changes

`PATCH /libraries/:libraryid/tags/:id` accepts `{"parent":""}` to move
an existing tag to root. Omitting `parent` (or sending `null`, as in the
existing optional-field contract) leaves its parent unchanged. A nonempty
parent ID moves the tag beneath that tag. The `tags` update event includes
the moved tag and descendants whose paths changed, including moves to root.
Descendants are identified through parent IDs; same-named siblings and their
children are excluded even when their display paths match the moved subtree.

### People imported during movie/show refresh

Movie and show refreshes consume plugin `relations.people_details`. The server
first matches library people by external ID and saves newly supplied IDs without
replacing profile metadata; only unmatched people require a
plugin person lookup and a second ID match. New people emit `people` / `Added`;
existing people receiving missing external IDs emit `people` / `Updated` without
replacing their profile metadata. Failed or unmatched detail lookups are skipped.

New movie/show people relationships strictly advance the parent’s `modified` timestamp and
emit the existing `movies` or `series` event with an `Updated` action, including
when the metadata itself did not change. Clients can reload the relationship via
`GET /libraries/:libraryId/movies/:id/people` or
`GET /libraries/:libraryId/series/:id/people` (arrays of `Person`). Refresh adds
relationships idempotently and preserves existing links when credits are omitted
or a lookup fails; it does not remove people or relationships.

### Medias tagged with the people of their account

A media's origin names the account that posted it (`docs/MEDIA_FILES.md` "The account a
media comes from"). When a person gets an account (created with links, `socials` or
`addSocials` changed, a plain link read as an account), the server tags the medias that
account already posted with them, in the background: the person's own `people` event
comes first, then `medias` / `Updated` events with the medias that were tagged, up to
100 medias each (none when there were none). The same happens once for every library after the upgrade that
brought it, once the server has loaded its plugins and gallery-dl's sites.

### People merged

`POST /libraries/:libraryId/people/merge` moves a person's faces, medias and credits to
another person, then deletes them (`people` / `Deleted`). The medias they were on then
come in `medias` / `Updated` events, up to 100 medias each, now naming the person merged
into. Their `modified` moved forward too, so a client that missed the events gets them
by syncing on modified dates.

The person merged into gets the tags of the other: a `people` / `Updated` event with
them, when it changes their tags.

### Tags of people

A change of a person's tags (`addTags`, `removeTags`) sends their `people` / `Updated`
event, with `tags` (tag ids, left out when none), and no `medias` event: the medias are
found through the person (`docs/MEDIA_FILES.md` "Tags of people"). A client showing
medias filtered by a tag reads them again on a `people` event. A tag merge sends
`people` / `Updated` events with the people who had the merged tag, up to 100 each,
before those of the medias. A tag deleted sends only its `tags` / `Deleted` event, as for
the medias: clients take it off people themselves; the `modified` of those people moved
forward too.

### Photo positions repaired

Once per library after the upgrade to library database version 76, a background pass
reads again the position of photos whose hemisphere was lost (`docs/MAP.md` "Positions
of photos read before"). Only the medias it corrects come in `medias` / `Updated`
events, up to 100 medias each, sent every 200 photos checked; none when nothing changed
(most photos are right already). Their `modified` moved forward, so a client that missed
the events gets them by syncing on modified dates.


### Person types and plugin metadata refresh

Person payloads retain a string `type`: canonical values include `Actor`,
`Director`, `Writer`, `Producer`, `Creator`, `Author`, `Family`, `Friends`,
and `Singer`. Custom strings are preserved exactly; plugins map their own
department/job names to canonical values. Existing database values remain valid.

`GET /libraries/:libraryId/people/:id/refresh` refreshes a person's metadata
through plugins and emits the existing `people` / `Updated` payload. As with
person edits, this requires library Admin access. Results must share a known
external ID with the person; an unmatched lookup leaves the profile unchanged.
People search and streaming search use plugins without a built-in Trakt fallback.

Merging people preserves movie/show relationships, including shared credits,
and advances affected parents' `modified` timestamps for incremental sync.

Movie/show metadata and relationship timestamp updates are monotonic per entity,
including changes within the same millisecond, so strict `modified > after` sync
can detect a relationship change after observing the preceding metadata update.

### Relationship roles

Movie/show/book person links store nullable JSON role lists separately from the
person's general `type`. Their people endpoints return the existing flattened
person fields plus optional `roles: ["Actor", "Director"]`. Missing roles mean
unknown; empty lists explicitly clear roles. Canonical and custom strings use
PersonType; role lists are deduplicated and order does not signify priority.

Plugin `relations.peopleDetails[]` carries optional `roles` on each person object. Neither summary
nor full-profile `type` is used as a substitute for explicit relationship roles.
Legacy plugins without credit roles leave them unchanged/unknown; omitted fields
preserve stored roles. Refresh combines multiple
credits resolving to the same person before saving.

Migration 057 leaves old links unknown. Refresh movies/shows normally to backfill.
For books, `GET /libraries/:libraryId/books/:id/people/refresh` (Write) fetches
matching book metadata and reuses saved people by ID; it never fabricates roles
from their profiles. `GET /libraries/:libraryId/books/:id/people` requires Read.
An unmatched book lookup leaves links unchanged. Book creation stores roles from
supplied relations for resolved people.

Role-only changes advance the parent timestamp and normal refresh flows emit the
existing movies/series/books Updated event. Consumers should reload the parent's
people list. Merges union roles across shared links and preserve unknown values.
The people_ref index narrows person-specific JSON role queries to their credits.

Character names are stored independently in nullable `characters` JSON arrays.
Plugin `relations.peopleDetails[]` carries optional `characters` alongside `roles`. Missing
names preserve stored values; empty arrays clear names; merges union both lists.
People endpoints expose `characters` alongside `roles`, without modifying
the general profile. Existing links acquire names on refresh when the plugin
supplies them.

Movie, show, and book list endpoints accept optional `person` (local person ID)
and `role` (exact canonical/custom string) query parameters. Combined filters
match both on the same relationship. For example:
`GET /libraries/:libraryId/movies?person=:nolanId&role=Director`.
Filtering by person uses the mapping index before checking the small JSON lists;
role-only searches may scan more relationship rows.

### Title relation snapshots

Movie (including `/movies/upcoming` and `/movies/ondeck`), series, and book list
responses include one `relations.peopleDetails` array on each flattened title.
Movie responses also include title-level `tags` and `series`; series responses
include title-level `tags` and intentionally omit `series`; book responses include
`tags` and `series`. Single-item, create, and patch responses use the same shape.
These are dedicated title mappings and are independent of media relations.
The `movies`, `series`, and `books` live events include the same field inside
`movies[].movie.relations`, `series[].serie.relations`, and `books[].book.relations`.
Each entry contains the local person profile and optional relationship `roles`,
`characters`, `rank`, and stored match confidence (`conf`). One joined query
loads the credits for the complete page/event batch.

```json
{"peopleDetails":[{"id":"person-id","name":"Actor","modified":0,"added":0,"posterv":0,"generated":false,"roles":["Actor"],"characters":["Ken"],"rank":0}]}
```

A supplied `peopleDetails` array replaces the cached title credits; `[]` clears
all credits. A missing array means unchanged, including events whose credit
hydration failed (logged by the server). Nullable fields stay omitted inside a
credit object; explicit empty role/name lists remain empty. Credit insertion,
updates, and deletion advance the parent title timestamp, including removing its
last credit. Generic `people` references keep their media-linking behavior.
Migration 061 adds the dedicated movie-tag, movie-series, and series-tag mappings.

### Optional credit rank and plugin format

Movie/show/book people endpoints return the same flat credit objects. Ranks are
optional unsigned 32-bit integers scoped to the title/person relationship. Lower
values come first; zero is first. Movie/show credits list cast before crew, with
ranked credits before unranked credits in each group and name/ID as tie breakers.
A rank can prioritize a credit without role data. Book credits use rank then
name/ID without cast grouping.

Plugin results must carry credit metadata on `relations.peopleDetails[]` objects.
The server resolves each object to a local person once and saves its roles,
characters, and rank together. Missing fields preserve stored values. Duplicate
summaries combine role/name lists and keep the lowest known rank.

The map-based credit fields (`peopleRoles`, `peopleCharacters`, `peopleRanks`)
and their fallback adapter are removed. This is a coordinated format change:
update credit-producing plugins and the server together. Existing libraries gain
nullable ranks through migration 58; refresh metadata to populate TMDB ranks.
No new event names are introduced.
