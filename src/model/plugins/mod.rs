use std::collections::{HashMap, HashSet};

use nanoid::nanoid;
use rs_plugin_common_interfaces::{
    CustomParam, ExternalImage, PluginCredential, PluginInformation, PluginType, RsPluginRequest,
    lookup::{RsLookupMetadataResultWrapper, RsLookupMetadataResults, RsLookupQuery},
    request::{RsGroupDownload, RsProcessingStatus, RsRequest},
    url::{RsLink, RsLinkType},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    fs::{self, File},
    io::{BufWriter, copy},
    sync::mpsc::Sender,
};

use crate::{
    domain::{
        ElementAction,
        backup::Backup,
        library::LibraryRole,
        plugin::{
            LoadedPlugin, PagePlugin, Plugin, PluginForAdd, PluginForInsert, PluginForInstall,
            PluginForUpdate, PluginWithCredential,
        },
        progress::{RsProgress, RsProgressCallback},
        request_processing::{
            RequestProcessingMessage, RequestProcessingWithAction, RsRequestProcessing,
            RsRequestProcessingForInsert, RsRequestProcessingForUpdate,
        },
    },
    error::{RsError, RsResult},
    plugins::{
        gallery_dl, get_plugin_fodler,
        sources::{AsyncReadPinBox, SourceRead, error::SourcesError},
        url::{self, LookupSourceResults, PluginTarget},
    },
    routes::mw_range::RangeDefinition,
    tools::{
        file_tools::extract_zip,
        gallery_dl::sites as gallery_dl_sites,
        http_tools::download_latest_wasm,
        log::{LogServiceType, log_error},
        tagging::BuiltinTagger,
        video_tools::ytdl::YydlContext,
    },
};
use rs_plugin_common_interfaces::domain::gallery_dl::GalleryDlSite;

use super::{
    ModelController,
    error::{Error, Result},
    site_sessions::normalize_domain,
    users::{ConnectedUser, UserRole},
};

pub mod taggers;
pub mod video_convert_plugin;

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct PluginQuery {
    pub kind: Option<PluginType>,
    pub name: Option<String>,
    pub library: Option<String>,
}

/// Whether `get_all_plugins` lists a loaded plugin with no row among those `query`
/// found: not when it has a row (left out by the query), nor when the query asks for a
/// library's plugins (a plugin with no row runs nowhere), nor when it lacks the kind
/// asked.
fn lists_not_installed(
    query: &PluginQuery,
    plugin: &LoadedPlugin,
    installed_paths: &HashSet<String>,
) -> bool {
    !installed_paths.contains(&plugin.filename)
        && query.library.is_none()
        && query
            .kind
            .as_ref()
            .is_none_or(|kind| plugin.infos.capabilities.contains(kind))
}

pub(super) fn plugin_matches_sources(
    plugin: &PluginWithCredential,
    sources: Option<&[String]>,
) -> bool {
    sources.map_or(true, |sources| {
        sources
            .iter()
            .any(|source| source == &plugin.plugin.path || source == &plugin.plugin.id)
    })
}

#[cfg(test)]
mod source_filter_tests {
    use super::{PluginWithCredential, plugin_matches_sources};

    #[test]
    fn lookup_source_filter_accepts_stored_id_and_plugin_path() {
        let mut plugin = PluginWithCredential::default();
        plugin.plugin.id = "stored-plugin-id".to_string();
        plugin.plugin.path = "provider/plugin.wasm".to_string();

        let mut duplicate_install = PluginWithCredential::default();
        duplicate_install.plugin.id = "other-stored-plugin-id".to_string();
        duplicate_install.plugin.path = plugin.plugin.path.clone();

        assert!(plugin_matches_sources(&plugin, None));
        assert!(plugin_matches_sources(
            &plugin,
            Some(&["stored-plugin-id".to_string()])
        ));
        assert!(!plugin_matches_sources(
            &duplicate_install,
            Some(&["stored-plugin-id".to_string()])
        ));
        assert!(plugin_matches_sources(
            &plugin,
            Some(&["provider/plugin.wasm".to_string()])
        ));
        assert!(!plugin_matches_sources(
            &plugin,
            Some(&["unknown".to_string()])
        ));
    }
}

#[cfg(test)]
mod infos_tests {
    use super::{Plugin, enrich_from_infos};
    use crate::{plugins::taggers::loaded_plugin, tools::tagging::builtin::BuiltinTagger};
    use rs_plugin_common_interfaces::PluginSignIn;

    #[test]
    fn a_plugin_reports_the_sites_it_reads_and_its_sign_in_need() {
        let mut loaded = loaded_plugin(BuiltinTagger::WdV3);
        loaded.infos.domains = vec!["a.example".to_string()];
        loaded.infos.sign_in = PluginSignIn::Required;
        // Installed: its row, enriched from the loaded plugin.
        let mut row = Plugin::default();
        enrich_from_infos(&mut row, &loaded);
        assert_eq!(row.domains, ["a.example"]);
        assert_eq!(row.sign_in, PluginSignIn::Required);
        // Not installed: listed from the loaded plugin itself.
        let listed: Plugin = (&loaded).into();
        assert_eq!(listed.domains, ["a.example"]);
        assert_eq!(listed.sign_in, PluginSignIn::Required);
    }
}

/// Merge WASM-defined params with DB-stored params.
/// Starts from WASM params (full schema), then overrides values from DB where name matches.
/// What a plugin row reports of its loaded plugin's infos: its description, credential,
/// parameters (merged with the row's), the sites it reads and how much it needs a sign-in
/// on them, so an app shows Sign in by default when it is required.
fn enrich_from_infos(plugin: &mut Plugin, loaded: &LoadedPlugin) {
    plugin.description = loaded.infos.description.clone();
    plugin.credential_type = loaded.infos.credential_kind.clone();
    plugin.credential_help = loaded.infos.credential_help.clone();
    plugin.params = merge_params(&loaded.infos.settings, &plugin.params);
    plugin.domains = loaded.infos.domains.clone();
    plugin.sign_in = loaded.infos.sign_in;
}

fn merge_params(wasm_params: &[CustomParam], db_params: &[CustomParam]) -> Vec<CustomParam> {
    wasm_params
        .iter()
        .map(|wasm_param| {
            if let Some(db_param) = db_params.iter().find(|p| p.name == wasm_param.name) {
                CustomParam {
                    param: db_param.param.clone(),
                    ..wasm_param.clone()
                }
            } else {
                wasm_param.clone()
            }
        })
        .collect()
}

impl ModelController {
    pub(super) async fn clear_plugin_convert_capabilities_cache(&self, plugin_id: Option<&str>) {
        let mut capabilities = self.plugin_convert_capabilities.write().await;
        if let Some(plugin_id) = plugin_id {
            capabilities.remove(plugin_id);
        } else {
            capabilities.clear();
        }
    }

    /// Enrich a plugin with WASM runtime data (description, credential_type,
    /// credential_help, merged params, the sites it reads and its sign-in need)
    async fn enrich_plugin(&self, plugin: &mut Plugin) {
        let all_plugins = self.plugin_manager.plugins.read().await;
        if let Some(wasm) = all_plugins.iter().find(|p| p.filename == plugin.path) {
            enrich_from_infos(plugin, wasm);
        }
    }

