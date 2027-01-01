use std::{
    fs::read_dir,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use extism::{
    CompiledPlugin, FromBytesOwned, Manifest, PluginBuilder, ToBytes, Wasm, convert::Json,
};
use rs_plugin_common_interfaces::{PluginInformation, PluginType, RsRequest};

use extism::Plugin as ExtismPlugin;
use sources::plugin_provider::PluginProvider;
use tokio::{fs::File, io::AsyncReadExt, sync::RwLock};

use crate::{
    Error, Result,
    domain::{
        backup::Backup,
        library::ServerLibrary,
        plugin::{LoadedPlugin, PluginRuntime},
    },
    error::RsResult,
    model::{
        ModelController,
        blockers::{BlockerGate, Blockers},
        site_sessions::SiteSessions,
    },
    server::get_server_folder_path_array,
    tools::{
        cache::MemoryCache,
        log::{LogServiceType, log_error, log_info},
        tagging::BuiltinTagger,
    },
};

use self::credentials::CredentialRefusals;
use self::instances::{PluginInstanceError, PluginInstances, plugin_instance_limit};

use self::sources::{
    Source, error::SourcesResult, path_provider::PathProvider, virtual_provider::VirtualProvider,
};

pub mod credentials;
pub mod error;
pub mod gallery_dl;
pub mod host;
pub mod instances;
pub mod medias;
pub mod sources;
pub mod taggers;
pub mod token;

pub use url::PluginTarget;

/// The failure of a call answered at once, the plugin not run: its credential refused,
/// or none while it waits for its sign-in (see [`answered_at_once`]).
#[derive(Debug)]
pub struct AnsweredAtOnce(String);

impl std::fmt::Display for AnsweredAtOnce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AnsweredAtOnce {}

/// The error of a call a gate answers at once, the plugin not run: such a failure tells
/// nothing of the call's input (a link of another site gets it too), see
/// [`plugin_ran`].
pub fn answered_at_once(message: String) -> extism::Error {
    extism::Error::new(AnsweredAtOnce(message))
}

/// Whether a failed call ran the plugin, rather than a gate answering it at once (a
/// refused credential, a sign-in awaited, checked when the call starts and again once
/// it has its instance or turn).
pub fn plugin_ran(error: &(extism::Error, i32)) -> bool {
    error.0.downcast_ref::<AnsweredAtOnce>().is_none()
}

// Plugin exports resolve metadata and transfer URLs; media bytes are streamed separately.
pub(crate) const PLUGIN_CALL_TIMEOUT: Duration = Duration::from_secs(30);
const PLUGIN_SLOW_CALL_THRESHOLD: Duration = Duration::from_secs(5);

impl LoadedPlugin {
    /// Calls `function` with `input`: a wasm export, or the server's code of a
    /// gallery-dl site (same JSON in and out). Every plugin call goes through here: a
    /// refused credential is never sent (see `credentials`), and a call resolved for a
    /// work opens the blocker its failure needs a person for and is stopped at once by
    /// its plugin's open sign-in (see `model::blockers::BlockerGate`).
    pub async fn call_get_error_code<I, O>(
        &self,
        function: &'static str,
        input: I,
    ) -> std::result::Result<O, (extism::Error, i32)>
    where
        I: for<'a> ToBytes<'a> + Send + 'static,
        O: FromBytesOwned + Send + 'static,
    {
        let plugin_name = self.infos.name.clone();
        if let Some(refused) = self
            .credential
            .as_ref()
            .and_then(|gate| gate.refused_error(&plugin_name))
        {
            return Err(refused);
        }
        // When the call starts: a need closed since makes its failure stale.
        let blockers = self.blockers.as_ref().map(BlockerGate::started);
        if let Some(blocked) = (blockers.as_ref()).and_then(|gate| gate.blocked_error(&plugin_name))
        {
            return Err(blocked);
        }
        let queued_at = Instant::now();
        let (result, started) = match &self.runtime {
            PluginRuntime::Wasm(instances) => {
                self.call_wasm(instances, function, input, blockers.clone())
                    .await?
            }
            PluginRuntime::GalleryDl(site) => {
                let input = input
                    .to_bytes()
                    .map(|bytes| bytes.as_ref().to_vec())
                    .map_err(|error| (error, 400))?;
                let (result, started) = gallery_dl::call(
                    site,
                    function,
                    &input,
                    self.credential.as_ref(),
                    blockers.as_ref(),
                    &plugin_name,
                )
                .await;
                let result = result
                    .and_then(|output| O::from_bytes_owned(&output).map_err(|error| (error, 500)));
                (result, started)
            }
            PluginRuntime::Tagger(_) => (
                Err((
                    extism::Error::msg(format!("built-in taggers have no {function}")),
                    404,
                )),
                Instant::now(),
            ),
        };
        // Recorded once the call has its instance or turn already; again here for a
        // failure met before it (opening an open blocker changes nothing).
        if let (Err(error), Some(gate)) = (&result, &blockers) {
            gate.after_call(error);
        }
        let queued_for = started.duration_since(queued_at);
        let elapsed = started.elapsed();
        if let Err((error, _)) = &result {
            log_error(
                LogServiceType::Plugin,
                format!("Plugin {plugin_name} call {function} failed after {elapsed:?}: {error:?}"),
            );
        } else if elapsed >= PLUGIN_SLOW_CALL_THRESHOLD {
            log_info(
                LogServiceType::Plugin,
                format!(
                    "Plugin {plugin_name} call {function} completed in {elapsed:?} after waiting {queued_for:?}"
                ),
            );
        }
        result
    }

    /// Whether the plugin has `function` (a wasm export, or one of a gallery-dl site's).
    pub async fn function_exists(&self, function: &str) -> bool {
        match &self.runtime {
            PluginRuntime::Wasm(instances) => {
                instances
                    .function_exists(function, PLUGIN_CALL_TIMEOUT)
                    .await
            }
            PluginRuntime::GalleryDl(_) => gallery_dl::FUNCTIONS.contains(&function),
            PluginRuntime::Tagger(_) => false,
        }
    }

    /// A call of a wasm export on a free instance, and when it started. Fails at once
    /// when no instance frees up in time.
    async fn call_wasm<I, O>(
        &self,
        instances: &Arc<PluginInstances>,
        function: &'static str,
        input: I,
        blockers: Option<BlockerGate>,
    ) -> std::result::Result<
        (std::result::Result<O, (extism::Error, i32)>, Instant),
        (extism::Error, i32),
    >
    where
        I: for<'a> ToBytes<'a> + Send + 'static,
        O: FromBytesOwned + Send + 'static,
    {
        let plugin_name = self.infos.name.clone();
        let gate = self.credential.clone();
        let name = plugin_name.clone();
        let result = instances
            .run(PLUGIN_CALL_TIMEOUT, move |plugin| {
                let started = Instant::now();
                // Checked again once the call has its instance, and a refusal recorded
                // before it lets go of it: a call queued behind one that got 401 never
                // sends the credential.
                if let Some(refused) = gate.as_ref().and_then(|gate| gate.refused_error(&name)) {
                    return (Err(refused), started);
                }
                // The same for the blockers: a sign-in opened meanwhile stops it, and the
                // blocker its failure needs is opened before it lets go of the instance.
                if let Some(blocked) =
                    (blockers.as_ref()).and_then(|gate| gate.blocked_error(&name))
                {
                    return (Err(blocked), started);
                }
                let result = plugin.call_get_error_code::<I, O>(function, input);
                if let Err(error) = &result {
                    if let Some(gate) = &gate {
                        gate.after_call(&name, error, blockers.as_ref());
                    }
                    if let Some(gate) = &blockers {
                        gate.after_call(error);
                    }
                }
                (result, started)
            })
            .await;
        match result {
            Ok(result) => Ok(result),
            Err(PluginInstanceError::Busy) => {
                log_error(
                    LogServiceType::Plugin,
                    format!(
                        "Plugin {plugin_name} call {function} timed out waiting for the plugin"
                    ),
                );
                Err((extism::Error::msg("timeout"), 504))
            }
            Err(PluginInstanceError::Failed(error)) => {
                log_error(
                    LogServiceType::Plugin,
                    format!("Plugin {plugin_name} call {function} could not run: {error:?}"),
                );
                Err((error, 500))
            }
        }
    }

    pub async fn call<I, O>(
        &self,
        function: &'static str,
        input: I,
    ) -> std::result::Result<O, extism::Error>
    where
        I: for<'a> ToBytes<'a> + Send + 'static,
        O: FromBytesOwned + Send + 'static,
    {
        self.call_get_error_code(function, input)
            .await
            .map_err(|(error, _)| error)
    }
}

pub fn plugin_call_error(plugin: &str, function: &str, error: (extism::Error, i32)) -> Error {
    if error.0.root_cause().to_string() == "timeout" {
        Error::PluginTimeout(plugin.to_string(), function.to_string())
    } else {
        Error::PluginError(error.1, error.0.to_string())
    }
}

pub struct PluginManager {
    pub plugins: RwLock<Vec<LoadedPlugin>>,
    /// Server cache plugins reach through the `rs_cache_*` host functions.
    pub cache: Arc<MemoryCache>,
    /// Credentials a plugin refused: no call is made with them.
    pub credential_refusals: Arc<CredentialRefusals>,
    /// The sites' sessions, the server's (the controller shares them). Plugins never
    /// read them: the server's own reads send them, and the plugins' `rs_http_request`
    /// calls to the domains they declare (see `host::http`).
    pub site_sessions: SiteSessions,
    /// The open blockers: a call resolved for a work opens and honors them.
    pub blockers: Blockers,
}

pub async fn get_plugin_fodler() -> crate::Result<PathBuf> {
    get_server_folder_path_array(vec!["plugins"]).await
}

/// Compiles the plugin at `path` with the server's host functions and reads its infos.
fn build_plugin(path: PathBuf, cache: Arc<MemoryCache>) -> Result<LoadedPlugin> {
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::Error(format!("Invalid plugin file name: {:?}", path)))?
        .to_string();
    let host = host::PluginHost::new(cache, &filename)?;
    compile_plugin(Manifest::new([path.clone()]), filename, path, host)
}

