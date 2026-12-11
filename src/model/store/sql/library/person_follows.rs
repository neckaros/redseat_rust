//! The people followed on a lookup plugin (`person_follows`) and what each has seen
//! (`person_follow_seen`). See `model::person_follows`.

use std::collections::HashSet;

use rs_plugin_common_interfaces::domain::person_follow::PersonFollow;
use rusqlite::{OptionalExtension, Row, params};

use super::{Result, SqliteLibraryStore};

/// A follow as stored: with when it is due and whether it has started.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredPersonFollow {
    pub follow: PersonFollow,
    /// When the next check is due (ms).
    pub next_check: i64,
    /// A check has recorded what the plugin found when it was followed.
    pub started: bool,
}

/// What a check changes of a follow.
#[derive(Debug, Clone, Default)]
pub struct PersonFollowCheck {
    pub last_checked: i64,
    pub next_check: i64,
    pub started: bool,
    /// Medias added by this check.
    pub added: u32,
    pub failures: u32,
    pub last_error: Option<String>,
}

const COLUMNS: &str =
    "id, person, plugin, created, last_checked, added, failures, last_error, next_check, started";

impl SqliteLibraryStore {
    fn row_to_person_follow(row: &Row) -> rusqlite::Result<StoredPersonFollow> {
        Ok(StoredPersonFollow {
            follow: PersonFollow {
                id: row.get(0)?,
                person: row.get(1)?,
                plugin: row.get(2)?,
                created: row.get(3)?,
                last_checked: row.get(4)?,
                added: row.get(5)?,
                failures: row.get(6)?,
                last_error: row.get(7)?,
            },
            next_check: row.get(8)?,
            started: row.get(9)?,
        })
    }

