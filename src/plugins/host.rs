//! Host functions the server offers to wasm plugins. See `docs/PLUGINS.md`.

use std::{sync::Arc, time::Duration};

use extism::{Function, PTR, UserData, convert::Json, host_fn};
use serde::Deserialize;

use crate::{
    domain::blocker::SiteSession, model::site_sessions::SiteSessions, tools::cache::MemoryCache,
};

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
/// never see each other's entries. The sites' sessions are read one host at a time, never
/// listed.
pub struct PluginHostContext {
    cache: Arc<MemoryCache>,
    sessions: SiteSessions,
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

host_fn!(rs_session_get(user_data: PluginHostContext; url: String) -> Json<Option<SiteSession>> {
    Ok(Json(session_for(&user_data, &url)?))
});

/// The server's session for the host of `url` (a URL or a bare host): see
/// [`SiteSessions::for_url`].
fn session_for(
    user_data: &UserData<PluginHostContext>,
    url: &str,
) -> Result<Option<SiteSession>, extism::Error> {
    let context = user_data.get()?;
    let sessions = context
        .lock()
        .map_err(|_| extism::Error::msg("plugin host context unavailable"))?
        .sessions
        .clone();
    Ok(sessions.for_url(url))
}

fn scoped_key(scope: &str, key: &str) -> String {
    format!("plugin:{scope}:{key}")
}

/// Host functions for the plugin loaded from `scope` (its file name).
pub fn plugin_host_functions(
    cache: Arc<MemoryCache>,
    sessions: SiteSessions,
    scope: &str,
) -> Vec<Function> {
    let user_data = UserData::new(PluginHostContext {
        cache,
        sessions,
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
        Function::new(
            "rs_cache_remove",
            [PTR],
            [],
            user_data.clone(),
            rs_cache_remove,
        ),
        Function::new("rs_session_get", [PTR], [PTR], user_data, rs_session_get),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_plugin_reads_the_session_of_one_host_only() {
        let mc = crate::model::ModelController::for_tests("library").await;
        let admin = crate::model::users::ConnectedUser::ServerAdmin;
        let stored = mc
            .set_site_session(
                SiteSession {
                    domain: "b.example".into(),
                    user_agent: "Browser/1".into(),
                    ..Default::default()
                },
                &admin,
            )
            .await
            .unwrap();
        let user_data = UserData::new(PluginHostContext {
            cache: Arc::new(plugin_cache()),
            sessions: mc.site_sessions.clone(),
            scope: "plugin.wasm".into(),
        });
        assert_eq!(
            session_for(&user_data, "https://a.b.example/page").unwrap(),
            Some(stored.clone())
        );
        assert_eq!(session_for(&user_data, "b.example").unwrap(), Some(stored));
        assert_eq!(
            session_for(&user_data, "https://xb.example/").unwrap(),
            None
        );
        assert_eq!(session_for(&user_data, "").unwrap(), None);
        // Its functions include it.
        let functions = plugin_host_functions(
            Arc::new(plugin_cache()),
            mc.site_sessions.clone(),
            "plugin.wasm",
        );
        assert!(functions.iter().any(|f| f.name() == "rs_session_get"));
    }
}
