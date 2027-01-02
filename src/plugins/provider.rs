use extism::{FromBytesOwned, convert::Json};
use rs_plugin_common_interfaces::{
    PluginType, RsPluginRequest,
    provider::{RsProviderAddRequest, RsProviderAddResponse, RsProviderEntry, RsProviderPath},
    request::RsRequest,
};
use serde::Serialize;

use crate::{
    Error,
    domain::{
        library::LibraryStorage,
        plugin::{LoadedPlugin, PluginWithCredential},
    },
    error::RsResult,
    model::blockers::plugin_need,
    plugins::sources::error::SourcesError,
};

use super::{PluginManager, plugin_call_error};

/// A provider plugin's error. Plugins answer 404 when the file is not on the storage.
fn provider_call_error(plugin: &str, function: &str, error: (extism::Error, i32)) -> Error {
    match error {
        (message, 404) => {
            SourcesError::NotFound(Some(format!("{plugin} {function}: {message}"))).into()
        }
        error => plugin_call_error(plugin, function, error),
    }
}

impl PluginManager {
    /// The loaded plugin behind `plugin_with_creds`, when it is a provider, to call
    /// with its credential.
    async fn provider_plugin(
        &self,
        plugin_with_creds: &PluginWithCredential,
    ) -> RsResult<LoadedPlugin> {
        let plugin = self
            .plugin_for_call(plugin_with_creds)
            .await
            .ok_or_else(|| {
                Error::ModelNotFound(format!(
                    "provider plugin {} ({})",
                    plugin_with_creds.plugin.name, plugin_with_creds.plugin.path
                ))
            })?;
        if !plugin.infos.capabilities.contains(&PluginType::Provider) {
            return Err(Error::ModelNotFound(format!(
                "provider plugin {}",
                plugin.filename
            )));
        }
        Ok(plugin)
    }

    /// Calls the provider export `function` with `request`, the plugin's settings and its
    /// credential.
    async fn call_provider<R, O>(
        &self,
        function: &'static str,
        request: R,
        plugin_with_creds: &PluginWithCredential,
    ) -> RsResult<O>
    where
        R: Serialize + Send + 'static,
        O: FromBytesOwned + Send + 'static,
    {
        let plugin = self.provider_plugin(plugin_with_creds).await?;
        let call_object = RsPluginRequest {
            request,
            plugin_settings: serde_json::to_value(&plugin_with_creds.plugin.settings)?,
            credential: plugin_with_creds.credential.clone().map(|c| c.into()),
        };
        plugin
            .call_get_error_code::<Json<RsPluginRequest<R>>, O>(function, Json(call_object))
            .await
            .map_err(|error| {
                // A sign-in or a check its gate opened (or answered): the work waits on it.
                let credential = plugin_with_creds.credential.as_ref().map(|c| c.id.as_str());
                let need = plugin_need(
                    &plugin_with_creds.plugin.id,
                    credential,
                    error.1,
                    &error.0.to_string(),
                );
                match need {
                    Some(need) => crate::model::error::Error::Blocked(need).into(),
                    None => provider_call_error(&plugin.infos.name, function, error),
                }
            })
    }

    pub async fn provider_get_file(
        &self,
        path: RsProviderPath,
        plugin_with_creds: &PluginWithCredential,
    ) -> RsResult<RsRequest> {
        let Json(request) = self
            .call_provider("download_request", path, plugin_with_creds)
            .await?;
        Ok(request)
    }

    pub async fn provider_upload_file_request(
        &self,
        request: RsProviderAddRequest,
        plugin_with_creds: &PluginWithCredential,
    ) -> RsResult<RsProviderAddResponse> {
        let Json(response) = self
            .call_provider("upload_request", request, plugin_with_creds)
            .await?;
        Ok(response)
    }

    pub async fn provider_upload_parse_response(
        &self,
        response: String,
        plugin_with_creds: &PluginWithCredential,
    ) -> RsResult<RsProviderEntry> {
        let Json(entry) = self
            .call_provider("upload_response", response, plugin_with_creds)
            .await?;
        Ok(entry)
    }

    /// Fails with `SourcesError::NotFound` when the file is already gone.
    pub async fn provider_remove_file(
        &self,
        path: RsProviderPath,
        plugin_with_creds: &PluginWithCredential,
    ) -> RsResult<()> {
        self.call_provider("remove_file", path, plugin_with_creds)
            .await
    }

    /// Space of the storage behind a provider plugin, from its optional `storage_info`
    /// export. `None` when the plugin does not export it.
    pub async fn provider_storage(
        &self,
        path: RsProviderPath,
        plugin_with_creds: &PluginWithCredential,
    ) -> RsResult<Option<LibraryStorage>> {
        let plugin = self.provider_plugin(plugin_with_creds).await?;
        if !plugin.function_exists("storage_info").await {
            return Ok(None);
        }
        let Json(storage) = self
            .call_provider("storage_info", path, plugin_with_creds)
            .await?;
        Ok(Some(storage))
    }

    /// What is in the folder `root` of the storage, from the optional `list_path` export of
    /// the plugin, which takes the folder as its `source`.
    pub async fn provider_list(
        &self,
        root: &str,
        plugin_with_creds: &PluginWithCredential,
    ) -> RsResult<Vec<RsProviderEntry>> {
        let plugin = self.provider_plugin(plugin_with_creds).await?;
        if !plugin.function_exists("list_path").await {
            return Err(Error::NotImplemented(format!(
                "{} can't list the files of its storage",
                plugin.infos.name
            )));
        }
        let path = RsProviderPath {
            root: Some(root.to_string()),
            source: root.to_string(),
        };
        let Json(entries) = self
            .call_provider("list_path", path, plugin_with_creds)
            .await?;
        Ok(entries)
    }

    pub async fn provider_info_file(
        &self,
        path: RsProviderPath,
        plugin_with_creds: &PluginWithCredential,
    ) -> RsResult<RsProviderEntry> {
        let Json(entry) = self
            .call_provider("file_info", path, plugin_with_creds)
            .await?;
        Ok(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::provider_call_error;
    use crate::Error;
    use crate::plugins::sources::{error::SourcesError, is_missing_file_error};

    #[test]
    fn provider_errors_keep_not_found_and_timeouts() {
        let missing = provider_call_error(
            "pcloud",
            "remove_file",
            (
                extism::Error::msg("Error deleting file: File not found."),
                404,
            ),
        );
        assert!(matches!(
            &missing,
            Error::Source(SourcesError::NotFound(Some(message)))
                if message == "pcloud remove_file: Error deleting file: File not found."
        ));
        assert!(is_missing_file_error(&missing));

        assert!(matches!(
            provider_call_error("pcloud", "file_info", (extism::Error::msg("timeout"), 504)),
            Error::PluginTimeout(_, _)
        ));
        assert!(matches!(
            provider_call_error("pcloud", "upload_request", (extism::Error::msg("Over quota"), 507)),
            Error::PluginError(507, message) if message == "Over quota"
        ));
    }
}
