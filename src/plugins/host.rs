//! Host functions the server offers to wasm plugins. See `docs/PLUGINS.md`.

use std::{sync::Arc, time::Duration};

use extism::{Function, PTR, UserData, convert::Json, host_fn};
use serde::Deserialize;

use crate::tools::cache::MemoryCache;

/// Server cache budget shared by all plugins.
const PLUGIN_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
const PLUGIN_CACHE_MAX_VALUE_BYTES: usize = 1024 * 1024;
const PLUGIN_CACHE_MAX_TTL: Duration = Duration::from_secs(24 * 60 * 60);

pub fn plugin_cache() -> MemoryCache {
    MemoryCache::new(
        PLUGIN_CACHE_MAX_BYTES,
        PLUGIN_CACHE_MAX_VALUE_BYTES,
        PLUGIN_CACHE_MAX_TTL,
    )
}

/// What a plugin's host functions can reach. Cache keys are scoped to the plugin, so plugins
/// never see each other's entries.
pub struct PluginHostContext {
    cache: Arc<MemoryCache>,
    scope: String,
}

/// Argument of `rs_cache_set`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginCacheSet {
    pub key: String,
    pub value: String,
    pub ttl_seconds: u64,
}

fn context(
    user_data: &UserData<PluginHostContext>,
) -> Result<(Arc<MemoryCache>, String), extism::Error> {
    let context = user_data.get()?;
    let context = context
        .lock()
        .map_err(|_| extism::Error::msg("plugin host context unavailable"))?;
    Ok((context.cache.clone(), context.scope.clone()))
}

host_fn!(rs_cache_get(user_data: PluginHostContext; key: String) -> Json<Option<String>> {
    let (cache, scope) = context(&user_data)?;
    Ok(Json(cache.get(&scoped_key(&scope, &key))))
});

host_fn!(rs_cache_set(user_data: PluginHostContext; entry: Json<PluginCacheSet>) {
    let (cache, scope) = context(&user_data)?;
    let Json(entry) = entry;
    // A value the cache refuses (too large, no time to live) is simply not cached.
    cache.set(scoped_key(&scope, &entry.key), entry.value, Duration::from_secs(entry.ttl_seconds));
    Ok(())
});

host_fn!(rs_cache_remove(user_data: PluginHostContext; key: String) {
    let (cache, scope) = context(&user_data)?;
    cache.remove(&scoped_key(&scope, &key));
    Ok(())
});

fn scoped_key(scope: &str, key: &str) -> String {
    format!("plugin:{scope}:{key}")
}

/// Host functions for the plugin loaded from `scope` (its file name).
pub fn plugin_host_functions(cache: Arc<MemoryCache>, scope: &str) -> Vec<Function> {
    let user_data = UserData::new(PluginHostContext {
        cache,
        scope: scope.to_string(),
    });
    vec![
        Function::new(
            "rs_cache_get",
            [PTR],
            [PTR],
            user_data.clone(),
            rs_cache_get,
        ),
        Function::new("rs_cache_set", [PTR], [], user_data.clone(), rs_cache_set),
        Function::new("rs_cache_remove", [PTR], [], user_data, rs_cache_remove),
    ]
}