/// Compiles the plugin of `manifest` with `host`'s functions and reads its infos.
fn compile_plugin(
    manifest: Manifest,
    filename: String,
    path: PathBuf,
    host: host::PluginHost,
) -> Result<LoadedPlugin> {
    let manifest = manifest
        .with_allowed_host("*")
        .with_timeout(PLUGIN_CALL_TIMEOUT);
    let compiled = CompiledPlugin::new(
        PluginBuilder::new(manifest)
            .with_wasi(true)
            .with_http_response_headers(true)
            .with_functions(host.functions()),
    )?;
    let mut plugin = ExtismPlugin::new_from_compiled(&compiled)?;
    let Json(infos) = plugin.call::<&str, Json<PluginInformation>>("infos", "")?;
    // Known only now: the context is shared by the functions of every instance, this one
    // and those `PluginInstances` makes later from `compiled`.
    host.declare_domains(&infos.domains)?;
    let max_instances = plugin_instance_limit(infos.max_instances);
    Ok(LoadedPlugin {
        filename,
        path,
        infos,
        runtime: PluginRuntime::Wasm(Arc::new(PluginInstances::new(
            compiled,
            plugin,
            max_instances,
        ))),
        credential: None,
        blockers: None,
    })
}

pub async fn list_plugins(cache: Arc<MemoryCache>) -> crate::Result<Vec<LoadedPlugin>> {
    let folder = get_plugin_fodler().await?;
    log_info(
        crate::tools::log::LogServiceType::Plugin,
        format!("Loaded plugins from local path -> {:?}", folder),
    );
    tokio::task::spawn_blocking(move || {
        Ok(std::fs::read_dir(folder)?
            .filter_map(|res| res.ok())
            .map(|dir_entry| dir_entry.path())
            .filter(|path| path.extension().map_or(false, |ext| ext == "wasm"))
            .filter_map(|path| match build_plugin(path.clone(), cache.clone()) {
                Ok(plugin) => {
                    log_info(
                        crate::tools::log::LogServiceType::Plugin,
                        format!(
                            "Loaded plugin {} ({:?}) -> {:?}",
                            plugin.infos.name, plugin.infos.capabilities, path
                        ),
                    );
                    Some(plugin)
                }
                Err(error) => {
                    log_error(
                        crate::tools::log::LogServiceType::Plugin,
                        format!("Error loading plugin {:?}: {:?}", path, error),
                    );
                    None
                }
            })
            .collect())
    })
    .await?
}