    pub async fn get_all_plugins(
        &self,
        query: PluginQuery,
        requesting_user: &ConnectedUser,
    ) -> Result<Vec<Plugin>> {
        requesting_user.check_role(&UserRole::Admin)?;
        // Every installed path, whatever the query: a loaded plugin with a row is
        // installed even when the query leaves its row out.
        let installed_paths: HashSet<String> = self
            .store
            .get_plugins(PluginQuery::default())
            .await?
            .into_iter()
            .map(|plugin| plugin.path)
            .collect();
        let mut installed_plugins = self.store.get_plugins(query.clone()).await?;
        let all_plugins = &self.plugin_manager.plugins;
        for plugin in all_plugins.read().await.iter() {
            // Every row of its file: one file may be installed several times (each with
            // its own credential and libraries).
            let mut installed = false;
            for existing in installed_plugins
                .iter_mut()
                .filter(|r| r.path == plugin.filename)
            {
                enrich_from_infos(existing, plugin);
                installed = true;
            }
            if !installed && lists_not_installed(&query, plugin, &installed_paths) {
                installed_plugins.push(plugin.into());
            }
        }
        Ok(installed_plugins)
    }

    pub async fn get_plugins(
        &self,
        query: PluginQuery,
        requesting_user: &ConnectedUser,
    ) -> Result<Vec<Plugin>> {
        if let Some(library_id) = &query.library {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Write)?;
        } else {
            requesting_user.check_role(&UserRole::Write)?;
        }

        let plugins = self.store.get_plugins(query).await?;

