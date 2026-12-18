use std::str::FromStr;

use rusqlite::{
    OptionalExtension, ToSql, params, params_from_iter,
    types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef},
};

use super::Result;
use crate::{
    domain::credential::Credential,
    model::{credentials::CredentialForUpdate, store::SqliteStore},
};

impl SqliteStore {
    pub async fn get_credentials(&self) -> Result<Vec<Credential>> {
        let row = self.server_store.call( move |conn| {
            let mut query = conn.prepare("SELECT id, name, source, type, login, password, preferences, user_ref, refreshtoken, expires, refused, refused_reason FROM Credentials")?;
            let rows = query.query_map(
            [],
            |row| {
                Ok(Credential {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    source:  row.get(2)?,
                    kind:  row.get(3)?,
                    login:  row.get(4)?,
                    password:  row.get(5)?,
                    settings:  row.get(6)?,
                    user_ref:  row.get(7)?,
                    refresh_token:  row.get(8)?,
                    expires:  row.get(9)?,
                    refused: row.get(10)?,
                    refused_reason: row.get(11)?,
                })
            },
            )?;
            let credentials:Vec<Credential> = rows.collect::<std::result::Result<Vec<Credential>, rusqlite::Error>>()?;
            Ok(credentials)
        }).await?;
        Ok(row)
    }

    pub async fn get_credential(&self, credential_id: &str) -> Result<Option<Credential>> {
        let credential_id = credential_id.to_string();
        let row = self.server_store.call( move |conn| {
            let mut query = conn.prepare("SELECT id, name, source, type, login, password, preferences, user_ref, refreshtoken, expires, refused, refused_reason FROM Credentials WHERE id = ?")?;
            let row = query.query_row(
            [credential_id],
            |row| {
                Ok(Credential {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    source:  row.get(2)?,
                    kind:  row.get(3)?,
                    login:  row.get(4)?,
                    password:  row.get(5)?,
                    settings:  row.get(6)?,
                    user_ref:  row.get(7)?,
                    refresh_token:  row.get(8)?,
                    expires:  row.get(9)?,
                    refused: row.get(10)?,
                    refused_reason: row.get(11)?,
                })
            },
            ).optional()?;
            Ok(row)
        }).await?;
        Ok(row)
    }

    pub async fn update_credentials(
        &self,
        credential_id: &str,
        update: CredentialForUpdate,
    ) -> Result<()> {
        let credential_id = credential_id.to_string();
        self.server_store
            .call(move |conn| {
                let mut columns: Vec<String> = Vec::new();
                let mut values: Vec<Box<dyn ToSql>> = Vec::new();
                super::add_for_sql_update(update.name, "name", &mut columns, &mut values);
                super::add_for_sql_update(update.source, "source", &mut columns, &mut values);
                super::add_for_sql_update(update.login, "login", &mut columns, &mut values);
                super::add_for_sql_update(update.password, "password", &mut columns, &mut values);
                super::add_for_sql_update(
                    update.settings,
                    "preferences",
                    &mut columns,
                    &mut values,
                );
                super::add_for_sql_update(update.user_ref, "user_ref", &mut columns, &mut values);
                super::add_for_sql_update(
                    update.refresh_token,
                    "refreshtoken",
                    &mut columns,
                    &mut values,
                );
                super::add_for_sql_update(update.expires, "expires", &mut columns, &mut values);
                // Changed, so signed in again: plugins may use it.
                columns.push("refused = NULL".to_string());
                columns.push("refused_reason = NULL".to_string());

                values.push(Box::new(credential_id));
                let update_sql =
                    format!("UPDATE Credentials SET {} WHERE id = ?", columns.join(", "));
                conn.execute(&update_sql, params_from_iter(values))?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// The credential is no longer refused (signed in again without changing it: a
    /// site session signing its plugin in). Its value stays.
    pub async fn clear_credential_refused(&self, credential_id: &str) -> Result<()> {
        let credential_id = credential_id.to_string();
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "UPDATE Credentials SET refused = NULL, refused_reason = NULL WHERE id = ?",
                    params![credential_id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// A plugin refused the credential `since` (ms), saying `reason`.
    pub async fn set_credential_refused(
        &self,
        credential_id: &str,
        since: i64,
        reason: String,
    ) -> Result<()> {
        let credential_id = credential_id.to_string();
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "UPDATE Credentials SET refused = ?, refused_reason = ? WHERE id = ?",
                    params![since, reason, credential_id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn add_crendential(&self, credential: Credential) -> Result<()> {
        self.server_store.call( move |conn| {

            conn.execute("INSERT INTO Credentials (id, name, source, type, login, password, preferences, user_ref, refreshtoken, expires)
            VALUES (?, ?, ? ,?, ?, ?, ?, ?, ?, ?)", params![
                credential.id,
                credential.name,
                credential.source,
                credential.kind,
                credential.login,
                credential.password,
                credential.settings,
                credential.user_ref,
                credential.refresh_token,
                credential.expires
            ])?;

            Ok(())
        }).await?;
        Ok(())
    }

    pub async fn remove_credential(&self, credential_id: String) -> Result<()> {
        self.server_store
            .call(move |conn| {
                conn.execute("DELETE FROM Credentials WHERE id = ?", &[&credential_id])?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::RwLock};

    use rs_plugin_common_interfaces::CredentialType;
    use tokio_rusqlite::Connection;

    use crate::{
        domain::credential::Credential,
        model::{
            credentials::CredentialForUpdate,
            store::{SqliteStore, sql::migrate_database},
        },
    };

    async fn store_with_credential() -> SqliteStore {
        let connection = Connection::open_in_memory().await.unwrap();
        migrate_database(&connection).await.unwrap();
        let store = SqliteStore {
            server_store: connection,
            libraries_stores: RwLock::new(HashMap::new()),
        };
        store
            .add_crendential(Credential {
                id: "c".into(),
                name: "Site".into(),
                source: "plugin:site.wasm".into(),
                kind: CredentialType::Token,
                login: None, // A cookies or token credential has no login.
                password: Some("old cookie".into()),
                settings: serde_json::json!({}),
                user_ref: None,
                refresh_token: None,
                expires: None,
                refused: None,
                refused_reason: None,
            })
            .await
            .unwrap();
        store
    }

    fn change(value: serde_json::Value) -> CredentialForUpdate {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    async fn a_credential_refused_stays_so_until_it_is_changed() {
        let store = store_with_credential().await;
        store
            .set_credential_refused("c", 42, "session ended".into())
            .await
            .unwrap();
        let refused = store.get_credential("c").await.unwrap().unwrap();
        assert_eq!(refused.login, None);
        assert_eq!(refused.refused, Some(42));
        assert_eq!(refused.refused_reason.as_deref(), Some("session ended"));
        assert_eq!(store.get_credentials().await.unwrap()[0].refused, Some(42));

        store
            .update_credentials("c", change(serde_json::json!({ "password": "new cookie" })))
            .await
            .unwrap();
        let changed = store.get_credential("c").await.unwrap().unwrap();
        assert_eq!(changed.password.as_deref(), Some("new cookie"));
        assert_eq!(changed.refused, None);
        assert_eq!(changed.refused_reason, None);

        // Any change clears it, even one that changes nothing else.
        store
            .set_credential_refused("c", 43, "again".into())
            .await
            .unwrap();
        store
            .update_credentials("c", change(serde_json::json!({})))
            .await
            .unwrap();
        assert_eq!(
            store.get_credential("c").await.unwrap().unwrap().refused,
            None
        );
    }
}
