# Wasm plugins

Plugins are Extism wasm modules in the server's `plugins` folder, loaded by
`src/plugins/mod.rs` (`build_plugin`).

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
  for a metadata plugin too, and 404 as finding nothing.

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

A private request (`FinalPrivate`) sent to `POST .../plugins/requests/process/stream`
that no request plugin takes stays private: the server streams it with its headers,
cookies and referer. Only a public one answers with a redirect to its URL, which a
host that wants a referer would refuse.

A queued post's thumbnail is its group's, else the first of its requests'; a title's,
its poster (`docs/SSE.md`, "People import queue"). A media added from a request gets its
group's thumbnail, loaded with the headers it carries.

## Provider plugins

`src/plugins/provider.rs` calls the provider exports (`download_request`, `upload_request`,
`upload_response`, `remove_file`, `file_info`, optional `storage_info`). Each call gets the
plugin's settings as `plugin_settings` and the library's or backup's credential.

A provider answers **404** when the file is not on the storage: the server turns it into
`SourcesError::NotFound` (an HTTP 404 for clients; "already gone" when removing). Any
other code comes back as a plugin error with the plugin's message, and a timeout as 504.