        Ok(plugins)
    }

    /// The request plugins of the library that say which sites they read: those an app
    /// offers to add a page of these sites with. A plugin naming no site isn't listed.
    /// Then the sites gallery-dl reads without them ([`gallery_dl::unclaimed_sites`]).
    pub async fn get_page_plugins(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<Vec<PagePlugin>> {
        let plugins = self
            .get_plugins(
                PluginQuery {
                    kind: Some(PluginType::Request),
                    library: Some(library_id.to_string()),
                    ..Default::default()
                },
                requesting_user,
            )
            .await?;
        let loaded = self.plugin_manager.plugins.read().await;
        let mut plugins: Vec<PagePlugin> = plugins
            .into_iter()
            .filter_map(|plugin| {
                let infos = &loaded.iter().find(|l| l.filename == plugin.path)?.infos;
                let domains = match gallery_dl::path_category(&plugin.path) {
                    Some(category) => gallery_dl::page_domains(&gallery_dl_sites::site(category)?),
                    None => (infos.domains.iter())
                        .filter_map(|domain| normalize_domain(domain).ok())
                        .collect(),
                };
                (!domains.is_empty()).then_some(PagePlugin {
                    id: plugin.id,
                    name: plugin.name,
                    domains,
                })
            })
            .collect();
        if let Some(sites) = gallery_dl_sites::sites() {
            plugins.extend(gallery_dl::unclaimed_sites(&sites, &plugins));
        }
        Ok(plugins)
    }

    pub async fn get_plugins_with_credential(
        &self,
        query: PluginQuery,
    ) -> Result<impl Iterator<Item = PluginWithCredential>> {
        let plugins = self.store.get_plugins(query).await?.into_iter();
        let credentials = self.store.get_credentials().await?;
        let iter = plugins.map(move |p| {
            let credential = credentials
                .iter()
                .find(|c| Some(&c.id) == p.credential.as_ref())
                .cloned();
            PluginWithCredential {
                plugin: p.clone(),
                credential,
            }
        });
        Ok(iter)
    }

    pub async fn get_plugin(
        &self,
        plugin_id: String,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Plugin> {
        requesting_user.check_role(&UserRole::Admin)?;
        let mut plugin =
            self.store
                .get_plugin(&plugin_id)
                .await?
                .ok_or(SourcesError::UnableToFindPlugin(
                    plugin_id.to_string(),
                    "get_plugin".to_string(),
                ))?;
        self.enrich_plugin(&mut plugin).await;
        Ok(plugin)
    }

    pub async fn get_plugin_with_credential(&self, id: &str) -> Result<PluginWithCredential> {
        let plugin = self
            .store
            .get_plugin(id)
            .await?
            .ok_or(SourcesError::UnableToFindPlugin(
                id.to_string(),
                "get_plugin_with_credential".to_string(),
            ))?;
        let credentials = self.store.get_credentials().await?;

        let credential = credentials
            .iter()
            .find(|c| Some(&c.id) == plugin.credential.as_ref())
            .cloned();
        Ok(PluginWithCredential {
            plugin: plugin,
            credential,
        })
    }

    pub async fn reload_plugins(&self, requesting_user: &ConnectedUser) -> RsResult<()> {
        requesting_user.check_role(&UserRole::Admin)?;
        self.plugin_manager.reload().await?;
        self.clear_plugin_convert_capabilities_cache(None).await;
        Ok(())
    }

    pub async fn reload_plugin(
        &self,
        plugin_id: String,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Plugin> {
        requesting_user.check_role(&UserRole::Admin)?;
        let plugin = self.get_plugin(plugin_id.clone(), requesting_user).await?;

        let infos = self.plugin_manager.load_plugin(&plugin.path).await?;
        let update: PluginForUpdate = infos.into();
        let plugin = self
            .update_plugin(&plugin_id, update, requesting_user)
            .await?;
        Ok(plugin)
    }

    pub async fn update_plugin(
        &self,
        plugin_id: &str,
        update: PluginForUpdate,
        requesting_user: &ConnectedUser,
    ) -> Result<Plugin> {
        requesting_user.check_role(&UserRole::Admin)?;
        // One model per id prefix in a library.
        self.check_tagging_prefix_free(plugin_id, &update).await?;
        // An image classification model newly assigned to libraries gets its start
        // date there first, so no tagging pass sees it on a library without it.
        let newly_assigned = self
            .tagging_libraries_assigned_by(plugin_id, &update)
            .await?;
        if let Some((path, libraries)) = &newly_assigned {
            self.set_tagging_starts_for_assignment(path, libraries, update.only_new_medias)
                .await?;
        }
        // Given a credential (not removed, not empty): its sign-in is done.
        let given_credential = !update.remove_credential
            && (update.credential.as_deref()).is_some_and(|id| !id.trim().is_empty());
        self.store.update_plugin(plugin_id, update).await?;
        if given_credential {
            self.solve_blockers(&[super::blockers::sign_in_key(plugin_id)], |_| false);
        }
        if let Some((_, libraries)) = &newly_assigned {
            self.queue_tagging_passes(libraries).await;
        }
        // Its libraries or its credential may have changed.
        self.refresh_library_sign_ins().await;
        self.clear_plugin_convert_capabilities_cache(Some(plugin_id))
            .await;
        let mut plugin =
            self.store
                .get_plugin(plugin_id)
                .await?
                .ok_or(SourcesError::UnableToFindPlugin(
                    plugin_id.to_string(),
                    "update_plugin".to_string(),
                ))?;
        self.enrich_plugin(&mut plugin).await;
        Ok(plugin)
    }

    pub async fn install_plugin(
        &self,
        plugin: PluginForInstall,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Plugin> {
        requesting_user.check_role(&UserRole::Admin)?;
        // A built-in tagger has one row: installed again, it answers that row, or the
        // model would run twice on each media.
        if BuiltinTagger::from_path(&plugin.path).is_some() {
            let existing = self
                .store
                .get_plugins(PluginQuery::default())
                .await?
                .into_iter()
                .find(|row| row.path == plugin.path);
            if let Some(existing) = existing {
                return self.get_plugin(existing.id, requesting_user).await;
            }
        }
        // Read and let go: `get_plugin` below reads the plugins again, and a writer
        // waiting between the two reads would block both.
        let plugin_for_add: PluginForAdd = {
            let plugins = self.plugin_manager.plugins.read().await;
            let plugin = plugins.iter().find(|p| p.filename == plugin.path).ok_or(
                SourcesError::UnableToFindPlugin(
                    plugin.path.to_string(),
                    "install_plugin".to_string(),
                ),
            )?;
            plugin.into()
        };

        let plugin = PluginForInsert {
            id: nanoid!(),
            plugin: plugin_for_add,
        };
        self.store.add_plugin(plugin.clone()).await?;
        self.refresh_library_sign_ins().await;
        self.clear_plugin_convert_capabilities_cache(None).await;
        let plugin = self.get_plugin(plugin.id, &requesting_user).await?;
        Ok(plugin)
    }

    pub async fn add_plugin(
        &self,
        plugin: PluginForAdd,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Plugin> {
        requesting_user.check_role(&UserRole::Admin)?;
        // An image classification model added with libraries is assigned to them as by
        // an update: no start date left from an earlier row (every media), a pass
        // queued at once.
        let tagging_libraries = if plugin
            .capabilities
            .contains(&PluginType::ImageClassification)
        {
            plugin.libraries.clone()
        } else {
            vec![]
        };
        if !tagging_libraries.is_empty() {
            // One model per id prefix in a library, checked before anything is written.
            self.check_tagging_prefix_free_in(None, &plugin.path, &tagging_libraries)
                .await?;
            self.set_tagging_starts_for_assignment(&plugin.path, &tagging_libraries, false)
                .await?;
        }
        let plugin = PluginForInsert {
            id: nanoid!(),
            plugin,
        };
        self.store.add_plugin(plugin.clone()).await?;
        if !tagging_libraries.is_empty() {
            self.queue_tagging_passes(&tagging_libraries).await;
        }
        self.refresh_library_sign_ins().await;
        self.clear_plugin_convert_capabilities_cache(None).await;
        let plugin = self.get_plugin(plugin.id, &requesting_user).await?;
        Ok(plugin)
    }

    pub async fn remove_plugin(
        &self,
        plugin_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Plugin> {
        requesting_user.check_role(&UserRole::Admin)?;
        let plugin =
            self.store
                .get_plugin(&plugin_id)
                .await?
                .ok_or(SourcesError::UnableToFindPlugin(
                    plugin_id.to_string(),
                    "get_plugin".to_string(),
                ))?;

        self.store.remove_plugin(plugin_id.to_string()).await?;
        self.refresh_library_sign_ins().await;
        self.clear_plugin_convert_capabilities_cache(Some(plugin_id))
            .await;
        // A site's runtime stays while another plugin row still uses it.
        if gallery_dl::path_category(&plugin.path).is_some()
            && !self
                .store
                .get_plugins(PluginQuery::default())
                .await?
                .iter()
                .any(|other| other.path == plugin.path)
        {
            self.plugin_manager.unload_plugin(&plugin.path).await;
        }
        self.reload_plugins(&requesting_user).await?;
        Ok(plugin)
    }

    /// Loads the plugins of the gallery-dl sites admins added (their rows), from the
    /// list of sites: at start, and once the list is downloaded or refreshed.
    pub async fn load_gallery_dl_plugins(&self) {
        let plugins = match self.store.get_plugins(PluginQuery::default()).await {
            Ok(plugins) => plugins,
            Err(error) => {
                log_error(
                    LogServiceType::Plugin,
                    format!("Unable to read the gallery-dl plugins: {error:?}"),
                );
                return;
            }
        };
        for plugin in plugins {
            let Some(category) = gallery_dl::path_category(&plugin.path) else {
                continue;
            };
            if let Err(error) = self.plugin_manager.load_gallery_dl_plugin(category).await {
                log_error(
                    LogServiceType::Plugin,
                    format!(
                        "Unable to load the gallery-dl plugin {}: {error:?}",
                        plugin.path
                    ),
                );
            }
        }
    }

    /// Every site gallery-dl reads, each with the id of its plugin when it was added.
    pub async fn get_gallery_dl_sites(
        &self,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<GalleryDlSite>> {
        requesting_user.check_role(&UserRole::Admin)?;
        let sites = gallery_dl_sites::sites().ok_or_else(|| {
            // Not downloaded (the download at start failed): tried again in the
            // background, at most once per retry interval. The sites' plugins load
            // whatever the result, like at start: the list may have come even if the
            // executable didn't.
            let mc = self.clone();
            tokio::spawn(async move {
                if let Err(error) = crate::tools::gallery_dl::initialize().await {
                    log_error(
                        LogServiceType::Plugin,
                        format!("We were not able to prepare gallery-dl: {error}"),
                    );
                }
                mc.load_gallery_dl_plugins().await;
            });
            RsError::ServiceUnavailable(
                "gallery-dl's list of sites is not downloaded yet: try again in a minute"
                    .to_string(),
            )
        })?;
        let plugins = self.store.get_plugins(PluginQuery::default()).await?;
        Ok(sites
            .iter()
            .map(|site| GalleryDlSite {
                plugin: plugins
                    .iter()
                    .find(|plugin| gallery_dl::path_category(&plugin.path) == Some(&site.category))
                    .map(|plugin| plugin.id.clone()),
                ..site.clone()
            })
            .collect())
    }

    /// Adds the plugin of a gallery-dl site: its row (path `gallery-dl:<category>`),
    /// loaded. A site already added answers its plugin.
    pub async fn add_gallery_dl_site(
        &self,
        category: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Plugin> {
        requesting_user.check_role(&UserRole::Admin)?;
        let path = gallery_dl::plugin_path(category);
        let existing = self
            .store
            .get_plugins(PluginQuery::default())
            .await?
            .into_iter()
            .find(|plugin| plugin.path == path);
        if let Some(existing) = existing {
            return self.get_plugin(existing.id, requesting_user).await;
        }
        self.plugin_manager.load_gallery_dl_plugin(category).await?;
        self.install_plugin(
            PluginForInstall {
                path,
                kind: PluginType::Lookup,
            },
            requesting_user,
        )
        .await
    }

    pub async fn remove_plugin_wasm(
        &self,
        plugin_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        requesting_user.check_role(&UserRole::Admin)?;
        self.remove_plugin(plugin_id, requesting_user).await;
        let mut path = get_plugin_fodler().await?;
        path.push(plugin_id);
        fs::remove_file(path).await?;
        self.reload_plugins(&requesting_user).await?;
        Ok(())
    }

    pub async fn exec_parse(
        &self,
        library_id: Option<String>,
        url: String,
        requesting_user: &ConnectedUser,
    ) -> RsResult<RsLink> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::UrlParser),
                library: library_id,
                ..Default::default()
            })
            .await?;

        Ok(self
            .plugin_manager
            .parse(url.clone(), plugins)
            .await
            .unwrap_or(RsLink {
                platform: "link".to_owned(),
                kind: Some(RsLinkType::Other),
                id: url,
                ..Default::default()
            }))
    }

    pub async fn exec_expand(
        &self,
        library_id: Option<String>,
        link: RsLink,
        requesting_user: &ConnectedUser,
    ) -> RsResult<String> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::UrlParser),
                library: library_id,
                ..Default::default()
            })
            .await?;

        Ok(self
            .plugin_manager
            .expand(link.clone(), plugins)
            .await
            .or_else(|| gallery_dl_sites::account_url(&link))
            .ok_or(Error::NotFound(format!("Unable to expand link {:?}", link)))?)
    }

    pub async fn exec_request(
        &self,
        request: RsRequest,
        library_id: Option<String>,
        savable: bool,
        progress: Option<Sender<RsProgress>>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
    ) -> RsResult<SourceRead> {
        if let Some(library_id) = &library_id {
            requesting_user.check_request_role(library_id, &request)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        self.process_request(request, library_id, savable, progress, target)
            .await
    }

    /// [`Self::exec_request`] for the request a file of `library_id` is stored as, once
    /// the right to read that file is checked.
    pub async fn exec_file_request(
        &self,
        request: RsRequest,
        library_id: &str,
        progress: Option<Sender<RsProgress>>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<SourceRead> {
        requesting_user.check_file_request_role(library_id, &request)?;
        self.process_request(request, Some(library_id.to_string()), false, progress, None)
            .await
    }

    async fn process_request(
        &self,
        request: RsRequest,
        library_id: Option<String>,
        savable: bool,
        progress: Option<Sender<RsProgress>>,
        target: Option<PluginTarget>,
    ) -> RsResult<SourceRead> {
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::Request),
                library: library_id,
                ..Default::default()
            })
            .await?
            .collect();
        self.plugin_manager
            .request(request, savable, plugins, progress, target)
            .await
    }

    /// The request read by yt-dlp: `range` of its video, or the request to read
    /// instead (a manifest's fallback). See [`YydlContext::request`].
    pub async fn parse_request(
        &self,
        request: RsRequest,
        range: Option<RangeDefinition>,
        progress: RsProgressCallback,
    ) -> RsResult<SourceRead> {
        let ctx = YydlContext::new().await?;
        ctx.request(&request, range, progress).await
    }

    /// The permanent form of a link to store (a virtual library): the request itself
    /// when it is permanent, else what a plugin's `request_permanent` makes of it.
    /// [`Error::LinkCantBeKept`] when no plugin can.
    pub async fn exec_permanent(
        &self,
        request: RsRequest,
        library_id: Option<String>,
        progress: Option<Sender<RsProgress>>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
    ) -> RsResult<RsRequest> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::Request),
                library: library_id,
                ..Default::default()
            })
            .await?
            .collect();
        match self
            .plugin_manager
            .request_permanent(request.clone(), plugins, progress, target)
            .await?
        {
            Some(permanent) => Ok(permanent),
            None => Err(Error::LinkCantBeKept(request).into()),
        }
    }

    pub async fn exec_lookup(
        &self,
        query: RsLookupQuery,
        library_id: Option<String>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
        sources: Option<&[String]>,
    ) -> RsResult<Vec<LookupSourceResults>> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::Lookup),
                library: library_id,
                ..Default::default()
            })
            .await?
            .filter(|plugin| plugin_matches_sources(plugin, sources))
            .collect();

        self.plugin_manager.lookup(query, plugins, target).await
    }

    pub async fn exec_lookup_stream_grouped(
        &self,
        query: RsLookupQuery,
        library_id: Option<String>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
        sources: Option<&[String]>,
    ) -> RsResult<tokio::sync::mpsc::Receiver<LookupSourceResults>> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins: Vec<_> = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::Lookup),
                library: library_id,
                ..Default::default()
            })
            .await?
            .filter(|plugin| plugin_matches_sources(plugin, sources))
            .collect();

        self.plugin_manager
            .lookup_stream_grouped(query, plugins, target)
            .await
    }

    pub async fn exec_lookup_metadata(
        &self,
        query: RsLookupQuery,
        library_id: Option<String>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
    ) -> RsResult<RsLookupMetadataResults> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::LookupMetadata),
                library: library_id,
                ..Default::default()
            })
            .await?
            .collect();

        self.plugin_manager
            .lookup_metadata(query, plugins, target)
            .await
    }

    pub async fn exec_lookup_images(
        &self,
        query: RsLookupQuery,
        library_id: Option<String>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
    ) -> RsResult<Vec<ExternalImage>> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::LookupMetadata),
                library: library_id,
                ..Default::default()
            })
            .await?
            .collect();

        self.plugin_manager
            .lookup_images(query, plugins, target)
            .await
    }

    pub async fn exec_lookup_metadata_grouped(
        &self,
        query: RsLookupQuery,
        library_id: Option<String>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
        sources: Option<&[String]>,
    ) -> RsResult<Vec<(String, String, RsLookupMetadataResults)>> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins: Vec<_> = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::LookupMetadata),
                library: library_id,
                ..Default::default()
            })
            .await?
            .filter(|plugin| plugin_matches_sources(plugin, sources))
            .collect();

        let mut results = self
            .plugin_manager
            .lookup_metadata_grouped(query, plugins, target)
            .await?;
        crate::model::entity_search::merge_result_ids(&mut results);
        Ok(results)
    }

    pub async fn exec_lookup_images_grouped(
        &self,
        query: RsLookupQuery,
        library_id: Option<String>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
    ) -> RsResult<HashMap<String, Vec<ExternalImage>>> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::LookupMetadata),
                library: library_id,
                ..Default::default()
            })
            .await?
            .collect();

        self.plugin_manager
            .lookup_images_grouped(query, plugins, target)
            .await
    }

    pub async fn exec_lookup_metadata_stream(
        &self,
        query: RsLookupQuery,
        library_id: Option<String>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
    ) -> RsResult<tokio::sync::mpsc::Receiver<RsLookupMetadataResults>> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::LookupMetadata),
                library: library_id,
                ..Default::default()
            })
            .await?
            .collect();

        self.plugin_manager
            .lookup_metadata_stream(query, plugins, target)
            .await
    }

    pub async fn exec_lookup_images_stream(
        &self,
        query: RsLookupQuery,
        library_id: Option<String>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
    ) -> RsResult<tokio::sync::mpsc::Receiver<Vec<ExternalImage>>> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::LookupMetadata),
                library: library_id,
                ..Default::default()
            })
            .await?
            .collect();

        self.plugin_manager
            .lookup_images_stream(query, plugins, target)
            .await
    }

    pub async fn exec_lookup_metadata_stream_grouped(
        &self,
        query: RsLookupQuery,
        library_id: Option<String>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
        sources: Option<&[String]>,
    ) -> RsResult<tokio::sync::mpsc::Receiver<(String, String, RsLookupMetadataResults)>> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins: Vec<_> = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::LookupMetadata),
                library: library_id,
                ..Default::default()
            })
            .await?
            .filter(|plugin| plugin_matches_sources(plugin, sources))
            .collect();

        self.plugin_manager
            .lookup_metadata_stream_grouped(query, plugins, target)
            .await
    }

    pub async fn exec_lookup_images_stream_grouped(
        &self,
        query: RsLookupQuery,
        library_id: Option<String>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
    ) -> RsResult<tokio::sync::mpsc::Receiver<(String, Vec<ExternalImage>)>> {
        if let Some(library_id) = &library_id {
            requesting_user
                .check_library_role(library_id, crate::domain::library::LibraryRole::Read)?;
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
        }
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::LookupMetadata),
                library: library_id,
                ..Default::default()
            })
            .await?
            .collect();

        self.plugin_manager
            .lookup_images_stream_grouped(query, plugins, target)
            .await
    }

    pub async fn exec_token_exchange(
        &self,
        plugin_id: &str,
        request: HashMap<String, String>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<PluginCredential> {
        requesting_user.check_role(&UserRole::Admin)?;

        let plugin =
            self.store
                .get_plugin(plugin_id)
                .await?
                .ok_or(SourcesError::UnableToFindPlugin(
                    plugin_id.to_string(),
                    "get_plugin".to_string(),
                ))?;

        self.plugin_manager.exchange_token(plugin, request).await
    }

    pub async fn refresh_repo_plugin(
        &self,
        plugin_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Plugin> {
        requesting_user.check_role(&UserRole::Admin)?;

        let plugin =
            self.store
                .get_plugin(plugin_id)
                .await?
                .ok_or(SourcesError::UnableToFindPlugin(
                    plugin_id.to_string(),
                    "get_plugin".to_string(),
                ))?;

        let url = plugin
            .repo
            .ok_or(RsError::Error("Plugin does not have a repo".to_string()))?;
        let name = plugin.path.clone();

        let mut path = get_plugin_fodler().await?;

        download_latest_wasm(
            &url,
            path.to_str().ok_or(RsError::Error(
                "Unable to get plugin folder path".to_string(),
            ))?,
            Some(&name),
        )
        .await?;

        self.reload_plugin(plugin_id.to_string(), requesting_user)
            .await
    }

    pub async fn upload_repo_plugin(
        &self,
        url: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<String> {
        requesting_user.check_role(&UserRole::Admin)?;

        let mut path = get_plugin_fodler().await?;

        let name = format!("plugin_{}.wasm", nanoid!());

        download_latest_wasm(
            url,
            path.to_str().ok_or(RsError::Error(
                "Unable to get plugin folder path".to_string(),
            ))?,
            Some(&name),
        )
        .await?;

        self.reload_plugins(&requesting_user).await?;
        path.push(name);
        Ok(path.to_string_lossy().to_string())
    }

    pub async fn upload_plugin(
        &self,
        reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
        filename: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        requesting_user.check_role(&UserRole::Admin)?;

        let mut path = get_plugin_fodler().await?;
        if filename.ends_with(".wasm") {
            let name = format!("plugin_{}.wasm", nanoid!());
            path.push(name);

            let mut file = BufWriter::new(File::create(&path).await?);
            tokio::io::copy(reader, &mut file).await?;
        } else if filename.ends_with(".zip") {
            path.push(nanoid!());
            tokio::fs::create_dir_all(&path).await?;

            // Extract using reusable function
            extract_zip(reader, &path).await?;
        }

        Ok(())
    }

    // ============== Request Processing Methods ==============

    /// Check if request can be played instantly without adding to service
    pub async fn exec_check_instant(
        &self,
        request: RsRequest,
        library_id: &str,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
    ) -> RsResult<bool> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::Request),
                library: Some(library_id.to_string()),
                ..Default::default()
            })
            .await?
            .collect();

        let result = self
            .plugin_manager
            .check_instant(request.clone(), plugins, target)
            .await?;
        Ok(result.unwrap_or(request.instant.unwrap_or(false)))
    }

    /// Add a request for processing (for RequireAdd status)
    pub async fn exec_request_add(
        &self,
        request: RsRequest,
        library_id: &str,
        media_ref: Option<String>,
        requesting_user: &ConnectedUser,
        target: Option<PluginTarget>,
    ) -> RsResult<RsRequestProcessing> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;

        let plugins: Vec<PluginWithCredential> = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::Request),
                library: Some(library_id.to_string()),
                ..Default::default()
            })
            .await?
            .collect();

        let result = self
            .plugin_manager
            .request_add(request.clone(), plugins, target)
            .await?
            .ok_or(Error::NotFound("No plugin handled request_add".to_string()))?;

        let (plugin_id, add_response) = result;
        let id = nanoid!();

        let insert = RsRequestProcessingForInsert {
            id: id.clone(),
            processing_id: add_response.processing_id,
            plugin_id,
            eta: add_response.eta,
            media_ref,
            original_request: Some(request),
        };

        let library_store = self.store.get_library_store(library_id)?;
        library_store.add_request_processing(insert).await?;

        let processing =
            library_store
                .get_request_processing(&id)
                .await?
                .ok_or(Error::NotFound(format!(
                    "Request processing {} not found after insert",
                    id
                )))?;

        // Broadcast SSE event for new processing
        self.send_request_processing(RequestProcessingMessage {
            library: library_id.to_string(),
            processings: vec![RequestProcessingWithAction {
                action: ElementAction::Added,
                processing: processing.clone(),
            }],
        });

        Ok(processing)
    }

    /// List all active request processings for a library
    pub async fn list_request_processings(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<RsRequestProcessing>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;

        let library_store = self.store.get_library_store(library_id)?;
        let processings = library_store.get_all_active_request_processings().await?;
        Ok(processings)
    }

    /// Get a specific request processing
    pub async fn get_request_processing(
        &self,
        library_id: &str,
        processing_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<RsRequestProcessing> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;

        let library_store = self.store.get_library_store(library_id)?;
        library_store
            .get_request_processing(processing_id)
            .await?
            .ok_or(Error::NotFound(format!("Processing {} not found", processing_id)).into())
    }

    /// Get progress of a processing task (returns cached DB value)
    /// Progress is updated by the scheduled RequestProgressTask every 30 seconds
    pub async fn get_processing_progress(
        &self,
        library_id: &str,
        processing_nanoid: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<RsRequestProcessing> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;

        let library_store = self.store.get_library_store(library_id)?;
        library_store
            .get_request_processing(processing_nanoid)
            .await?
            .ok_or(Error::NotFound(format!("Processing {} not found", processing_nanoid)).into())
    }

    /// Pause a processing task
    pub async fn pause_processing(
        &self,
        library_id: &str,
        processing_nanoid: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<RsRequestProcessing> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;

        let library_store = self.store.get_library_store(library_id)?;
        let processing = library_store
            .get_request_processing(processing_nanoid)
            .await?
            .ok_or(Error::NotFound(format!(
                "Processing {} not found",
                processing_nanoid
            )))?;

        let plugin_with_cred = self
            .get_plugin_with_credential(&processing.plugin_id)
            .await?;

        self.plugin_manager
            .pause_processing(&processing.processing_id, &plugin_with_cred)
            .await?;

        let update = RsRequestProcessingForUpdate {
            progress: None,
            status: Some(RsProcessingStatus::Paused),
            error: None,
            eta: None,
        };
        library_store
            .update_request_processing(processing_nanoid, update)
            .await?;

        library_store
            .get_request_processing(processing_nanoid)
            .await?
            .ok_or(Error::NotFound(format!("Processing {} not found", processing_nanoid)).into())
    }

    /// Remove/cancel a processing task
    pub async fn remove_processing(
        &self,
        library_id: &str,
        processing_nanoid: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;

        let library_store = self.store.get_library_store(library_id)?;
        let processing = library_store
            .get_request_processing(processing_nanoid)
            .await?
            .ok_or(Error::NotFound(format!(
                "Processing {} not found",
                processing_nanoid
            )))?;

        let plugin_with_cred = self
            .get_plugin_with_credential(&processing.plugin_id)
            .await?;

        self.plugin_manager
            .remove_processing(&processing.processing_id, &plugin_with_cred)
            .await?;

        library_store
            .remove_request_processing(processing_nanoid)
            .await?;
        Ok(())
    }

    /// Removes a finished processing and tells the clients (`request_processing`,
    /// `deleted`).
    async fn remove_finished_processing(&self, library_id: &str, processing: &RsRequestProcessing) {
        let removed: RsResult<()> = async {
            let store = self.store.get_library_store(library_id)?;
            store.remove_request_processing(&processing.id).await?;
            Ok(())
        }
        .await;
        if let Err(e) = removed {
            crate::tools::log::log_error(
                crate::tools::log::LogServiceType::Scheduler,
                format!(
                    "Failed to remove completed processing {}: {:#}",
                    processing.id, e
                ),
            );
        } else {
            self.send_request_processing(RequestProcessingMessage {
                library: library_id.to_string(),
                processings: vec![RequestProcessingWithAction {
                    action: ElementAction::Deleted,
                    processing: processing.clone(),
                }],
            });
        }
    }

    /// Process all active request processings for a library
    /// Polls plugin for progress, updates DB, and triggers download when finished
    /// Returns the number of processings that were checked
    pub async fn process_active_requests(&self, library_id: &str) -> RsResult<usize> {
        let library_store = self.store.get_library_store(library_id)?;
        let processings = library_store.get_all_active_request_processings().await?;

        let count = processings.len();

        for processing in processings {
            // Get the plugin with credentials
            let plugin_with_cred =
                match self.get_plugin_with_credential(&processing.plugin_id).await {
                    Ok(p) => p,
                    Err(e) => {
                        crate::tools::log::log_error(
                            crate::tools::log::LogServiceType::Scheduler,
                            format!(
                                "Failed to get plugin {} for processing {}: {:#}",
                                processing.plugin_id, processing.id, e
                            ),
                        );
                        // Mark as error if plugin not found
                        let update = RsRequestProcessingForUpdate {
                            progress: None,
                            status: Some(RsProcessingStatus::Error),
                            error: Some(format!("Plugin not found: {}", e)),
                            eta: None,
                        };
                        let _ = library_store
                            .update_request_processing(&processing.id, update)
                            .await;
                        continue;
                    }
                };

            // Poll plugin for progress
            let progress = match self
                .plugin_manager
                .get_processing_progress(&processing.processing_id, &plugin_with_cred)
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    crate::tools::log::log_error(
                        crate::tools::log::LogServiceType::Scheduler,
                        format!(
                            "Failed to get progress for processing {}: {:#}",
                            processing.id, e
                        ),
                    );
                    // Skip this one - may be a temporary communication error
                    continue;
                }
            };

            // Update DB with new progress
            let update = RsRequestProcessingForUpdate {
                progress: Some(progress.progress),
                status: Some(progress.status.clone()),
                error: progress.error.clone(),
                eta: progress.eta,
            };

            // Check if there was a meaningful change (status or progress)
            let has_change =
                progress.status != processing.status || progress.progress != processing.progress;

            if let Err(e) = library_store
                .update_request_processing(&processing.id, update)
                .await
            {
                crate::tools::log::log_error(
                    crate::tools::log::LogServiceType::Scheduler,
                    format!(
                        "Failed to update processing {} in DB: {:#}",
                        processing.id, e
                    ),
                );
                continue;
            }

            // Emit SSE event if there was a change
            if has_change {
                if let Ok(Some(updated)) =
                    library_store.get_request_processing(&processing.id).await
                {
                    self.send_request_processing(RequestProcessingMessage {
                        library: library_id.to_string(),
                        processings: vec![RequestProcessingWithAction {
                            action: ElementAction::Updated,
                            processing: updated,
                        }],
                    });
                }
            }

            // Prepare of a stored media (a virtual library's): it reads now, nothing
            // to download.
            if progress.status == RsProcessingStatus::Finished && processing.media_ref.is_some() {
                self.remove_finished_processing(library_id, &processing)
                    .await;
                continue;
            }

            // If finished, trigger download
            if progress.status == RsProcessingStatus::Finished {
                // Get the final request - either from progress response or original
                let final_request = if let Some(req) = progress.request {
                    with_original_target(*req, processing.original_request.as_ref())
                } else if let Some(req) = processing.original_request.clone() {
                    req
                } else {
                    crate::tools::log::log_error(
                        crate::tools::log::LogServiceType::Scheduler,
                        format!(
                            "No request available for finished processing {}",
                            processing.id
                        ),
                    );
                    continue;
                };

                // Build group download with single request
                let group_download = RsGroupDownload {
                    group: false,
                    group_thumbnail: None,
                    group_filename: None,
                    group_mime: None,
                    requests: vec![final_request],
                    ..Default::default()
                };

                // Trigger download
                let connected_user = super::users::ConnectedUser::ServerAdmin;
                match self
                    .download_library_url(library_id, group_download, &connected_user)
                    .await
                {
                    Ok(medias) => {
                        crate::tools::log::log_info(
                            crate::tools::log::LogServiceType::Scheduler,
                            format!(
                                "Successfully downloaded {} media(s) for processing {}",
                                medias.len(),
                                processing.id
                            ),
                        );
                        self.remove_finished_processing(library_id, &processing)
                            .await;
                    }
                    Err(e) => {
                        crate::tools::log::log_error(
                            crate::tools::log::LogServiceType::Scheduler,
                            format!(
                                "Failed to download media for processing {}: {:#}",
                                processing.id, e
                            ),
                        );
                        // Mark as error
                        let update = RsRequestProcessingForUpdate {
                            progress: None,
                            status: Some(RsProcessingStatus::Error),
                            error: Some(format!("Download failed: {}", e)),
                            eta: None,
                        };
                        let _ = library_store
                            .update_request_processing(&processing.id, update)
                            .await;
                    }
                }
            } else if progress.status == RsProcessingStatus::Error {
                crate::tools::log::log_error(
                    crate::tools::log::LogServiceType::Scheduler,
                    format!(
                        "Processing {} failed with error: {:?}",
                        processing.id, progress.error
                    ),
                );
            }
        }

        Ok(count)
    }
}