pub async fn list_other_plugins() -> crate::Result<Vec<PluginInformation>> {
    let folder = get_plugin_fodler().await?;
    let files = std::fs::read_dir(folder)?
        // Filter out all those directory entries which couldn't be read
        .filter_map(|res| res.ok())
        // Map the directory entries to paths
        .map(|dir_entry| dir_entry.path())
        // Filter out all paths with extensions other than `csv`
        .filter_map(|path| {
            if path.extension().map_or(false, |ext| ext == "rsplugin") {
                Some(path)
            } else {
                None
            }
        });

    let mut plugins = vec![];
    for path in files.into_iter() {
        let mut file = File::open(path).await?;

        let mut manifest_string = String::new();
        file.read_to_string(&mut manifest_string).await?;
        let info: PluginInformation = serde_json::from_str(&manifest_string)?;
        plugins.push(info);
    }

    Ok(plugins)
}

/*pub fn parse_url_plugin(url: String, plugin: PluginInformation) {
    let manifest = Manifest::new([plugin.]);
    let plugin = PluginBuilder::new(manifest)
        .with_wasi(true)
        .build()?;
        let Json(res) = plugin.call::<&str, Json<PluginInformation>>("infos", "")?;
}*/

pub mod provider;
pub mod url;

impl PluginManager {
    pub async fn new() -> Result<Self> {
        Ok(PluginManager {
            plugins: RwLock::new(taggers::loaded_plugins()),
            cache: Arc::new(host::plugin_cache()),
            credential_refusals: Arc::new(CredentialRefusals::default()),
            site_sessions: SiteSessions::server(),
            blockers: Blockers::server(),
        })
    }

