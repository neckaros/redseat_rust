//! The people followed on a lookup plugin (`person_follows`), what each has seen
//! (`person_follow_seen`) and the import queue (`person_queue`). See
//! `model::person_follows`.

use std::collections::HashSet;

use rs_plugin_common_interfaces::RsRequest;
use rs_plugin_common_interfaces::domain::person_follow::{
    PersonFollow, PersonFollowMode, PersonQueued, PersonQueuedContent,
};
use rusqlite::{OptionalExtension, Row, params, params_from_iter};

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

const COLUMNS: &str = "id, person, plugin, created, last_checked, added, failures, last_error, next_check, started, mode";

const QUEUE_COLUMNS: &str =
    "id, person, follow, plugin, key, found, name, thumbnail, date, content, last_error";

fn mode_to_sql(mode: PersonFollowMode) -> &'static str {
    match mode {
        PersonFollowMode::Import => "import",
        PersonFollowMode::Queue => "queue",
    }
}

fn mode_from_sql(mode: &str) -> PersonFollowMode {
    match mode {
        "queue" => PersonFollowMode::Queue,
        _ => PersonFollowMode::Import,
    }
}

/// A queued item's thumbnail: its request as JSON. Items queued before thumbnails were
/// requests hold a plain address: a request for it.
fn thumbnail_from_sql(thumbnail: &str) -> RsRequest {
    serde_json::from_str(thumbnail).unwrap_or_else(|_| RsRequest::from_url(thumbnail))
}

fn thumbnail_to_sql(thumbnail: Option<&RsRequest>) -> rusqlite::Result<Option<String>> {
    thumbnail
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))
}