fn fill_if_empty_string(target: &mut Option<String>, fallback: &Option<String>) {
    if target.as_deref().map_or(true, |s| s.trim().is_empty()) {
        if let Some(value) = fallback.as_ref().filter(|s| !s.trim().is_empty()) {
            *target = Some(value.clone());
        }
    }
}

fn fill_if_empty_vec(target: &mut Option<Vec<String>>, fallback: &Option<Vec<String>>) {
    if target.as_ref().map_or(true, Vec::is_empty) {
        if let Some(values) = fallback.as_ref().filter(|v| !v.is_empty()) {
            *target = Some(values.clone());
        }
    }
}

/// Preserves client-supplied target and metadata fields from the original request
/// when a plugin's finished request leaves them unset or empty. Fields set by the
/// plugin always win.
fn with_original_target(mut finished: RsRequest, original: Option<&RsRequest>) -> RsRequest {
    let Some(original) = original else {
        return finished;
    };

    fill_if_empty_string(&mut finished.movie, &original.movie);
    fill_if_empty_vec(&mut finished.albums, &original.albums);
    finished.season = finished.season.or(original.season);
    finished.episode = finished.episode.or(original.episode);
    finished.book = finished.book.or_else(|| original.book.clone());

    fill_if_empty_vec(&mut finished.tags, &original.tags);
    fill_if_empty_vec(&mut finished.people, &original.people);
    fill_if_empty_string(&mut finished.description, &original.description);
    fill_if_empty_vec(&mut finished.tags_lookup, &original.tags_lookup);
    fill_if_empty_vec(&mut finished.people_lookup, &original.people_lookup);
    fill_if_empty_vec(&mut finished.albums_lookup, &original.albums_lookup);

    finished
}

