use std::str::FromStr;

use crate::{
    domain::plugin::{Plugin, PluginForInsert, PluginForUpdate, PluginSettings},
    model::{
        error::Error,
        plugins::PluginQuery,
        store::{
            SqliteStore, from_comma_separated, to_comma_separated, to_comma_separated_optional,
        },
    },
    plugins::sources::error::SourcesError,
    tools::array_tools::replace_add_remove_from_array,
};

use super::{QueryBuilder, QueryWhereType, Result};
use rusqlite::{
    OptionalExtension, Row, ToSql, params, params_from_iter,
    types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef},
};

use rs_plugin_common_interfaces::{CustomParam, CustomParamTypes, PluginType};
use std::collections::HashMap;

// endregion: ---

// region:    --- plugin Settings

// endregion:    ---

/// Serialize params to DB: store only name → value mapping
fn params_to_json(params: &[CustomParam]) -> Option<String> {
    if params.is_empty() {
        None
    } else {
        let map: HashMap<&str, &CustomParamTypes> =
            params.iter().map(|p| (p.name.as_str(), &p.param)).collect();
        serde_json::to_string(&map).ok()
    }
}

/// Deserialize params from DB: reconstruct partial CustomParam (name + value only)
fn params_from_json(json: Option<String>) -> Vec<CustomParam> {
    json.and_then(|s| serde_json::from_str::<HashMap<String, CustomParamTypes>>(&s).ok())
        .map(|map| {
            map.into_iter()
                .map(|(name, param)| CustomParam {
                    name,
                    param,
                    description: None,
                    required: false,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Convert optional params update to JSON for DB storage
fn params_to_json_optional(params: Option<Vec<CustomParam>>) -> Option<String> {
    params.and_then(|p| params_to_json(&p))
}

impl SqliteStore {
    fn row_to_plugin(row: &Row) -> rusqlite::Result<Plugin> {
        Ok(Plugin {
            id: row.get(0)?,
            name: row.get(1)?,
            path: row.get(2)?,
            capabilities: from_comma_separated(row.get(3)?),
            settings: row.get(4)?,
            libraries: from_comma_separated(row.get(5)?),
            credential: row.get(6)?,
            credential_type: row.get(7)?,
            description: row.get(8)?,
            version: row.get(9)?,
            repo: row.get(10)?,
            repov: row.get(11)?,
            params: params_from_json(row.get(12)?),
            installed: true,
            ..Default::default()
        })
    }
    pub async fn get_plugin(&self, plugin_id: &str) -> Result<Option<Plugin>> {
        let plugin_id = plugin_id.to_string();
        let row = self.server_store.call( move |conn| {
                let row = conn.query_row(
                "SELECT id, name, path, kind, settings, libraries, credential, credtype, desc, version, repo, repov, params FROM plugins WHERE id = ?1",
                [&plugin_id],
                Self::row_to_plugin,
                ).optional()?;

                Ok(row)
        }).await?;
        Ok(row)
    }

    pub async fn get_plugins(&self, query: PluginQuery) -> Result<Vec<Plugin>> {
        let row = self.server_store.call( move |conn| {

            let mut where_query = QueryBuilder::new();
            if let Some(q) = &query.kind {
                where_query.add_where(super::QueryWhereType::SeparatedContain("kind", ",".to_string(), q));
            }
            if let Some(q) = &query.library {
                where_query.add_where(super::QueryWhereType::SeparatedContain("libraries", ",".to_string(), q));
            }

            let mut query = conn.prepare(&format!("SELECT id, name, path, kind, settings, libraries, credential, credtype, desc, version, repo, repov, params FROM plugins
            {}", where_query.format()))?;
            //println!("query {:?}", query.expanded_sql());
            let rows = query.query_map(
            where_query.values(),
            Self::row_to_plugin,
            )?;
            let libraries:Vec<Plugin> = rows.collect::<std::result::Result<Vec<Plugin>, rusqlite::Error>>()?;
            Ok(libraries)
        }).await?;
        Ok(row)
    }

    pub async fn remove_plugin(&self, plugin_id: String) -> Result<()> {
        self.server_store
            .call(move |conn| {
                conn.execute("DELETE FROM plugins WHERE id = ?", [&plugin_id])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn add_plugin(&self, plugin: PluginForInsert) -> Result<()> {
        self.server_store.call( move |conn| {

            conn.execute("INSERT INTO plugins (id, name, path, kind, settings, libraries, credential, credtype, desc, version, repo, repov, params)
            VALUES (?, ?, ? ,?, ?, ?, ?, ?, ?, ?, ? ,?, ?)", params![
                plugin.id,
                plugin.plugin.name,
                plugin.plugin.path,
                to_comma_separated(plugin.plugin.capabilities),
                plugin.plugin.settings,
                to_comma_separated(plugin.plugin.libraries),
                plugin.plugin.credential,
                plugin.plugin.credential_type,
                plugin.plugin.description,
                plugin.plugin.version,
                plugin.plugin.repo,
                plugin.plugin.repov,
                params_to_json(&plugin.plugin.params),
            ])?;

            Ok(())
        }).await?;
        Ok(())
    }

    pub async fn update_plugin(&self, plugin_id: &str, update: PluginForUpdate) -> Result<()> {
        let plugin_id = plugin_id.to_string();
        let existing = self.get_plugin(&plugin_id).await?.ok_or_else(|| {
            SourcesError::UnableToFindPlugin(plugin_id.to_string(), "update_media".to_string())
        })?;
        self.server_store
            .call(move |conn| {
                let mut where_query = QueryBuilder::new();

                where_query.add_update(&update.name, "name");
                where_query.add_update(&update.path, "path");
                where_query.add_update(&update.description, "desc");
                where_query.add_update(&update.version, "version");
                where_query.add_update(&update.credential_type, "credtype");
                where_query.add_update(&update.settings, "settings");
                where_query.add_update(&update.credential, "credential");
                where_query.add_update(&update.repo, "repo");
                where_query.add_update(&update.repov, "repov");

                let capa = to_comma_separated_optional(update.capabilities);
                where_query.add_update(&capa, "kind");

                let params_json = params_to_json_optional(update.params);
                where_query.add_update(&params_json, "params");

                where_query.add_update(&update.credential, "credential");

                if update.remove_credential {
                    where_query.add_nullify("credential");
                }

                //println!("{:?}", update);
                let libraries = replace_add_remove_from_array(
                    Some(existing.libraries.clone()),
                    update.libraries,
                    update.add_libraries,
                    update.remove_libraries,
                );
                let v = to_comma_separated_optional(libraries);
                where_query.add_update(&v, "libraries");

                where_query.add_where(QueryWhereType::Equal("id", &plugin_id));
                if !where_query.columns_update.is_empty() {
                    let update_sql = format!(
                        "UPDATE plugins SET {} {}",
                        where_query.format_update(),
                        where_query.format()
                    );
                    conn.execute(&update_sql, where_query.values())?;
                }
                Ok(())
            })
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::RwLock};

    use rs_plugin_common_interfaces::PluginType;

    use crate::{
        domain::plugin::{PluginForAdd, PluginForInsert, PluginForUpdate},
        model::{
            plugins::{PluginQuery, taggers::TaggingModel},
            store::{SqliteStore, sql::migrate_database},
        },
        plugins::taggers::loaded_plugin,
        tools::tagging::BuiltinTagger,
    };

    /// Installed and given a library, a built-in tagger's row is what the media
    /// prediction finds for that library, and it runs the built-in.
    #[tokio::test]
    async fn a_builtin_assigned_to_a_library() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        migrate_database(&connection).await.unwrap();
        let store = SqliteStore {
            server_store: connection,
            libraries_stores: RwLock::new(HashMap::new()),
        };
        let tagger = BuiltinTagger::RamPlus;
        store
            .add_plugin(PluginForInsert {
                id: "ram".into(),
                plugin: PluginForAdd::from(&loaded_plugin(tagger)),
            })
            .await
            .unwrap();
        let query = |library: &str| PluginQuery {
            kind: Some(PluginType::ImageClassification),
            library: Some(library.to_string()),
            ..Default::default()
        };
        assert!(store.get_plugins(query("photos")).await.unwrap().is_empty());

        store
            .update_plugin(
                "ram",
                PluginForUpdate {
                    add_libraries: Some(vec!["photos".into()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let found = store.get_plugins(query("photos")).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            TaggingModel::of_plugin(&found[0], std::path::Path::new("plugins")),
            TaggingModel::Builtin(tagger)
        );
        assert!(store.get_plugins(query("other")).await.unwrap().is_empty());
    }
}
