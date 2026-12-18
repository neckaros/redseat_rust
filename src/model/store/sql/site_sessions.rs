//! The sites' sessions (`SiteSessions` table of the server database): one per domain,
//! its cookies as JSON. See `crate::model::site_sessions`.

use rusqlite::params;

use super::Result;
use rs_plugin_common_interfaces::request::RsCookie;

use crate::{domain::blocker::SiteSession, model::store::SqliteStore};

impl SqliteStore {
    /// Every site session, by domain.
    pub async fn get_site_sessions(&self) -> Result<Vec<SiteSession>> {
        let rows = self
            .server_store
            .call(|conn| {
                let mut query = conn.prepare(
                    "SELECT domain, user_agent, cookies, stored FROM SiteSessions ORDER BY domain",
                )?;
                let rows = query.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })?;
                Ok(rows.collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?)
            })
            .await?;
        rows.into_iter()
            .map(|(domain, user_agent, cookies, stored)| {
                Ok(SiteSession {
                    domain,
                    user_agent,
                    cookies: serde_json::from_str::<Vec<RsCookie>>(&cookies)?,
                    stored,
                })
            })
            .collect()
    }

    /// Stores the session, replacing the one of its domain.
    pub async fn upsert_site_session(&self, session: SiteSession) -> Result<()> {
        let cookies = serde_json::to_string(&session.cookies)?;
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO SiteSessions (domain, user_agent, cookies, stored) VALUES (?, ?, ?, ?)
                     ON CONFLICT(domain) DO UPDATE SET user_agent = excluded.user_agent, cookies = excluded.cookies, stored = excluded.stored",
                    params![session.domain, session.user_agent, cookies, session.stored],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Removes the session of the domain: whether there was one.
    pub async fn remove_site_session(&self, domain: &str) -> Result<bool> {
        let domain = domain.to_string();
        let removed = self
            .server_store
            .call(move |conn| {
                Ok(conn.execute("DELETE FROM SiteSessions WHERE domain = ?", [domain])?)
            })
            .await?;
        Ok(removed > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(name: &str) -> RsCookie {
        RsCookie {
            domain: ".a.example".into(),
            name: name.into(),
            value: "v".into(),
            path: "/".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn site_sessions_are_stored_replaced_and_removed() {
        let store = SqliteStore::in_memory("library").await;
        assert!(store.get_site_sessions().await.unwrap().is_empty());

        let first = SiteSession {
            domain: "a.example".into(),
            user_agent: "Agent/1".into(),
            cookies: vec![cookie("one")],
            stored: 1,
        };
        store.upsert_site_session(first.clone()).await.unwrap();
        let other = SiteSession {
            domain: "b.example".into(),
            user_agent: "Agent/2".into(),
            cookies: vec![],
            stored: 2,
        };
        store.upsert_site_session(other.clone()).await.unwrap();
        assert_eq!(
            store.get_site_sessions().await.unwrap(),
            vec![first, other.clone()]
        );

        let replaced = SiteSession {
            domain: "a.example".into(),
            user_agent: "Agent/3".into(),
            cookies: vec![cookie("two"), cookie("three")],
            stored: 3,
        };
        store.upsert_site_session(replaced.clone()).await.unwrap();
        assert_eq!(
            store.get_site_sessions().await.unwrap(),
            vec![replaced, other.clone()]
        );

        assert!(store.remove_site_session("a.example").await.unwrap());
        assert!(!store.remove_site_session("a.example").await.unwrap());
        assert_eq!(store.get_site_sessions().await.unwrap(), vec![other]);
    }
}