#[cfg(test)]
mod prepared_request_target_tests {
    use super::with_original_target;
    use crate::domain::media::FileEpisode;
    use rs_plugin_common_interfaces::request::RsRequest;

    #[test]
    fn fills_missing_movie_from_original() {
        let original = RsRequest {
            url: "magnet:?xt=urn:btih:movie".to_string(),
            movie: Some("movie-123".to_string()),
            ..Default::default()
        };
        let finished = RsRequest {
            url: "https://cdn.example/movie.mkv".to_string(),
            ..Default::default()
        };

        let merged = with_original_target(finished, Some(&original));
        assert_eq!(merged.url, "https://cdn.example/movie.mkv");
        assert_eq!(merged.movie.as_deref(), Some("movie-123"));

        let empty_movie = RsRequest {
            url: "https://cdn.example/movie.mkv".to_string(),
            movie: Some("   ".to_string()),
            ..Default::default()
        };
        let merged_empty = with_original_target(empty_movie, Some(&original));
        assert_eq!(merged_empty.movie.as_deref(), Some("movie-123"));
    }

    #[test]
    fn fills_missing_episode_target_from_original() {
        let original = RsRequest {
            url: "magnet:?xt=urn:btih:episode".to_string(),
            albums: Some(vec!["serie-1".to_string(), "album-2".to_string()]),
            season: Some(2),
            episode: Some(7),
            ..Default::default()
        };
        let finished = RsRequest {
            url: "https://cdn.example/s02e07.mkv".to_string(),
            ..Default::default()
        };

        let merged = with_original_target(finished, Some(&original));
        assert_eq!(
            merged.albums,
            Some(vec!["serie-1".to_string(), "album-2".to_string()])
        );
        assert_eq!(merged.season, Some(2));
        assert_eq!(merged.episode, Some(7));

        let empty_albums = RsRequest {
            url: "https://cdn.example/s02e07.mkv".to_string(),
            albums: Some(vec![]),
            ..Default::default()
        };
        let merged_empty = with_original_target(empty_albums, Some(&original));
        assert_eq!(
            merged_empty.albums,
            Some(vec!["serie-1".to_string(), "album-2".to_string()])
        );
    }

