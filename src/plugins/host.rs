//! Host functions the server offers to wasm plugins. See `docs/PLUGINS.md`.

use std::{sync::Arc, time::Duration};

use extism::{CurrentPlugin, Function, PTR, UserData, Val, convert::Json, host_fn};
use rs_plugin_common_interfaces::http::{RsHttpRequest, RsHttpResponse};
use serde::Deserialize;

use crate::{model::site_sessions::SiteSessions, tools::cache::MemoryCache};

pub mod http;

use self::http::PluginHttp;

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
    /// The HTTP calls of `rs_http_request`, with the domains the plugin declares once its
    /// infos are read.
    http: PluginHttp,
}

/// Argument of `rs_cache_set`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginCacheSet {
    pub key: String,
    pub value: String,
    pub ttl_seconds: u64,
}

fn lock_context<T>(
    user_data: &UserData<PluginHostContext>,
    read: impl FnOnce(&PluginHostContext) -> T,
) -> Result<T, extism::Error> {
    let context = user_data.get()?;
    let context = context
        .lock()
        .map_err(|_| extism::Error::msg("plugin host context unavailable"))?;
    Ok(read(&context))
}

fn context(
    user_data: &UserData<PluginHostContext>,
) -> Result<(Arc<MemoryCache>, String), extism::Error> {
    lock_context(user_data, |context| {
        (context.cache.clone(), context.scope.clone())
    })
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

/// `rs_http_request`, written without `host_fn!`: it needs the plugin call's remaining time
/// (`CurrentPlugin::time_remaining`), which the macro hides. Extism can't interrupt a host
/// function waiting for its answer, so the call never takes longer than what is left of
/// the plugin call. Input and output are converted as the macro does; an argument that
/// isn't a JSON `RsHttpRequest` is answered as a call without answer, never an error.
fn rs_http_request(
    plugin: &mut CurrentPlugin,
    inputs: &[Val],
    outputs: &mut [Val],
    user_data: UserData<PluginHostContext>,
) -> Result<(), extism::Error> {
    let input = inputs
        .first()
        .ok_or_else(|| extism::Error::msg("rs_http_request: no argument"))?;
    let argument: Vec<u8> = plugin.memory_get_val(input)?;
    let response = match serde_json::from_slice::<RsHttpRequest>(&argument) {
        Ok(request) => {
            // A copy: the context isn't held during the call, so the plugin's other
            // instances make theirs meanwhile.
            let http = lock_context(&user_data, |context| context.http.clone())?;
            http.request_blocking(request, plugin.time_remaining())
        }
        Err(error) => RsHttpResponse::failed(
            "",
            format!("rs_http_request: the argument isn't a JSON RsHttpRequest: {error}"),
        ),
    };
    let output = plugin.memory_new(&Json(response))?;
    if let Some(slot) = outputs.first_mut() {
        *slot = plugin.memory_to_val(output);
    }
    Ok(())
}

fn scoped_key(scope: &str, key: &str) -> String {
    format!("plugin:{scope}:{key}")
}

/// The host functions of one plugin, and their shared context: every instance made from
/// the compiled plugin gets these same functions, so a change of the context (the domains
/// declared in its infos) reaches all of them.
pub struct PluginHost {
    functions: Vec<Function>,
    context: UserData<PluginHostContext>,
}

impl PluginHost {
    /// Host functions for the plugin loaded from `scope` (its file name). Called from the
    /// blocking thread building the plugin: `rs_http_request` makes its calls on that
    /// thread's tokio runtime.
    pub fn new(cache: Arc<MemoryCache>, scope: &str) -> crate::Result<Self> {
        let http = PluginHttp::new(
            http::server_http_client()?,
            tokio::runtime::Handle::try_current().ok(),
            SiteSessions::server(),
        );
        Ok(Self::with_http(cache, scope, http))
    }

    /// The same, the HTTP calls made with `http` (a client and sessions of a test).
    pub(crate) fn with_http(cache: Arc<MemoryCache>, scope: &str, http: PluginHttp) -> Self {
        let context = UserData::new(PluginHostContext {
            cache,
            scope: scope.to_string(),
            http,
        });
        let functions = vec![
            Function::new("rs_cache_get", [PTR], [PTR], context.clone(), rs_cache_get),
            Function::new("rs_cache_set", [PTR], [], context.clone(), rs_cache_set),
            Function::new(
                "rs_cache_remove",
                [PTR],
                [],
                context.clone(),
                rs_cache_remove,
            ),
            Function::new(
                "rs_http_request",
                [PTR],
                [PTR],
                context.clone(),
                rs_http_request,
            ),
        ];
        Self { functions, context }
    }

    /// The functions to build the plugin with.
    pub fn functions(&self) -> Vec<Function> {
        self.functions.clone()
    }

    /// The sites the plugin declares in its infos: `rs_http_request` adds their sessions
    /// from now on, in every instance of the plugin.
    pub fn declare_domains(&self, domains: &[String]) -> crate::Result<()> {
        let context = self
            .context
            .get()
            .map_err(|error| crate::Error::Error(error.to_string()))?;
        let mut context = context
            .lock()
            .map_err(|_| crate::Error::Error("plugin host context unavailable".to_string()))?;
        context.http.declare_domains(domains);
        Ok(())
    }
}
