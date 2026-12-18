use std::{path::PathBuf, sync::Arc};

use crate::{
    model::blockers::BlockerGate,
    plugins::{credentials::CredentialGate, instances::PluginInstances},
    tools::tagging::BuiltinTagger,
};
use rs_plugin_common_interfaces::{PluginInformation, domain::gallery_dl::GalleryDlSite};
use serde::Serialize;

pub use rs_plugin_common_interfaces::domain::plugin::*;

/// What runs a loaded plugin's calls.
#[derive(Clone, Debug)]
pub enum PluginRuntime {
    /// A wasm module in the `plugins` folder.
    Wasm(Arc<PluginInstances>),
    /// A gallery-dl site, run by the server (`src/plugins/gallery_dl.rs`).
    GalleryDl(Arc<GalleryDlSite>),
    /// A built-in tagging model (`src/plugins/taggers.rs`): no calls, the media
    /// prediction runs it.
    Tagger(BuiltinTagger),
}

/// A plugin the server can call: a wasm module, a gallery-dl site an admin added, or a
/// built-in tagging model. `filename` is what a plugin row's `path` names: the wasm
/// file's name, `gallery-dl:<category>` or `tagger:<id>`.
#[derive(Clone, Debug, Serialize)]
pub struct LoadedPlugin {
    pub filename: String,
    pub path: PathBuf,
    pub infos: PluginInformation,
    #[serde(skip_serializing)]
    pub runtime: PluginRuntime,
    /// The credential its calls are made with, when resolved for a call
    /// (`PluginManager::for_call`).
    #[serde(skip_serializing)]
    pub credential: Option<CredentialGate>,
    /// The blockers its calls open and honor, when resolved for a call
    /// (`PluginManager::for_call`).
    #[serde(skip_serializing)]
    pub blockers: Option<BlockerGate>,
}

impl From<&LoadedPlugin> for Plugin {
    fn from(value: &LoadedPlugin) -> Self {
        Self {
            id: value.filename.clone(),
            name: value.infos.name.clone(),
            path: value.path.to_str().unwrap_or("/").to_owned(),
            repo: value.infos.repo.clone(),
            repov: None,
            capabilities: value.infos.capabilities.clone(),
            settings: PluginSettings {
                ..Default::default()
            },
            libraries: vec![],
            credential: None,
            installed: false,
            publisher: Some(value.infos.publisher.clone()),
            version: value.infos.version,
            description: value.infos.description.clone(),
            credential_type: value.infos.credential_kind.clone(),
            credential_help: value.infos.credential_help.clone(),
            params: value.infos.settings.clone(),
            domains: value.infos.domains.clone(),
            sign_in: value.infos.sign_in,
        }
    }
}

impl From<&LoadedPlugin> for PluginForAdd {
    fn from(value: &LoadedPlugin) -> Self {
        Self {
            name: value.infos.name.clone(),
            path: value.filename.to_owned(),
            repo: value.infos.repo.clone(),
            repov: None,
            credential_type: value.infos.credential_kind.to_owned(),
            description: value.infos.description.to_owned(),
            version: value.infos.version.to_owned(),
            capabilities: value.infos.capabilities.clone(),
            settings: PluginSettings {
                ..Default::default()
            },
            libraries: vec![],
            credential: None,
            params: vec![],
        }
    }
}