    #[test]
    fn fills_missing_book_metadata_and_lookups_from_original() {
        let book = FileEpisode {
            id: "book-1".to_string(),
            season: Some(1),
            episode: Some(3),
            episode_to: None,
        };
        let original = RsRequest {
            url: "magnet:?xt=urn:btih:book".to_string(),
            book: Some(book.clone()),
            tags: Some(vec!["tag-1".to_string()]),
            people: Some(vec!["person-1".to_string()]),
            description: Some("Original description".to_string()),
            tags_lookup: Some(vec!["sci-fi".to_string()]),
            people_lookup: Some(vec!["Author Name".to_string()]),
            albums_lookup: Some(vec!["Series Name".to_string()]),
            ..Default::default()
        };
        let finished = RsRequest {
            url: "https://cdn.example/book.epub".to_string(),
            ..Default::default()
        };

        let merged = with_original_target(finished, Some(&original));
        assert_eq!(merged.book, Some(book));
        assert_eq!(merged.tags, Some(vec!["tag-1".to_string()]));
        assert_eq!(merged.people, Some(vec!["person-1".to_string()]));
        assert_eq!(merged.description.as_deref(), Some("Original description"));
        assert_eq!(merged.tags_lookup, Some(vec!["sci-fi".to_string()]));
        assert_eq!(merged.people_lookup, Some(vec!["Author Name".to_string()]));
        assert_eq!(merged.albums_lookup, Some(vec!["Series Name".to_string()]));
    }

