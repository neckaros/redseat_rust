//! The people of the accounts medias come from. A media's origin names the account that
//! posted it (`user`, its id on the platform, and `user_name`, the name it shows): the
//! people who have that account among their links are its people; without any, those
//! named as the account. A person given an account later gets the medias it posted.

use std::collections::{HashMap, HashSet};

use rs_plugin_common_interfaces::url::{RsLink, RsLinkType};
use rusqlite::params;

use super::{Result, SqliteLibraryStore};
use crate::{domain::people::Person, model::people::PeopleQuery, tools::gallery_dl::sites};

/// The account that posted a media, as a link of a person would name it.
fn origin_account(origin: &RsLink) -> Option<RsLink> {
    // Older medias of a plain link may hold the link itself as their account.
    let user = origin.user.as_ref().filter(|user| !user.contains("://"))?;
    Some(RsLink {
        platform: origin.platform.clone(),
        kind: Some(RsLinkType::Profile),
        id: user.clone(),
        ..Default::default()
    })
}

/// Of `people`, those of the account that posted a media from `origin`: those who have it
/// among their links; else those whose name, or another of their names, is the account's
/// id or the name it shows (the case aside).
fn people_of_origin(people: &[Person], origin: &RsLink) -> Vec<String> {
    let key = origin_account(origin).and_then(|account| sites::account_key(&account));
    if let Some(key) = &key {
        let linked: Vec<String> = (people.iter())
            .filter(|person| {
                (person.socials.iter().flatten())
                    .any(|link| sites::account_key(link).as_ref() == Some(key))
            })
            .map(|person| person.id.clone())
            .collect();
        if !linked.is_empty() {
            return linked;
        }
    }
    let fold = |name: &str| name.trim().trim_start_matches('@').to_lowercase();
    let names: HashSet<String> = [origin.user.as_deref(), origin.user_name.as_deref()]
        .into_iter()
        .flatten()
        .map(fold)
        .filter(|name| !name.is_empty())
        .collect();
    (people.iter())
        .filter(|person| {
            let alt = person.alt.iter().flatten();
            std::iter::once(&person.name)
                .chain(alt)
                .any(|name| names.contains(&fold(name)))
        })
        .map(|person| person.id.clone())
        .collect()
}

/// The accounts of `people`, each with the people who have it.
fn accounts_of(people: &[Person]) -> HashMap<(String, String), Vec<String>> {
    let mut accounts: HashMap<(String, String), Vec<String>> = HashMap::new();
    for person in people {
        for key in (person.socials.iter().flatten()).filter_map(sites::account_key) {
            let ids = accounts.entry(key).or_default();
            if !ids.contains(&person.id) {
                ids.push(person.id.clone());
            }
        }
    }
    accounts
}

impl SqliteLibraryStore {
    /// The people of the account that posted a media from `origin` ([`people_of_origin`]).
    pub async fn origin_people(&self, origin: &RsLink) -> Result<Vec<String>> {
        if origin.user.is_none() && origin.user_name.is_none() {
            return Ok(vec![]);
        }
        let people = self.get_people(PeopleQuery::default()).await?;
        Ok(people_of_origin(&people, origin))
    }

    /// Once after migration 69 (its `account_medias` pending task): tags the medias of
    /// the accounts all people have. Answers the medias tagged, `None` when it was done.
    pub async fn link_pending_account_medias(&self) -> Result<Option<Vec<String>>> {
        let pending = self
            .connection
            .call(|conn| {
                let mut query =
                    conn.prepare("SELECT 1 FROM pending_tasks WHERE name = 'account_medias'")?;
                Ok(query.exists([])?)
            })
            .await?;
        if !pending {
            return Ok(None);
        }
        let tagged = self.link_account_medias(None).await?;
        self.connection
            .call(|conn| {
                conn.execute(
                    "DELETE FROM pending_tasks WHERE name = 'account_medias'",
                    [],
                )?;
                Ok(())
            })
            .await?;
        Ok(Some(tagged))
    }

