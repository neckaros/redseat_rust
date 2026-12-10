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

## Provider plugins

`src/plugins/provider.rs` calls the provider exports (`download_request`, `upload_request`,
`upload_response`, `remove_file`, `file_info`, optional `storage_info`). Each call gets the
plugin's settings as `plugin_settings` and the library's or backup's credential.

A provider answers **404** when the file is not on the storage: the server turns it into
`SourcesError::NotFound` (an HTTP 404 for clients; "already gone" when removing). Any
other code comes back as a plugin error with the plugin's message, and a timeout as 504.
