//! Which model an image classification plugin row runs: a built-in tagger
//! (`tagger:<id>`, files in the models folder) or a model installed by hand (a `.onnx`
//! in the plugins folder, its `.csv` tag list beside it). See `docs/TAGGING.md`.

use std::path::Path;

use crate::{
    domain::plugin::Plugin,
    tools::tagging::{BuiltinTagger, ModelDescription, TaggingFiles},
};

#[derive(Debug, Clone, PartialEq)]
pub enum TaggingModel {
    /// Its description is built in, its files downloaded on first use.
    Builtin(BuiltinTagger),
    /// A model installed by hand, with the row's `bgr` and `normalize` settings.
    Custom {
        files: TaggingFiles,
        description: ModelDescription,
    },
}

impl TaggingModel {
    pub fn of_plugin(plugin: &Plugin, plugins_dir: &Path) -> Self {
        if let Some(tagger) = BuiltinTagger::from_path(&plugin.path) {
            return Self::Builtin(tagger);
        }
        let path = plugins_dir.join(&plugin.path);
        // Tag ids start with the model's file name, as they always did.
        let id_prefix = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_else(|| plugin.path.clone());
        let description = ModelDescription::custom(
            id_prefix,
            plugin.settings.bgr.unwrap_or(false),
            plugin.settings.normalize.unwrap_or(false),
        );
        Self::Custom {
            files: TaggingFiles::beside(path),
            description,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn a_custom_plugin_keeps_its_own_files() {
        let mut plugin = Plugin {
            path: "wd-v1-4-tags.onnx".to_string(),
            ..Default::default()
        };
        plugin.settings.bgr = Some(true);
        let model = TaggingModel::of_plugin(&plugin, Path::new("config/plugins"));
        assert_eq!(
            model,
            TaggingModel::Custom {
                files: TaggingFiles {
                    model: PathBuf::from("config/plugins/wd-v1-4-tags.onnx"),
                    tags: PathBuf::from("config/plugins/wd-v1-4-tags.csv"),
                    thresholds: None,
                },
                description: ModelDescription::custom("wd-v1-4-tags", true, false),
            }
        );
    }

    #[test]
    fn a_builtin_row_runs_the_builtin() {
        for tagger in BuiltinTagger::ALL {
            let plugin = Plugin {
                path: tagger.plugin_path(),
                ..Default::default()
            };
            assert_eq!(
                TaggingModel::of_plugin(&plugin, Path::new("config/plugins")),
                TaggingModel::Builtin(tagger)
            );
        }
    }
}