    #[test]
    fn keeps_fields_set_by_plugin() {
        let original_book = FileEpisode {
            id: "orig-book".to_string(),
            season: Some(1),
            episode: Some(1),
            episode_to: None,
        };
        let plugin_book = FileEpisode {
            id: "plugin-book".to_string(),
            season: Some(2),
            episode: Some(4),
            episode_to: Some(5),
        };
        let original = RsRequest {
            url: "magnet:?xt=urn:btih:orig".to_string(),
            movie: Some("orig-movie".to_string()),
            albums: Some(vec!["orig-serie".to_string()]),
            season: Some(1),
            episode: Some(2),
            book: Some(original_book),
            tags: Some(vec!["orig-tag".to_string()]),
            people: Some(vec!["orig-person".to_string()]),
            description: Some("Original description".to_string()),
            tags_lookup: Some(vec!["orig-tag-lookup".to_string()]),
            people_lookup: Some(vec!["orig-person-lookup".to_string()]),
            albums_lookup: Some(vec!["orig-album-lookup".to_string()]),
            ..Default::default()
        };
        let finished = RsRequest {
            url: "https://cdn.example/final.mkv".to_string(),
            movie: Some("plugin-movie".to_string()),
            albums: Some(vec!["plugin-serie".to_string()]),
            season: Some(3),
            episode: Some(9),
            book: Some(plugin_book.clone()),
            tags: Some(vec!["plugin-tag".to_string()]),
            people: Some(vec!["plugin-person".to_string()]),
            description: Some("Plugin description".to_string()),
            tags_lookup: Some(vec!["plugin-tag-lookup".to_string()]),
            people_lookup: Some(vec!["plugin-person-lookup".to_string()]),
            albums_lookup: Some(vec!["plugin-album-lookup".to_string()]),
            ..Default::default()
        };

        let merged = with_original_target(finished, Some(&original));
        assert_eq!(merged.movie.as_deref(), Some("plugin-movie"));
        assert_eq!(merged.albums, Some(vec!["plugin-serie".to_string()]));
        assert_eq!(merged.season, Some(3));
        assert_eq!(merged.episode, Some(9));
        assert_eq!(merged.book, Some(plugin_book));
        assert_eq!(merged.tags, Some(vec!["plugin-tag".to_string()]));
        assert_eq!(merged.people, Some(vec!["plugin-person".to_string()]));
        assert_eq!(merged.description.as_deref(), Some("Plugin description"));
        assert_eq!(
            merged.tags_lookup,
            Some(vec!["plugin-tag-lookup".to_string()])
        );
        assert_eq!(
            merged.people_lookup,
            Some(vec!["plugin-person-lookup".to_string()])
        );
        assert_eq!(
            merged.albums_lookup,
            Some(vec!["plugin-album-lookup".to_string()])
        );
    }

