//! The built-in tagging models as plugins: always loaded, listed with the other plugins,
//! and given a plugin row (path `tagger:<id>`) by the admin like a wasm plugin, whose
//! `libraries` say where they run. A row has no calls: `prediction_with_video_images`
//! runs the model, with the files downloaded into the models folder
//! (`src/tools/tagging/builtin.rs`). See `docs/TAGGING.md`.

use std::path::PathBuf;

use rs_plugin_common_interfaces::{PluginInformation, PluginType};

use crate::{
    domain::plugin::{LoadedPlugin, PluginRuntime},
    tools::tagging::BuiltinTagger,
};

/// The infos of the tagger's plugin, as a wasm plugin's `infos` answers them.
pub fn plugin_infos(tagger: BuiltinTagger) -> PluginInformation {
    PluginInformation {
        name: tagger.name().to_string(),
        capabilities: vec![PluginType::ImageClassification],
        publisher: "Redseat".to_string(),
        description: tagger.summary(),
        version: 1,
        interface_version: 1,
        ..Default::default()
    }
}

pub fn loaded_plugin(tagger: BuiltinTagger) -> LoadedPlugin {
    let filename = tagger.plugin_path();
    LoadedPlugin {
        path: PathBuf::from(&filename),
        infos: plugin_infos(tagger),
        runtime: PluginRuntime::Tagger(tagger),
        credential: None,
        blockers: None,
        filename,
    }
}

/// The plugins of every built-in tagger.
pub fn loaded_plugins() -> Vec<LoadedPlugin> {
    BuiltinTagger::ALL.into_iter().map(loaded_plugin).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::plugin::{Plugin, PluginForAdd};

    #[test]
    fn listed_as_image_classification_plugins_not_installed() {
        let plugins = loaded_plugins();
        assert_eq!(plugins.len(), 2);
        for (plugin, tagger) in plugins.iter().zip(BuiltinTagger::ALL) {
            let listed = Plugin::from(plugin);
            assert_eq!(listed.path, tagger.plugin_path());
            assert_eq!(listed.capabilities, [PluginType::ImageClassification]);
            assert!(!listed.installed);
            assert!(listed.libraries.is_empty());
            assert_eq!(listed.name, tagger.name());
            assert!(listed.description.contains("MB"));
        }
    }

    #[test]
    fn its_row_names_the_tagger() {
        for tagger in BuiltinTagger::ALL {
            let row = PluginForAdd::from(&loaded_plugin(tagger));
            assert_eq!(row.path, tagger.plugin_path());
            assert_eq!(BuiltinTagger::from_path(&row.path), Some(tagger));
            // Its kind, which `get_plugins` filters on.
            assert_eq!(row.capabilities, [PluginType::ImageClassification]);
        }
    }
}
