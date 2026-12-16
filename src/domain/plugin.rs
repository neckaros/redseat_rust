use std::{path::PathBuf, sync::Arc};

use crate::plugins::{credentials::CredentialGate, instances::PluginInstances};
use rs_plugin_common_interfaces::PluginInformation;
use serde::Serialize;

pub use rs_plugin_common_interfaces::domain::plugin::*;

#[derive(Clone, Debug, Serialize)]
pub struct PluginWasm {
    pub filename: String,
    pub path: PathBuf,
    pub infos: PluginInformation,
    #[serde(skip_serializing)]
    pub plugin: Arc<PluginInstances>,
    /// The credential its calls are made with, when resolved for a call
    /// (`PluginManager::for_call`).
    #[serde(skip_serializing)]
    pub credential: Option<CredentialGate>,
}

impl From<&PluginWasm> for Plugin {
    fn from(value: &PluginWasm) -> Self {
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
        }
    }
}

impl From<&PluginWasm> for PluginForAdd {
    fn from(value: &PluginWasm) -> Self {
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