    /// Tags the medias posted by an account of these people (all when `None`) with them,
    /// those they are not tagged with yet. Answers the medias tagged.
    pub async fn link_account_medias(&self, people: Option<Vec<String>>) -> Result<Vec<String>> {
        let mut known = self.get_people(PeopleQuery::default()).await?;
        if let Some(people) = &people {
            known.retain(|person| people.contains(&person.id));
        }
        let accounts = accounts_of(&known);
        if accounts.is_empty() {
            return Ok(vec![]);
        }
        let tagged = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                let mut tagged = vec![];
                {
                    let mut medias = tx.prepare(
                        "SELECT id, origin FROM medias WHERE instr(origin, '\"user\"') > 0",
                    )?;
                    let medias = medias
                        .query_map([], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    let mut tag = tx.prepare(
                        // A person deleted meanwhile is not tagged again.
                        "INSERT OR IGNORE INTO media_people_mapping (media_ref, people_ref, confidence) SELECT ?, id, 100 FROM people WHERE id = ?",
                    )?;
                    for (media, origin) in medias {
                        let Ok(origin) = serde_json::from_str::<RsLink>(&origin) else {
                            continue;
                        };
                        let key = origin_account(&origin).and_then(|a| sites::account_key(&a));
                        let Some(people) = key.and_then(|key| accounts.get(&key)) else {
                            continue;
                        };
                        let mut changed = false;
                        for person in people {
                            changed |= tag.execute(params![media, person])? > 0;
                        }
                        if changed {
                            tagged.push(media);
                        }
                    }
                }
                tx.commit()?;
                Ok(tagged)
            })
            .await?;
        Ok(tagged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{
            media::{MediaForAdd, MediaForInsert},
            people::PersonForAdd,
        },
        model::people::PersonForInsert,
    };

    fn person(id: &str, name: &str, alt: &[&str], socials: &[(&str, &str)]) -> Person {
        Person {
            id: id.into(),
            name: name.into(),
            alt: (!alt.is_empty()).then(|| alt.iter().map(|a| a.to_string()).collect()),
            socials: (!socials.is_empty()).then(|| {
                (socials.iter())
                    .map(|(platform, id)| RsLink {
                        platform: platform.to_string(),
                        id: id.to_string(),
                        ..Default::default()
                    })
                    .collect()
            }),
            ..Default::default()
        }
    }