    /// The follows of a person, or of everyone.
    pub async fn get_person_follows(
        &self,
        person: Option<String>,
    ) -> Result<Vec<StoredPersonFollow>> {
        let follows = self
            .connection
            .call(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {COLUMNS} FROM person_follows WHERE ?1 IS NULL OR person = ?1 ORDER BY created"
                ))?;
                let rows = stmt.query_map(params![person], Self::row_to_person_follow)?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await?;
        Ok(follows)
    }

    pub async fn get_person_follow(&self, id: &str) -> Result<Option<StoredPersonFollow>> {
        let id = id.to_string();
        let follow = self
            .connection
            .call(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {COLUMNS} FROM person_follows WHERE id = ?"
                ))?;
                Ok(stmt
                    .query_row(params![id], Self::row_to_person_follow)
                    .optional()?)
            })
            .await?;
        Ok(follow)
    }

    /// The follows due at `now` (ms), the most overdue first.
    pub async fn get_due_person_follows(&self, now: i64) -> Result<Vec<StoredPersonFollow>> {
        let follows = self
            .connection
            .call(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {COLUMNS} FROM person_follows WHERE next_check <= ? ORDER BY next_check"
                ))?;
                let rows = stmt.query_map(params![now], Self::row_to_person_follow)?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await?;
        Ok(follows)
    }

    /// Adds the follow, unless the person is already followed on its plugin: the follow
    /// stored, and whether it is the one added.
    pub async fn add_person_follow(
        &self,
        stored: StoredPersonFollow,
    ) -> Result<(StoredPersonFollow, bool)> {
        let added = self
            .connection
            .call(move |conn| {
                let StoredPersonFollow {
                    follow,
                    next_check,
                    started,
                } = stored;
                let inserted = conn.execute(
                    "INSERT INTO person_follows (id, person, plugin, created, last_checked, added, failures, last_error, next_check, started)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                     ON CONFLICT (person, plugin) DO NOTHING",
                    params![
                        follow.id,
                        follow.person,
                        follow.plugin,
                        follow.created,
                        follow.last_checked,
                        follow.added,
                        follow.failures,
                        follow.last_error,
                        next_check,
                        started
                    ],
                )? > 0;
                let stored = conn.query_row(
                    &format!("SELECT {COLUMNS} FROM person_follows WHERE person = ? AND plugin = ?"),
                    params![follow.person, follow.plugin],
                    Self::row_to_person_follow,
                )?;
                Ok((stored, inserted))
            })
            .await?;
        Ok(added)
    }

    /// Records a check: `check.added` adds to the medias it added so far.
    pub async fn update_person_follow_check(
        &self,
        id: &str,
        check: PersonFollowCheck,
    ) -> Result<()> {
        let id = id.to_string();
        self.connection
            .call(move |conn| {
                conn.execute(
                    "UPDATE person_follows SET last_checked = ?, next_check = ?, started = ?, added = added + ?, failures = ?, last_error = ? WHERE id = ?",
                    params![
                        check.last_checked,
                        check.next_check,
                        check.started,
                        check.added,
                        check.failures,
                        check.last_error,
                        id
                    ],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn remove_person_follow(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        self.connection
            .call(move |conn| {
                conn.execute(
                    "DELETE FROM person_follow_seen WHERE follow = ?",
                    params![id],
                )?;
                conn.execute("DELETE FROM person_follows WHERE id = ?", params![id])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Which of `keys` the follow has seen.
    pub async fn get_person_follow_seen(
        &self,
        id: &str,
        keys: Vec<String>,
    ) -> Result<HashSet<String>> {
        let id = id.to_string();
        let seen = self
            .connection
            .call(move |conn| {
                let mut stmt =
                    conn.prepare("SELECT 1 FROM person_follow_seen WHERE follow = ? AND key = ?")?;
                let mut seen = HashSet::new();
                for key in keys {
                    if stmt.exists(params![id, key])? {
                        seen.insert(key);
                    }
                }
                Ok(seen)
            })
            .await?;
        Ok(seen)
    }

    pub async fn add_person_follow_seen(&self, id: &str, keys: Vec<String>) -> Result<()> {
        let id = id.to_string();
        self.connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                {
                    let mut stmt = tx.prepare(
                        "INSERT OR IGNORE INTO person_follow_seen (follow, key) VALUES (?, ?)",
                    )?;
                    for key in keys {
                        stmt.execute(params![id, key])?;
                    }
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn store() -> SqliteLibraryStore {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn follow(id: &str, person: &str, next_check: i64) -> StoredPersonFollow {
        StoredPersonFollow {
            follow: PersonFollow {
                id: id.into(),
                person: person.into(),
                plugin: "instagram".into(),
                created: 1,
                ..Default::default()
            },
            next_check,
            started: false,
        }
    }

    #[tokio::test]
    async fn follows_are_due_checked_and_remember_what_they_saw() {
        let store = store().await;
        store
            .add_person_follow(follow("f1", "p1", 100))
            .await
            .unwrap();
        store
            .add_person_follow(follow("f2", "p2", 50))
            .await
            .unwrap();

        // Following them again on the same plugin keeps the follow there is.
        let (again, added) = store
            .add_person_follow(follow("f3", "p1", 1))
            .await
            .unwrap();
        assert!(!added);
        assert_eq!(again.follow.id, "f1");

        let due = store.get_due_person_follows(100).await.unwrap();
        assert_eq!(
            due.iter().map(|f| f.follow.id.as_str()).collect::<Vec<_>>(),
            ["f2", "f1"]
        );
        assert!(store.get_due_person_follows(10).await.unwrap().is_empty());

        store
            .update_person_follow_check(
                "f1",
                PersonFollowCheck {
                    last_checked: 100,
                    next_check: 1000,
                    started: true,
                    added: 2,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .update_person_follow_check(
                "f1",
                PersonFollowCheck {
                    last_checked: 1000,
                    next_check: 2000,
                    started: true,
                    added: 1,
                    failures: 1,
                    last_error: Some("429".into()),
                },
            )
            .await
            .unwrap();
        let f1 = store.get_person_follow("f1").await.unwrap().unwrap();
        assert_eq!(f1.follow.added, 3);
        assert_eq!(f1.follow.last_checked, Some(1000));
        assert_eq!(f1.follow.last_error.as_deref(), Some("429"));
        assert!(f1.started);
        assert_eq!(
            store
                .get_person_follows(Some("p1".into()))
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(store.get_person_follows(None).await.unwrap().len(), 2);

        store
            .add_person_follow_seen("f1", vec!["a".into(), "b".into(), "a".into()])
            .await
            .unwrap();
        let seen = store
            .get_person_follow_seen("f1", vec!["a".into(), "c".into()])
            .await
            .unwrap();
        assert_eq!(seen, HashSet::from(["a".to_string()]));

        store.remove_person_follow("f1").await.unwrap();
        assert!(store.get_person_follow("f1").await.unwrap().is_none());
        assert!(
            store
                .get_person_follow_seen("f1", vec!["a".into()])
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_person_deleted_takes_their_follows() {
        let store = store().await;
        store
            .add_person_follow(follow("f1", "p1", 1))
            .await
            .unwrap();
        store
            .add_person_follow_seen("f1", vec!["a".into()])
            .await
            .unwrap();
        store.remove_person("p1".into()).await.unwrap();
        assert!(store.get_person_follows(None).await.unwrap().is_empty());
        assert!(
            store
                .get_person_follow_seen("f1", vec!["a".into()])
                .await
                .unwrap()
                .is_empty()
        );
    }
}
