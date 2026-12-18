//! The open blockers (`Blockers` table of the server database): one per need, its need
//! and its waiting work as JSON. See `crate::model::blockers`.

use rusqlite::params;

use super::Result;

use crate::{
    model::{
        blockers::{StoredBlocker, Waiting, need_key},
        store::SqliteStore,
    },
    tools::log::{LogServiceType, log_error},
};

impl SqliteStore {
    /// Every open blocker, oldest first.
    pub async fn get_blockers(&self) -> Result<Vec<StoredBlocker>> {
        let rows = self
            .server_store
            .call(|conn| {
                let mut query = conn.prepare(
                    "SELECT id, need, opened, waiting FROM Blockers ORDER BY opened, id",
                )?;
                let rows = query.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?;
                Ok(rows.collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?)
            })
            .await?;
        // A row that can't be read (written by another version) is left out: the server
        // starts all the same.
        Ok(rows
            .into_iter()
            .filter_map(|(id, need, opened, waiting)| {
                let read = serde_json::from_str(&need).and_then(|need| {
                    Ok(StoredBlocker {
                        id: id.clone(),
                        need,
                        opened,
                        waiting: serde_json::from_str::<Vec<Waiting>>(&waiting)?,
                    })
                });
                read.map_err(|error| {
                    log_error(
                        LogServiceType::Plugin,
                        format!("The stored blocker {id} can't be read, left out: {error}"),
                    )
                })
                .ok()
            })
            .collect())
    }

    /// Stores the blocker as it is now, replacing it (and any other of its need).
    pub async fn upsert_blocker(&self, blocker: &StoredBlocker) -> Result<()> {
        let key = need_key(&blocker.need);
        let need = serde_json::to_string(&blocker.need)?;
        let waiting = serde_json::to_string(&blocker.waiting)?;
        let (id, opened) = (blocker.id.clone(), blocker.opened);
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO Blockers (id, need_key, need, opened, waiting) VALUES (?, ?, ?, ?, ?)",
                    params![id, key, need, opened, waiting],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Removes the blocker: whether there was one.
    pub async fn remove_blocker(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        let removed = self
            .server_store
            .call(move |conn| Ok(conn.execute("DELETE FROM Blockers WHERE id = ?", [id])?))
            .await?;
        Ok(removed > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::blocker::{BlockedWork, BlockedWorkKind, BlockerNeed},
        model::blockers::BlockedJob,
    };

    fn verify(id: &str, domain: &str, opened: i64) -> StoredBlocker {
        StoredBlocker {
            id: id.into(),
            need: BlockerNeed::Verify {
                domain: domain.into(),
                url: format!("https://{domain}/check"),
            },
            opened,
            waiting: vec![],
        }
    }

    #[tokio::test]
    async fn blockers_are_stored_replaced_and_removed() {
        let store = SqliteStore::in_memory("library").await;
        assert!(store.get_blockers().await.unwrap().is_empty());

        let mut first = verify("b1", "a.example", 1);
        store.upsert_blocker(&first).await.unwrap();
        let second = verify("b2", "b.example", 2);
        store.upsert_blocker(&second).await.unwrap();
        assert_eq!(
            store.get_blockers().await.unwrap(),
            vec![first.clone(), second.clone()]
        );

        first.waiting.push(Waiting {
            work: BlockedWork {
                kind: BlockedWorkKind::QueueImport,
                library: Some("library".into()),
                name: Some("A post".into()),
            },
            job: BlockedJob::QueueImport {
                library: "library".into(),
                item: "q1".into(),
            },
        });
        store.upsert_blocker(&first).await.unwrap();
        assert_eq!(
            store.get_blockers().await.unwrap(),
            vec![first.clone(), second.clone()]
        );

        // Another blocker of the same need replaces the one stored.
        let again = verify("b3", "a.example", 3);
        store.upsert_blocker(&again).await.unwrap();
        assert_eq!(
            store.get_blockers().await.unwrap(),
            vec![second.clone(), again.clone()]
        );

        // A row another version wrote, that can't be read, is left out.
        store
            .server_store
            .call(|conn| {
                conn.execute(
                    "INSERT INTO Blockers (id, need_key, need, opened, waiting) VALUES ('b4', 'verify:c.example', '{\"type\":\"verify\",\"domain\":\"c.example\",\"url\":\"https://c.example/\"}', 4, '[{\"job\":{\"type\":\"download\",\"user\":\"ServerAdmin\"}}]')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(
            store.get_blockers().await.unwrap(),
            vec![second.clone(), again.clone()]
        );
        store.remove_blocker("b4").await.unwrap();

        assert!(store.remove_blocker("b3").await.unwrap());
        assert!(!store.remove_blocker("b3").await.unwrap());
        assert_eq!(store.get_blockers().await.unwrap(), vec![second]);
    }
}