    pub(crate) async fn plugin_by_filename(&self, filename: &str) -> Option<LoadedPlugin> {
        self.plugins
            .read()
            .await
            .iter()
            .find(|plugin| plugin.filename == filename)
            .cloned()
    }

    /// Loads the wasm plugins of the `plugins` folder again. The gallery-dl plugins,
    /// made from plugin rows, and the built-in taggers stay.
    pub async fn reload(&self) -> Result<()> {
        let mut plugins = list_plugins(self.cache.clone()).await?;
        log_info(
            LogServiceType::Plugin,
            format!("Reloaded {} plugins", plugins.len()),
        );
        let mut loaded = self.plugins.write().await;
        loaded.retain(|plugin| {
            matches!(
                plugin.runtime,
                PluginRuntime::GalleryDl(_) | PluginRuntime::Tagger(_)
            )
        });
        loaded.append(&mut plugins);
        Ok(())
    }

    /// Loads the plugin a plugin row's `path` names: a gallery-dl site
    /// (`gallery-dl:<category>`), a built-in tagger (`tagger:<id>`, always loaded) or a
    /// wasm file.
    pub async fn load_plugin(&self, path: &str) -> RsResult<PluginInformation> {
        if let Some(tagger) = BuiltinTagger::from_path(path) {
            return Ok(taggers::plugin_infos(tagger));
        }
        match gallery_dl::path_category(path) {
            Some(category) => self.load_gallery_dl_plugin(category).await,
            None => self.load_wasm_plugin(path).await,
        }
    }