    #[test]
    fn merges_partial_plugin_fields_with_original() {
        let original = RsRequest {
            url: "magnet:?xt=urn:btih:partial".to_string(),
            albums: Some(vec!["orig-serie".to_string()]),
            season: Some(1),
            episode: Some(2),
            description: Some("Original description".to_string()),
            ..Default::default()
        };
        let finished = RsRequest {
            url: "https://cdn.example/s01e05.mkv".to_string(),
            episode: Some(5),
            ..Default::default()
        };

        let merged = with_original_target(finished, Some(&original));
        assert_eq!(merged.albums, Some(vec!["orig-serie".to_string()]));
        assert_eq!(merged.season, Some(1));
        assert_eq!(merged.episode, Some(5));
        assert_eq!(merged.description.as_deref(), Some("Original description"));
    }

    #[test]
    fn returns_finished_unchanged_without_original() {
        let finished = RsRequest {
            url: "https://cdn.example/file.mkv".to_string(),
            movie: Some("plugin-movie".to_string()),
            ..Default::default()
        };

        let merged = with_original_target(finished.clone(), None);
        assert_eq!(merged, finished);
    }
}

#[cfg(test)]
mod page_plugins_tests {
    use rs_plugin_common_interfaces::PluginType;

    use crate::{
        domain::{
            library::{LibraryRole, LibraryType},
            plugin::{LoadedPlugin, PagePlugin, PluginForAdd, PluginForInsert},
        },
        model::{
            ModelController,
            users::{ConnectedUser, ServerUser, ServerUserLibrariesRights, UserRole},
        },
        plugins::{gallery_dl, taggers::loaded_plugin},
        tools::tagging::BuiltinTagger,
    };

    async fn add(
        mc: &ModelController,
        id: &str,
        kind: PluginType,
        library: &str,
        domains: &[&str],
    ) {
        let filename = format!("{id}.wasm");
        let plugin = PluginForAdd {
            name: format!("Plugin {id}"),
            path: filename.clone(),
            repo: None,
            repov: None,
            version: 1,
            description: String::new(),
            credential_type: None,
            capabilities: vec![kind],
            settings: Default::default(),
            libraries: vec![library.into()],
            credential: None,
            params: vec![],
        };
        let id = id.into();
        (mc.store.add_plugin(PluginForInsert { id, plugin }).await).unwrap();
        let mut loaded = LoadedPlugin {
            filename,
            ..loaded_plugin(BuiltinTagger::WdV3)
        };
        loaded.infos.domains = domains.iter().map(|domain| domain.to_string()).collect();
        mc.plugin_manager.plugins.write().await.push(loaded);
    }

    fn user(role: LibraryRole) -> ConnectedUser {
        ConnectedUser::Server(ServerUser {
            id: "u".into(),
            role: UserRole::Read,
            libraries: vec![ServerUserLibrariesRights {
                id: "library".into(),
                name: "library".into(),
                kind: LibraryType::Photos,
                roles: vec![role],
                limits: Default::default(),
            }],
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn the_plugins_of_a_library_reading_pages_are_listed_with_their_sites() {
        let mc = ModelController::for_tests("library").await;
        let request = || PluginType::Request;
        // A domain no session could be stored for is left out.
        add(
            &mc,
            "a",
            request(),
            "library",
            &[".A.example", "not a site"],
        )
        .await;
        add(&mc, "no-site", request(), "library", &[]).await;
        add(&mc, "elsewhere", request(), "other", &["b.example"]).await;
        add(&mc, "search", PluginType::Lookup, "library", &["c.example"]).await;

        let writer = user(LibraryRole::Write);
        let mut plugins = mc.get_page_plugins("library", &writer).await.unwrap();
        // The sites read without a plugin, when this computer has gallery-dl's list.
        plugins.retain(|plugin| !plugin.id.starts_with(gallery_dl::PATH_PREFIX));
        let only = PagePlugin {
            id: "a".into(),
            name: "Plugin a".into(),
            domains: vec!["a.example".into()],
        };
        assert_eq!(plugins, [only]);
        let reader = user(LibraryRole::Read);
        assert!(mc.get_page_plugins("library", &reader).await.is_err());
    }
}

#[cfg(test)]
mod not_installed_tests {
    use std::collections::HashSet;

    use rs_plugin_common_interfaces::PluginType;

    use super::{PluginQuery, lists_not_installed};
    use crate::{plugins::taggers::loaded_plugin, tools::tagging::BuiltinTagger};

    #[test]
    fn a_plugin_with_a_row_is_never_listed_as_not_installed() {
        let plugin = loaded_plugin(BuiltinTagger::WdV3);
        let installed = HashSet::from([plugin.filename.clone()]);
        let none = HashSet::new();
        // The row left out by a library or kind filter does not make it not installed.
        let by_library = PluginQuery {
            library: Some("photos".into()),
            ..Default::default()
        };
        assert!(!lists_not_installed(&by_library, &plugin, &installed));
        assert!(!lists_not_installed(
            &PluginQuery::default(),
            &plugin,
            &installed
        ));
        // With no row: listed, but not among a library's plugins.
        assert!(lists_not_installed(&PluginQuery::default(), &plugin, &none));
        assert!(!lists_not_installed(&by_library, &plugin, &none));
    }

    #[test]
    fn a_kind_filter_lists_the_plugins_of_that_kind() {
        let plugin = loaded_plugin(BuiltinTagger::RamPlus);
        let none = HashSet::new();
        let kind = |kind| PluginQuery {
            kind: Some(kind),
            ..Default::default()
        };
        assert!(lists_not_installed(
            &kind(PluginType::ImageClassification),
            &plugin,
            &none
        ));
        assert!(!lists_not_installed(
            &kind(PluginType::Lookup),
            &plugin,
            &none
        ));
    }
}
