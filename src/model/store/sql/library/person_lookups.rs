//! What lookup plugins found of people, kept for a while (`person_lookups`). See
//! `model::person_lookups`.

use std::collections::HashSet;

use rs_plugin_common_interfaces::RsRequest;
use rusqlite::{OptionalExtension, params};

use super::{Result, SqliteLibraryStore};

/// A page of results of one plugin, as stored.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StoredPersonLookup {
    pub id: String,
    pub person: String,
    pub plugin: String,
    /// When the read started (ms); not stored.
    pub asked: i64,
    /// When the plugin was read (ms).
    pub checked: i64,
    /// The results as JSON.
    pub results: String,
    /// The ids of the pictures the results show.
    pub pictures: Vec<String>,
}

impl SqliteLibraryStore {
    /// The results kept as `id`, read from their plugin at `since` (ms) or later.
    pub async fn get_person_lookup(&self, id: &str, since: i64) -> Result<Option<String>> {
        let id = id.to_string();
        let results = self
            .connection
            .call(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT results FROM person_lookups WHERE id = ? AND checked >= ?",
                        params![id, since],
                        |row| row.get(0),
                    )
                    .optional()?)
            })
            .await?;
        Ok(results)
    }

    /// Keeps the results in place of those of the same id. A `first` page drops the
    /// plugin's other pages of the person: they follow the first page there was. Another
    /// page isn't kept when the plugin was read again meanwhile: it may follow the
    /// first page before.
    pub async fn save_person_lookup(&self, lookup: StoredPersonLookup, first: bool) -> Result<()> {
        self.connection
            .call(move |conn| {
                let pictures = serde_json::to_string(&lookup.pictures)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
                let tx = conn.transaction()?;
                if first {
                    tx.execute(
                        "DELETE FROM person_lookups WHERE person = ? AND plugin = ?",
                        params![lookup.person, lookup.plugin],
                    )?;
                } else if tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM person_lookups WHERE person = ? AND plugin = ? AND checked > ?)",
                    params![lookup.person, lookup.plugin, lookup.asked],
                    |row| row.get(0),
                )? {
                    return Ok(());
                }
                tx.execute(
                    "INSERT OR REPLACE INTO person_lookups (id, person, plugin, checked, results, pictures) VALUES (?, ?, ?, ?, ?, ?)",
                    params![
                        lookup.id,
                        lookup.person,
                        lookup.plugin,
                        lookup.checked,
                        lookup.results,
                        pictures
                    ],
                )?;
                tx.commit()?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Drops what is kept of results read again that can't be kept: as
    /// [`Self::save_person_lookup`], the plugin's other pages too for a `first` page.
    pub async fn remove_person_lookup(
        &self,
        lookup: StoredPersonLookup,
        first: bool,
    ) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute(
                    "DELETE FROM person_lookups WHERE id = ?1 OR (?2 AND person = ?3 AND plugin = ?4)",
                    params![lookup.id, first, lookup.person, lookup.plugin],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Changes the results kept that show the picture `picture` (an id the server gives,
    /// see `model::person_lookups`): `update` answers their new JSON, `None` to leave
    /// them as they are.
    pub async fn update_person_lookups_showing(
        &self,
        picture: &str,
        update: impl Fn(&str) -> Option<String> + Send + 'static,
    ) -> Result<()> {
        // A picture's id is hexadecimal: nothing in it means anything to LIKE.
        let pattern = format!("%\"{picture}\"%");
        self.connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                let rows: Vec<(String, String)> = tx
                    .prepare("SELECT id, results FROM person_lookups WHERE pictures LIKE ?")?
                    .query_map([&pattern], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                for (id, results) in rows {
                    if let Some(results) = update(&results) {
                        tx.execute(
                            "UPDATE person_lookups SET results = ? WHERE id = ?",
                            params![results, id],
                        )?;
                    }
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Drops the results read before `since` (ms).
    pub async fn remove_person_lookups_before(&self, since: i64) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute(
                    "DELETE FROM person_lookups WHERE checked < ?",
                    params![since],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// The ids of the pictures in use: those of the results kept and of the items
    /// waiting in the import queue.
    pub async fn get_person_lookup_pictures(&self) -> Result<HashSet<String>> {
        let pictures = self
            .connection
            .call(move |conn| {
                let mut pictures = HashSet::new();
                let mut stmt = conn.prepare("SELECT pictures FROM person_lookups")?;
                for ids in stmt.query_map([], |row| row.get::<_, String>(0))? {
                    let ids: Vec<String> = serde_json::from_str(&ids?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            error.into(),
                        )
                    })?;
                    pictures.extend(ids);
                }
                let mut stmt =
                    conn.prepare("SELECT thumbnail FROM person_queue WHERE thumbnail IS NOT NULL")?;
                for thumbnail in stmt.query_map([], |row| row.get::<_, String>(0))? {
                    // Queued when thumbnails were addresses: no picture kept.
                    let thumbnail = serde_json::from_str::<RsRequest>(&thumbnail?).ok();
                    pictures.extend(thumbnail.and_then(|thumbnail| thumbnail.saved_picture));
                }
                Ok(pictures)
            })
            .await?;
        Ok(pictures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rs_plugin_common_interfaces::domain::person_follow::PersonQueued;

    async fn store() -> SqliteLibraryStore {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn lookup(id: &str, plugin: &str, checked: i64) -> StoredPersonLookup {
        StoredPersonLookup {
            id: id.into(),
            person: "p1".into(),
            plugin: plugin.into(),
            asked: checked,
            checked,
            results: format!("\"{id} at {checked}\""),
            pictures: vec![format!("picture-{id}")],
        }
    }

    #[tokio::test]
    async fn results_are_kept_for_a_while_and_a_new_first_page_drops_the_others() {
        let store = store().await;
        for (id, plugin, first) in [
            ("page1", "a", true),
            ("page2", "a", false),
            ("other", "b", true),
        ] {
            let lookup = lookup(id, plugin, 100);
            store.save_person_lookup(lookup, first).await.unwrap();
        }
        let kept = async |id: &str, since| store.get_person_lookup(id, since).await.unwrap();
        assert_eq!(kept("page1", 100).await.unwrap(), "\"page1 at 100\"");
        assert!(kept("page2", 100).await.is_some());
        assert!(kept("page1", 101).await.is_none());

        let again = lookup("page1", "a", 200);
        store.save_person_lookup(again, true).await.unwrap();
        assert_eq!(kept("page1", 0).await.unwrap(), "\"page1 at 200\"");
        assert!(kept("page2", 0).await.is_none());
        assert!(kept("other", 0).await.is_some());

        store.remove_person_lookups_before(200).await.unwrap();
        assert!(kept("other", 0).await.is_none());
        store.remove_person("p1".into()).await.unwrap();
        assert!(kept("page1", 0).await.is_none());
    }

    #[tokio::test]
    async fn a_page_read_while_the_first_was_read_again_is_not_kept() {
        let store = store().await;
        let first = lookup("page1", "a", 100);
        store.save_person_lookup(first, true).await.unwrap();
        let again = lookup("page1", "a", 200);
        store.save_person_lookup(again, true).await.unwrap();
        for (asked, kept) in [(150, false), (200, true)] {
            let page = StoredPersonLookup {
                asked,
                ..lookup("page2", "a", 300)
            };
            store.save_person_lookup(page, false).await.unwrap();
            let page2 = store.get_person_lookup("page2", 0).await.unwrap();
            assert_eq!(page2.is_some(), kept, "asked at {asked}");
        }
    }

    #[tokio::test]
    async fn a_first_page_that_can_t_be_kept_drops_the_others_too() {
        let store = store().await;
        for (id, plugin) in [
            ("page1", "a"),
            ("page2", "a"),
            ("page3", "a"),
            ("other", "b"),
        ] {
            let lookup = lookup(id, plugin, 100);
            store.save_person_lookup(lookup, false).await.unwrap();
        }
        let kept = async |id: &str| store.get_person_lookup(id, 0).await.unwrap().is_some();
        let page3 = lookup("page3", "a", 200);
        store.remove_person_lookup(page3, false).await.unwrap();
        assert!(!kept("page3").await);
        assert!(kept("page1").await && kept("page2").await);

        let page1 = lookup("page1", "a", 200);
        store.remove_person_lookup(page1, true).await.unwrap();
        assert!(!kept("page1").await && !kept("page2").await);
        assert!(kept("other").await);
    }

    #[tokio::test]
    async fn only_the_results_showing_a_picture_change() {
        let store = store().await;
        for id in ["page1", "page2"] {
            let saved = lookup(id, "a", 100);
            store.save_person_lookup(saved, false).await.unwrap();
        }
        store
            .update_person_lookups_showing("picture-page1", |results| {
                Some(results.replace("at", "seen at"))
            })
            .await
            .unwrap();
        store
            .update_person_lookups_showing("picture-page2", |_| None)
            .await
            .unwrap();
        let kept = async |id: &str| store.get_person_lookup(id, 0).await.unwrap().unwrap();
        assert_eq!(kept("page1").await, "\"page1 seen at 100\"");
        assert_eq!(kept("page2").await, "\"page2 at 100\"");
    }

    #[tokio::test]
    async fn pictures_are_used_by_the_results_and_the_import_queue() {
        let store = store().await;
        let saved = lookup("page1", "a", 100);
        store.save_person_lookup(saved, true).await.unwrap();
        let queued = |id: &str, saved_picture: Option<&str>| PersonQueued {
            id: id.into(),
            person: "p1".into(),
            plugin: "a".into(),
            key: id.into(),
            thumbnail: Some(RsRequest {
                saved_picture: saved_picture.map(str::to_owned),
                ..RsRequest::from_url("https://images.example/a.jpg")
            }),
            ..Default::default()
        };
        let items = vec![queued("q1", Some("queued")), queued("q2", None)];
        store.add_person_queued(items).await.unwrap();
        assert_eq!(
            store.get_person_lookup_pictures().await.unwrap(),
            HashSet::from(["picture-page1".to_owned(), "queued".to_owned()])
        );
    }
}