    /// Loads (or loads again) the plugin of a gallery-dl site, from the list of sites.
    pub async fn load_gallery_dl_plugin(&self, category: &str) -> RsResult<PluginInformation> {
        let site = crate::tools::gallery_dl::sites::site(category).ok_or_else(|| {
            Error::NotFound(format!(
                "No gallery-dl site {category} in the list of sites"
            ))
        })?;
        let filename = gallery_dl::plugin_path(category);
        let plugin = LoadedPlugin {
            path: PathBuf::from(&filename),
            infos: gallery_dl::plugin_infos(&site),
            runtime: PluginRuntime::GalleryDl(Arc::new(site)),
            credential: None,
            blockers: None,
            filename,
        };
        let infos = plugin.infos.clone();
        let mut loaded = self.plugins.write().await;
        loaded.retain(|existing| existing.filename != plugin.filename);
        loaded.push(plugin);
        Ok(infos)
    }

    /// Forgets a loaded plugin (a gallery-dl site's, once its row is removed).
    pub async fn unload_plugin(&self, filename: &str) {
        self.plugins
            .write()
            .await
            .retain(|plugin| plugin.filename != filename);
    }

    pub async fn load_wasm_plugin(&self, filename: &str) -> RsResult<PluginInformation> {
        let mut folder = get_plugin_fodler().await?;
        folder.push(filename);
        let existing = self
            .plugins
            .read()
            .await
            .iter()
            .position(|e| e.path == folder);
        if let Some(existing) = existing {
            self.plugins.write().await.swap_remove(existing);
        }
        let cache = self.cache.clone();
        let p = tokio::task::spawn_blocking(move || build_plugin(folder, cache)).await??;
        let infos = p.infos.clone();
        log_info(
            crate::tools::log::LogServiceType::Plugin,
            format!(
                "Loaded wasm plugin {} ({:?}) -> {:?}",
                infos.name, infos.capabilities, p.path
            ),
        );
        self.plugins.write().await.push(p);
        Ok(infos)
    }

    pub async fn source_for_library(
        &self,
        library: ServerLibrary,
        controller: ModelController,
    ) -> RsResult<Box<dyn Source>> {
        #[cfg(test)]
        if library.source == sources::test_remote::TestRemote::NAME {
            let source = sources::test_remote::TestRemote::new(library, controller).await?;
            return Ok(Box::new(source));
        }
        let source: Box<dyn Source> = if library.source == "PathProvider" {
            let source = PathProvider::new(library, controller).await?;
            Box::new(source)
        } else if library.source == "PluginProvider" {
            let source = PluginProvider::new(library, controller).await?;
            Box::new(source)
        } else {
            let source = VirtualProvider::new(library, controller).await?;
            Box::new(source)
        };
        Ok(source)
    }