/// `?, ?, …`: `count` placeholders.
fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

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
                mode: mode_from_sql(&row.get::<_, String>(10)?),
            },
            next_check: row.get(8)?,
            started: row.get(9)?,
        })
    }

    fn row_to_person_queued(row: &Row) -> rusqlite::Result<PersonQueued> {
        let content: String = row.get(9)?;
        let content: PersonQueuedContent = serde_json::from_str(&content).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, error.into())
        })?;
        let thumbnail: Option<String> = row.get(7)?;
        Ok(PersonQueued {
            id: row.get(0)?,
            person: row.get(1)?,
            follow: row.get(2)?,
            plugin: row.get(3)?,
            key: row.get(4)?,
            found: row.get(5)?,
            name: row.get(6)?,
            thumbnail: thumbnail.as_deref().map(thumbnail_from_sql),
            date: row.get(8)?,
            content,
            importing: false,
            last_error: row.get(10)?,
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
                    "INSERT INTO person_follows (id, person, plugin, created, last_checked, added, failures, last_error, next_check, started, mode)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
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
                        started,
                        mode_to_sql(follow.mode)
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

    pub async fn update_person_follow_mode(&self, id: &str, mode: PersonFollowMode) -> Result<()> {
        let id = id.to_string();
        self.connection
            .call(move |conn| {
                conn.execute(
                    "UPDATE person_follows SET mode = ? WHERE id = ?",
                    params![mode_to_sql(mode), id],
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

    /// Queues the items, but those queued already (the same person, plugin and key):
    /// the items queued.
    pub async fn add_person_queued(&self, items: Vec<PersonQueued>) -> Result<Vec<PersonQueued>> {
        let added = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                let mut added = vec![];
                {
                    let mut stmt = tx.prepare(&format!(
                        "INSERT OR IGNORE INTO person_queue ({QUEUE_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
                    ))?;
                    for item in items {
                        let content = serde_json::to_string(&item.content).map_err(|error| {
                            rusqlite::Error::ToSqlConversionFailure(error.into())
                        })?;
                        let inserted = stmt.execute(params![
                            item.id,
                            item.person,
                            item.follow,
                            item.plugin,
                            item.key,
                            item.found,
                            item.name,
                            thumbnail_to_sql(item.thumbnail.as_ref())?,
                            item.date,
                            content,
                            item.last_error
                        ])? > 0;
                        if inserted {
                            added.push(item);
                        }
                    }
                }
                tx.commit()?;
                Ok(added)
            })
            .await?;
        Ok(added)
    }

    /// The queued items of a person, or of everyone, oldest found first.
    pub async fn get_person_queue(&self, person: Option<String>) -> Result<Vec<PersonQueued>> {
        let items = self
            .connection
            .call(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {QUEUE_COLUMNS} FROM person_queue WHERE ?1 IS NULL OR person = ?1 ORDER BY found, rowid"
                ))?;
                let rows = stmt.query_map(params![person], Self::row_to_person_queued)?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await?;
        Ok(items)
    }

    /// The queued items of `ids` there are.
    pub async fn get_person_queued(&self, ids: Vec<String>) -> Result<Vec<PersonQueued>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let items = self
            .connection
            .call(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {QUEUE_COLUMNS} FROM person_queue WHERE id IN ({}) ORDER BY found, rowid",
                    placeholders(ids.len())
                ))?;
                let rows = stmt.query_map(params_from_iter(ids), Self::row_to_person_queued)?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await?;
        Ok(items)
    }

    pub async fn set_person_queued_error(&self, id: &str, error: Option<String>) -> Result<()> {
        let id = id.to_string();
        self.connection
            .call(move |conn| {
                conn.execute(
                    "UPDATE person_queue SET last_error = ? WHERE id = ?",
                    params![error, id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// What is left to import of a queued item, once a part of it was.
    pub async fn set_person_queued_content(
        &self,
        id: &str,
        content: &PersonQueuedContent,
    ) -> Result<()> {
        let id = id.to_string();
        let content = serde_json::to_string(content)?;
        self.connection
            .call(move |conn| {
                conn.execute(
                    "UPDATE person_queue SET content = ? WHERE id = ?",
                    params![content, id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn remove_person_queued(&self, ids: Vec<String>) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.connection
            .call(move |conn| {
                conn.execute(
                    &format!(
                        "DELETE FROM person_queue WHERE id IN ({})",
                        placeholders(ids.len())
                    ),
                    params_from_iter(ids),
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_queued_thumbnail_is_kept_as_a_request() {
        let thumbnail = RsRequest {
            referer: Some("https://site.example/".into()),
            ..RsRequest::from_url("https://images.example/th/a.jpg")
        };
        let stored = thumbnail_to_sql(Some(&thumbnail)).unwrap().unwrap();
        assert_eq!(thumbnail_from_sql(&stored), thumbnail);
        assert_eq!(thumbnail_to_sql(None).unwrap(), None);
        // Queued when thumbnails were addresses.
        assert_eq!(
            thumbnail_from_sql("https://images.example/old.jpg"),
            RsRequest::from_url("https://images.example/old.jpg")
        );
    }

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

    fn queued(id: &str, person: &str, key: &str, found: i64) -> PersonQueued {
        PersonQueued {
            id: id.into(),
            person: person.into(),
            follow: "f1".into(),
            plugin: "instagram".into(),
            key: key.into(),
            found,
            name: Some(format!("post {key}")),
            content: PersonQueuedContent::Requests {
                requests: vec![rs_plugin_common_interfaces::RsRequest {
                    url: key.into(),
                    ..Default::default()
                }],
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_follow_keeps_its_mode() {
        let store = store().await;
        let mut queue = follow("f1", "p1", 1);
        queue.follow.mode = PersonFollowMode::Queue;
        store.add_person_follow(queue).await.unwrap();
        store
            .add_person_follow(follow("f2", "p2", 1))
            .await
            .unwrap();
        let mode = async |id: &str| {
            store
                .get_person_follow(id)
                .await
                .unwrap()
                .unwrap()
                .follow
                .mode
        };
        assert_eq!(mode("f1").await, PersonFollowMode::Queue);
        assert_eq!(mode("f2").await, PersonFollowMode::Import);
        store
            .update_person_follow_mode("f2", PersonFollowMode::Queue)
            .await
            .unwrap();
        assert_eq!(mode("f2").await, PersonFollowMode::Queue);
    }

    #[tokio::test]
    async fn a_queued_item_keeps_what_is_left_to_import() {
        let store = store().await;
        let mut item = queued("q1", "p1", "a", 1);
        item.content = PersonQueuedContent::Requests {
            requests: ["1", "2", "3"]
                .map(|url| rs_plugin_common_interfaces::RsRequest {
                    url: url.into(),
                    ..Default::default()
                })
                .to_vec(),
        };
        store.add_person_queued(vec![item]).await.unwrap();
        let rest = PersonQueuedContent::Requests {
            requests: vec![rs_plugin_common_interfaces::RsRequest {
                url: "3".into(),
                ..Default::default()
            }],
        };
        store.set_person_queued_content("q1", &rest).await.unwrap();
        let stored = store.get_person_queued(vec!["q1".into()]).await.unwrap();
        assert_eq!(stored[0].content, rest);
    }

    #[tokio::test]
    async fn the_queue_holds_each_item_once_until_it_is_removed() {
        let store = store().await;
        let added = store
            .add_person_queued(vec![queued("q1", "p1", "a", 2), queued("q2", "p1", "b", 1)])
            .await
            .unwrap();
        assert_eq!(added.len(), 2);
        // Found again (another id): queued once; another person's is theirs.
        let again = store
            .add_person_queued(vec![queued("q3", "p1", "a", 3), queued("q4", "p2", "a", 3)])
            .await
            .unwrap();
        let ids = |items: &[PersonQueued]| items.iter().map(|i| i.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&again), ["q4"]);

        let all = store.get_person_queue(None).await.unwrap();
        assert_eq!(ids(&all), ["q2", "q1", "q4"]);
        assert_eq!(all[1], queued("q1", "p1", "a", 2));
        assert_eq!(
            store
                .get_person_queue(Some("p2".into()))
                .await
                .unwrap()
                .len(),
            1
        );

        store
            .set_person_queued_error("q1", Some("gone".into()))
            .await
            .unwrap();
        let some = store
            .get_person_queued(vec!["q1".into(), "nope".into()])
            .await
            .unwrap();
        assert_eq!(ids(&some), ["q1"]);
        assert_eq!(some[0].last_error.as_deref(), Some("gone"));

        store
            .remove_person_queued(vec!["q1".into(), "q2".into()])
            .await
            .unwrap();
        assert_eq!(ids(&store.get_person_queue(None).await.unwrap()), ["q4"]);
        store.remove_person("p2".into()).await.unwrap();
        assert!(store.get_person_queue(None).await.unwrap().is_empty());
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