    fn origin(platform: &str, user: Option<&str>, user_name: Option<&str>) -> RsLink {
        RsLink {
            platform: platform.into(),
            kind: Some(RsLinkType::Post),
            id: "1".into(),
            user: user.map(Into::into),
            user_name: user_name.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn an_account_finds_the_people_who_have_it_on_its_site() {
        let people = [
            person("a", "Alice", &[], &[("x", "@Alice_A")]),
            person("b", "Bob", &[], &[("instagram", "alice_a")]),
            person("c", "Alice A.", &[], &[]),
        ];
        // Its site only (`x` is `twitter`), whatever the case and `@`; before any name.
        let posted = origin("twitter", Some("alice_a"), Some("Alice A."));
        assert_eq!(people_of_origin(&people, &posted), ["a"]);
        // `_` is no wildcard.
        assert!(people_of_origin(&people, &origin("twitter", Some("alicexa"), None)).is_empty());
        // A plain link is no account, nor an address kept as one.
        let linked = [person("d", "Daniel", &[], &[("link", "dan")])];
        assert!(people_of_origin(&linked, &origin("link", Some("dan"), None)).is_empty());
        let address = origin("link", Some("https://site.example/dan"), None);
        assert!(origin_account(&address).is_none());
    }

    #[test]
    fn without_its_account_a_person_is_found_by_name() {
        let people = [
            person("a", "Alice A.", &[], &[]),
            person("b", "Bob", &["alice_b"], &[]),
        ];
        let by_shown_name = origin("site", Some("someone"), Some("alice a."));
        assert_eq!(people_of_origin(&people, &by_shown_name), ["a"]);
        let by_id = origin("site", Some("@Alice_B"), None);
        assert_eq!(people_of_origin(&people, &by_id), ["b"]);
        let nobody = origin("site", Some("carol"), Some("Carol"));
        assert!(people_of_origin(&people, &nobody).is_empty());
    }

    #[tokio::test]
    async fn a_person_gets_the_medias_their_accounts_posted() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        for (id, socials) in [
            ("alice", vec![("x", "alice_a")]),
            ("bob", vec![("site", "bob")]),
        ] {
            let p = person(id, id, &[], &socials);
            let person = PersonForAdd {
                name: p.name,
                socials: p.socials,
                ..Default::default()
            };
            let id = id.to_string();
            store
                .add_person(PersonForInsert { id, person })
                .await
                .unwrap();
        }
        for (id, origin) in [
            ("m1", Some(origin("twitter", Some("Alice_A"), None))),
            ("m2", Some(origin("instagram", Some("alice_a"), None))),
            ("m3", Some(origin("site", Some("bob"), None))),
            ("m4", None),
        ] {
            let media = MediaForInsert {
                id: id.into(),
                media: MediaForAdd {
                    name: id.into(),
                    origin,
                    ..Default::default()
                },
            };
            store.add_media(media).await.unwrap();
        }

        let tagged = store
            .link_account_medias(Some(vec!["alice".into()]))
            .await
            .unwrap();
        assert_eq!(tagged, ["m1"]);
        // Once.
        let tagged = store.link_account_medias(None).await.unwrap();
        assert_eq!(tagged, ["m3"]);
        assert!(store.link_account_medias(None).await.unwrap().is_empty());

        // What migration 69 leaves to do runs once.
        let pending = store.link_pending_account_medias().await.unwrap();
        assert_eq!(pending, Some(vec![]));
        assert_eq!(store.link_pending_account_medias().await.unwrap(), None);
    }

    #[tokio::test]
    async fn names_kept_as_people_move_to_the_origin() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        for (id, name, alt) in [("p1", "Alice A.", None), ("p2", "Bob", Some("Bobby|B."))] {
            let person = PersonForAdd {
                name: name.into(),
                alt: alt.map(|alt: &str| alt.split('|').map(Into::into).collect()),
                ..Default::default()
            };
            let id = id.to_string();
            store
                .add_person(PersonForInsert { id, person })
                .await
                .unwrap();
        }
        for (id, user) in [
            ("m1", "alice"),
            ("m2", "bob"),
            ("m3", "carol"),
            ("m4", "dan"),
        ] {
            let media = MediaForInsert {
                id: id.into(),
                media: MediaForAdd {
                    name: id.into(),
                    origin: Some(origin("site", Some(user), None)),
                    ..Default::default()
                },
            };
            store.add_media(media).await.unwrap();
        }
        let rows = store
            .connection
            .call(|conn| {
                conn.execute_batch(
                    "INSERT INTO media_people_mapping (media_ref, people_ref, confidence) VALUES
                        ('m1', 'alice a.', 100), ('m2', 'Bobby', 100), ('m2', 'p1', 100),
                        ('m3', 'Carol C.', 100), ('m4', 'plugin:1', 100);",
                )?;
                conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                    "069 - ORIGIN USER NAME.sql"
                )))?;
                let mut rows = conn.prepare(
                    "SELECT m.id, json_extract(m.origin, '$.user_name'), group_concat(p.people_ref)
                     FROM medias m LEFT JOIN media_people_mapping p ON p.media_ref = m.id
                     GROUP BY m.id ORDER BY m.id",
                )?;
                let rows = rows
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<(String, Option<String>, Option<String>)>>>()?;
                Ok(rows)
            })
            .await
            .unwrap();
        let sorted = |people: &Option<String>| {
            let mut people: Vec<String> = (people.iter())
                .flat_map(|p| p.split(','))
                .map(Into::into)
                .collect();
            people.sort();
            people
        };
        let rows: Vec<_> = (rows.iter())
            .map(|(id, name, people)| (id.as_str(), name.as_deref(), sorted(people)))
            .collect();
        assert_eq!(
            rows,
            [
                ("m1", Some("alice a."), vec!["p1".to_string()]),
                (
                    "m2",
                    Some("Bobby"),
                    vec!["p1".to_string(), "p2".to_string()]
                ),
                ("m3", Some("Carol C."), vec![]),
                // A plugin's id is no name.
                ("m4", None, vec![]),
            ]
        );
    }
}