    pub async fn provider_for_backup(
        &self,
        backup: Backup,
        controller: ModelController,
    ) -> RsResult<Box<dyn Source>> {
        let source: Box<dyn Source> = if backup.source == "PathProvider" {
            let source = PathProvider::new_from_backup(backup, controller).await?;
            Box::new(source)
        } else if backup.source == "PluginProvider" {
            let source = PluginProvider::new_from_backup(backup, controller).await?;
            Box::new(source)
        } else {
            let source = VirtualProvider::new_from_backup(backup, controller).await?;
            Box::new(source)
        };
        Ok(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // (module (func (export "spin") (loop (br 0))))
    const SPIN_WASM: &[u8] = &[
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x04, 0x01, 0x60, 0x00, 0x00, 0x03,
        0x02, 0x01, 0x00, 0x07, 0x08, 0x01, 0x04, 0x73, 0x70, 0x69, 0x6e, 0x00, 0x00, 0x0a, 0x09,
        0x01, 0x07, 0x00, 0x03, 0x40, 0x0c, 0x00, 0x0b, 0x0b,
    ];

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_plugin_call_does_not_starve_async_tasks() {
        let manifest =
            Manifest::new([Wasm::data(SPIN_WASM)]).with_timeout(Duration::from_millis(100));
        let compiled = CompiledPlugin::new(PluginBuilder::new(manifest)).unwrap();
        let plugin = ExtismPlugin::new_from_compiled(&compiled).unwrap();
        let mut infos = PluginInformation::default();
        infos.name = "slow-test-plugin".to_string();
        let plugin = LoadedPlugin {
            filename: "slow-test-plugin.wasm".to_string(),
            path: PathBuf::from("slow-test-plugin.wasm"),
            infos,
            runtime: PluginRuntime::Wasm(Arc::new(PluginInstances::new(
                compiled,
                plugin,
                instances::PLUGIN_DEFAULT_INSTANCES,
            ))),
            credential: None,
            blockers: None,
        };

        let second_plugin = plugin.clone();
        let first_call = tokio::spawn(async move { plugin.call::<(), ()>("spin", ()).await });
        let second_call =
            tokio::spawn(async move { second_plugin.call::<(), ()>("spin", ()).await });
        tokio::time::timeout(
            Duration::from_millis(50),
            tokio::time::sleep(Duration::from_millis(5)),
        )
        .await
        .expect("an unrelated async task should remain schedulable");

        for call in [first_call, second_call] {
            let error = call.await.unwrap().unwrap_err();
            assert_eq!(error.root_cause().to_string(), "timeout");
        }
    }

    fn spin_plugin(max_instances: usize, timeout: Duration) -> LoadedPlugin {
        let manifest = Manifest::new([Wasm::data(SPIN_WASM)]).with_timeout(timeout);
        let compiled = CompiledPlugin::new(PluginBuilder::new(manifest)).unwrap();
        let plugin = ExtismPlugin::new_from_compiled(&compiled).unwrap();
        let mut infos = PluginInformation::default();
        infos.name = "spin".to_string();
        LoadedPlugin {
            filename: "spin.wasm".to_string(),
            path: PathBuf::from("spin.wasm"),
            infos,
            runtime: PluginRuntime::Wasm(Arc::new(PluginInstances::new(
                compiled,
                plugin,
                max_instances,
            ))),
            credential: None,
            blockers: None,
        }
    }

    async fn two_spins(plugin: LoadedPlugin) -> Duration {
        let started = Instant::now();
        let second = plugin.clone();
        let first = tokio::spawn(async move { plugin.call::<(), ()>("spin", ()).await });
        let second = tokio::spawn(async move { second.call::<(), ()>("spin", ()).await });
        assert!(first.await.unwrap().is_err());
        assert!(second.await.unwrap().is_err());
        started.elapsed()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn calls_to_one_plugin_run_side_by_side() {
        // Each call spins until its 300 ms timeout: one instance runs them one after the
        // other, two instances at the same time.
        let timeout = Duration::from_millis(300);
        assert!(two_spins(spin_plugin(1, timeout)).await >= Duration::from_millis(600));
        assert!(two_spins(spin_plugin(2, timeout)).await < Duration::from_millis(550));
    }

    #[test]
    fn extism_timeout_is_mapped_to_gateway_timeout() {
        assert!(matches!(
            plugin_call_error("pcloud", "download_request", (extism::Error::msg("timeout"), 0)),
            Error::PluginTimeout(plugin, function)
                if plugin == "pcloud" && function == "download_request"
        ));
    }
}
