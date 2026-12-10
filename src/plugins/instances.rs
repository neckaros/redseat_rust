//! Instances of one wasm plugin, so calls to the same plugin run side by side.
//!
//! A wasm instance runs one call at a time. The plugin is compiled once and instances are made
//! from it on demand, then kept for later calls: as many as the plugin allows
//! (`PluginInformation::max_instances`, see [`plugin_instance_limit`]).
//! Instances share nothing but the host functions: state a plugin must share between calls
//! belongs in the server cache (`rs_cache_*`), not in instance variables.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use extism::{CompiledPlugin, Plugin as ExtismPlugin};
use tokio::sync::Semaphore;

/// Instances of a plugin that doesn't say how many it allows.
pub const PLUGIN_DEFAULT_INSTANCES: usize = 4;
/// Most instances any plugin gets, whatever it asks for.
pub const PLUGIN_MAX_INSTANCES: usize = 16;

/// Instances to run for a plugin asking for `requested` (`PluginInformation::max_instances`).
pub fn plugin_instance_limit(requested: Option<u16>) -> usize {
    requested
        .map(usize::from)
        .unwrap_or(PLUGIN_DEFAULT_INSTANCES)
        .clamp(1, PLUGIN_MAX_INSTANCES)
}

/// A compiled plugin, shared by the threads that make instances from it.
struct SharedCompiledPlugin(CompiledPlugin);

// SAFETY: `CompiledPlugin` is only `!Send`/`!Sync` because it keeps the host functions' user
// data behind a type-erased `Arc<Mutex<dyn Any>>`. The only user data the server gives host
// functions is `host::PluginHostContext`, which is `Send + Sync`, and instances are made
// through `&CompiledPlugin`. Extism declares `Plugin`, which holds the same handles, `Send` and
// `Sync` on the same grounds.
unsafe impl Send for SharedCompiledPlugin {}
unsafe impl Sync for SharedCompiledPlugin {}

pub struct PluginInstances {
    compiled: SharedCompiledPlugin,
    max_instances: usize,
    idle: Mutex<Vec<ExtismPlugin>>,
    slots: Arc<Semaphore>,
    exported: Mutex<HashMap<String, bool>>,
}

#[derive(Debug)]
pub enum PluginInstanceError {
    /// Every instance stayed busy for the whole wait.
    Busy,
    Failed(extism::Error),
}

impl std::fmt::Debug for PluginInstances {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginInstances")
            .field("max", &self.max_instances)
            .finish()
    }
}

impl PluginInstances {
    /// `first` is an instance already made from `compiled`; it becomes the first idle one.
    pub fn new(compiled: CompiledPlugin, first: ExtismPlugin, max_instances: usize) -> Self {
        Self {
            compiled: SharedCompiledPlugin(compiled),
            max_instances: max_instances.max(1),
            idle: Mutex::new(vec![first]),
            slots: Arc::new(Semaphore::new(max_instances.max(1))),
            exported: Mutex::new(HashMap::new()),
        }
    }

    /// Runs `call` on a free instance, waiting up to `wait` for one.
    pub async fn run<R, F>(
        self: &Arc<Self>,
        wait: Duration,
        call: F,
    ) -> Result<R, PluginInstanceError>
    where
        R: Send + 'static,
        F: FnOnce(&mut ExtismPlugin) -> R + Send + 'static,
    {
        let slot = tokio::time::timeout(wait, self.slots.clone().acquire_owned())
            .await
            .map_err(|_| PluginInstanceError::Busy)?
            .map_err(|_| PluginInstanceError::Busy)?;
        let instances = self.clone();
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let mut instance = instances.take_idle()?;
            let result = call(&mut instance);
            // A call that panics loses its instance; the next call makes a new one.
            instances.lock_idle().push(instance);
            Ok(result)
        })
        .await
        .map_err(|error| PluginInstanceError::Failed(extism::Error::msg(error.to_string())))?
    }

    /// Whether the plugin exports `function`, remembered after the first check.
    pub async fn function_exists(self: &Arc<Self>, function: &str, wait: Duration) -> bool {
        if let Some(exists) = self.lock_exported().get(function) {
            return *exists;
        }
        let name = function.to_string();
        match self
            .run(wait, move |instance| instance.function_exists(&name))
            .await
        {
            Ok(exists) => {
                self.lock_exported().insert(function.to_string(), exists);
                exists
            }
            // Unknown for now: ask again next time.
            Err(_) => false,
        }
    }

    fn take_idle(&self) -> Result<ExtismPlugin, PluginInstanceError> {
        if let Some(instance) = self.lock_idle().pop() {
            return Ok(instance);
        }
        ExtismPlugin::new_from_compiled(&self.compiled.0).map_err(PluginInstanceError::Failed)
    }

    fn lock_idle(&self) -> std::sync::MutexGuard<'_, Vec<ExtismPlugin>> {
        self.idle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_exported(&self) -> std::sync::MutexGuard<'_, HashMap<String, bool>> {
        self.exported
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugins_choose_their_instances_within_bounds() {
        assert_eq!(PLUGIN_DEFAULT_INSTANCES, plugin_instance_limit(None));
        assert_eq!(1, plugin_instance_limit(Some(1)));
        assert_eq!(8, plugin_instance_limit(Some(8)));
        assert_eq!(1, plugin_instance_limit(Some(0)));
        assert_eq!(PLUGIN_MAX_INSTANCES, plugin_instance_limit(Some(100)));
    }
}
