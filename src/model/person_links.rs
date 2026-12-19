//! The links of people. A link pasted on a person is read as an account of its site
//! (`platform` and `id`) by the library's url plugins, else by the sites gallery-dl
//! knows; a link neither reads is kept as it is (`link`). Those are read again when the
//! plugins or the list of sites change ([`ModelController::read_plain_links`]): a site
//! supported later finds the people who already have a link to it. An account takes the
//! place of its link, so in doubt a link stays as it is.

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{LazyLock, Mutex},
};

use rs_plugin_common_interfaces::{
    PluginType,
    url::{RsLink, RsLinkType},
};

use super::{ModelController, users::ConnectedUser};
use crate::{
    domain::{
        ElementAction,
        people::{PeopleMessage, PeopleQuery, PersonWithAction},
        plugin::PluginWithCredential,
    },
    error::RsResult,
    model::plugins::PluginQuery,
    tools::{
        gallery_dl::{self, GalleryDlError, matcher, sites},
        get_time,
        log::{LogServiceType, log_error, log_info},
    },
};

/// Seconds between two looks at what reads links: nothing is read when it is the same.
pub const LINKS_TASK_INTERVAL: u64 = 60;
/// Seconds before the links of a library are read again after a failure.
const RETRY_AFTER: u64 = 60 * 60;
/// How many people an event tells of at most.
const PEOPLE_AN_EVENT: usize = 100;

/// What reads the links of a library ([`ModelController::link_readers`]), as last seen,
/// and when they were last read.
#[derive(Debug, Default)]
struct Readers {
    seen: Option<u64>,
    read: Option<u64>,
    /// Links were left unread (gallery-dl couldn't be asked): read again at `retry_at`
    /// though the readers are the same.
    incomplete: bool,
    retry_at: u64,
}

impl Readers {
    /// Whether the links are to be read again: what reads them changed, and is the same
    /// at two looks (plugins and sites load one after the other, a plugin leaves while
    /// it loads again).
    fn is_due(&mut self, readers: u64, now: u64) -> bool {
        if self.seen.replace(readers) != Some(readers) {
            self.retry_at = 0;
            return false;
        }
        (self.read != Some(readers) || self.incomplete) && now >= self.retry_at
    }
}

/// By library. In memory: plain links are read once more when the server starts.
static READERS: LazyLock<Mutex<HashMap<String, Readers>>> = LazyLock::new(Default::default);

fn with_readers<T>(library_id: &str, f: impl FnOnce(&mut Readers) -> T) -> T {
    let mut readers = READERS.lock().unwrap_or_else(|e| e.into_inner());
    f(readers.entry(library_id.to_string()).or_default())
}

fn is_plain(link: &RsLink) -> bool {
    link.platform == "link"
}

/// A link kept as it is: no account of a site.
fn plain_link(url: &str) -> RsLink {
    RsLink {
        platform: "link".to_owned(),
        kind: Some(RsLinkType::Other),
        id: url.to_owned(),
        ..Default::default()
    }
}

/// The links with accounts in place of the plain ones: `accounts` is what each plain
/// link reads as. An account they already have is not added again. `None` when nothing
/// changes.
fn with_accounts(socials: &[RsLink], accounts: &HashMap<String, RsLink>) -> Option<Vec<RsLink>> {
    let mut links: Vec<RsLink> = vec![];
    let mut changed = false;
    for link in socials {
        let Some(account) = accounts.get(&link.id).filter(|_| is_plain(link)) else {
            links.push(link.clone());
            continue;
        };
        changed = true;
        if !(socials.iter().chain(&links)).any(|known| sites::same_account(known, account)) {
            links.push(account.clone());
        }
    }
    changed.then_some(links)
}

impl ModelController {
    async fn link_parsers(&self, library_id: &str) -> RsResult<Vec<PluginWithCredential>> {
        let query = PluginQuery {
            kind: Some(PluginType::UrlParser),
            library: Some(library_id.to_string()),
            ..Default::default()
        };
        Ok(self.get_plugins_with_credential(query).await?.collect())
    }

    /// A link of a person, as the url plugins read it, else as the account it is on a
    /// site gallery-dl knows (one of its domains, or read as the site by gallery-dl),
    /// else as it is. The caller checks the user's role. When gallery-dl couldn't be
    /// asked, the link is kept as it is and the library's plain links are read again at
    /// the next look (see [`ModelController::read_plain_links`]).
    pub async fn read_person_link(&self, library_id: &str, url: &str) -> RsResult<RsLink> {
        let parsers = self.link_parsers(library_id).await?;
        Ok(match self.read_link(url, &parsers).await {
            Ok(link) => link,
            Err(_) => {
                with_readers(library_id, |known| {
                    known.incomplete = true;
                    known.retry_at = 0;
                });
                plain_link(url)
            }
        })
    }

    /// An error when gallery-dl couldn't be asked: the link may be an account all the
    /// same.
    async fn read_link(
        &self,
        url: &str,
        parsers: &[PluginWithCredential],
    ) -> Result<RsLink, GalleryDlError> {
        let parsers = || parsers.iter().cloned();
        let parsed = self.plugin_manager.parse(url.to_owned(), parsers()).await;
        if let Some(link) = parsed {
            // Not an account that would not open, or whose id is no id (nothing, what
            // follows the `?` of the link).
            let is_id = !link.id.trim().is_empty() && !link.id.contains(['?', '#']);
            if link.kind != Some(RsLinkType::Profile)
                || (is_id
                    && (sites::account_url(&link).is_some()
                        || (self.plugin_manager.expand(link.clone(), parsers()).await).is_some()))
            {
                return Ok(link);
            }
        }
        Ok(matcher::account_link(url)
            .await?
            .unwrap_or_else(|| plain_link(url)))
    }

    /// What reads links: these url plugins when they are loaded, with their version, the
    /// sites gallery-dl knows, and its executable (a new one may read a site's links on
    /// more domains, see `matcher`).
    async fn link_readers(&self, parsers: &[PluginWithCredential]) -> u64 {
        let mut paths: Vec<&str> = (parsers.iter())
            .map(|parser| parser.plugin.path.as_str())
            .collect();
        paths.sort_unstable();
        let mut readers = DefaultHasher::new();
        let loaded = self.plugin_manager.plugins.read().await;
        for path in paths {
            if let Some(plugin) = loaded.iter().find(|plugin| plugin.filename == path) {
                (path, plugin.infos.version).hash(&mut readers);
            }
        }
        sites::hash_profile_pages(&mut readers);
        gallery_dl::binary::generation().hash(&mut readers);
        readers.finish()
    }

    /// Reads the plain links of people again, in each library whose url plugins or the
    /// sites gallery-dl knows changed since they were last read: those that are now an
    /// account take its form. A library encrypted by its clients is left alone; one that
    /// failed, or whose links gallery-dl couldn't be asked about, is read again an hour
    /// later.
    pub async fn read_plain_links(&self) -> RsResult<()> {
        for library in self.store.get_libraries().await? {
            if library.crypt == Some(true) {
                continue;
            }
            let parsers = self.link_parsers(&library.id).await?;
            let readers = self.link_readers(&parsers).await;
            let now = get_time().as_secs();
            if with_readers(&library.id, |known| known.is_due(readers, now)) {
                let read = self.read_plain_links_of(&library.id, &parsers).await;
                with_readers(&library.id, |known| match &read {
                    Ok(complete) => {
                        known.read = Some(readers);
                        known.incomplete = !complete;
                        if !complete {
                            known.retry_at = now + RETRY_AFTER;
                        }
                    }
                    Err(_) => known.retry_at = now + RETRY_AFTER,
                });
                if let Err(error) = read {
                    log_error(
                        LogServiceType::Plugin,
                        format!("Reading the links of people again failed: {error:#}"),
                    );
                }
            }
            // Once plugins and sites were loaded (the links were read): what an upgrade
            // left to do with accounts, tried at each look until it is done.
            if with_readers(&library.id, |known| known.read.is_none()) {
                continue;
            }
            if let Err(error) = self.link_pending_account_medias(&library.id).await {
                log_error(
                    LogServiceType::Other,
                    format!("Tagging the medias of people's accounts failed: {error:#}"),
                );
            }
        }
        Ok(())
    }

    /// Whether every link was read: `false` when gallery-dl couldn't be asked for some
    /// (they are read again later, the others are changed all the same).
    async fn read_plain_links_of(
        &self,
        library_id: &str,
        parsers: &[PluginWithCredential],
    ) -> RsResult<bool> {
        let store = self.store.get_library_store(library_id)?;
        let mut changed = vec![];
        let mut failure = None;
        let mut complete = true;
        for person in store.get_people(PeopleQuery::default()).await? {
            let mut accounts = HashMap::new();
            for link in person
                .socials
                .iter()
                .flatten()
                .filter(|link| is_plain(link))
            {
                // gallery-dl not asked: left as it is, read again later.
                let Ok(read) = self.read_link(&link.id, parsers).await else {
                    complete = false;
                    continue;
                };
                // A profile only: a post or a file says less than its link.
                if !is_plain(&read) && read.kind == Some(RsLinkType::Profile) {
                    accounts.insert(link.id.clone(), read);
                }
            }
            if accounts.is_empty() {
                continue;
            }
            // On their links as they are now: they may have changed since.
            let change = move |socials: &[RsLink]| with_accounts(socials, &accounts);
            match store.change_socials(&person.id, change).await {
                Ok(true) => changed.push(person.id),
                Ok(false) => {}
                // The others are changed all the same.
                Err(error) => failure = Some(error),
            }
        }
        if !changed.is_empty() {
            log_info(
                LogServiceType::Plugin,
                format!(
                    "Links of {} people are now accounts of their site",
                    changed.len()
                ),
            );
        }
        for ids in changed.chunks(PEOPLE_AN_EVENT) {
            let mut people = vec![];
            for id in ids {
                people.extend(store.get_person(id).await?.map(|person| PersonWithAction {
                    person,
                    action: ElementAction::Updated,
                }));
            }
            self.send_people(PeopleMessage {
                library: library_id.to_string(),
                people,
            });
        }
        // After the people's events: the medias of their accounts come after them.
        if !changed.is_empty() {
            self.link_account_medias(library_id, changed);
        }
        failure.map_or(Ok(complete), |error| Err(error.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(platform: &str, id: &str) -> RsLink {
        RsLink {
            platform: platform.into(),
            id: id.into(),
            kind: Some(RsLinkType::Profile),
            ..Default::default()
        }
    }

    #[test]
    fn accounts_take_the_place_of_plain_links() {
        let (shared, plain) = ("https://site.example/@a?_t=1", "https://site.example/@a");
        let other = link("link", "https://other.example/a");
        let account = link("site", "a");
        let accounts: HashMap<_, _> = [shared, plain]
            .map(|url| (url.to_string(), account.clone()))
            .into();
        // Two links to one account: at the place of the first.
        let socials = [link("link", shared), other.clone(), link("link", plain)];
        let expected = vec![account.clone(), other.clone()];
        assert_eq!(with_accounts(&socials, &accounts), Some(expected));
        // An account they have, as another plugin wrote it.
        let known = RsLink {
            plugin: Some("plugin".into()),
            ..link("Site", "@A")
        };
        let socials = [link("link", plain), known.clone()];
        assert_eq!(with_accounts(&socials, &accounts), Some(vec![known]));
        // A post with the id of the account is not it.
        let post = RsLink {
            kind: Some(RsLinkType::Post),
            ..account.clone()
        };
        let socials = [post.clone(), link("link", plain)];
        let expected = vec![post, account.clone()];
        assert_eq!(with_accounts(&socials, &accounts), Some(expected));

        // The link was removed meanwhile.
        assert_eq!(with_accounts(&[other, account], &accounts), None);
    }

    #[tokio::test]
    async fn links_are_changed_as_they_are_now() {
        use crate::{
            domain::people::PersonForAdd,
            model::{people::PersonForInsert, store::sql::library::SqliteLibraryStore},
        };
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        let plain = link("link", "https://site.example/@a");
        for (id, socials) in [("linked", Some(vec![plain.clone()])), ("none", None)] {
            let person = PersonForAdd {
                name: id.to_string(),
                socials,
                ..Default::default()
            };
            let id = id.to_string();
            store
                .add_person(PersonForInsert { id, person })
                .await
                .unwrap();
        }
        let accounts = HashMap::from([(plain.id, link("site", "a"))]);
        // Changed once; nothing for a person without the link, or gone.
        for (id, changed) in [
            ("linked", true),
            ("linked", false),
            ("none", false),
            ("gone", false),
        ] {
            let accounts = accounts.clone();
            let change = move |socials: &[RsLink]| with_accounts(socials, &accounts);
            assert_eq!(store.change_socials(id, change).await.unwrap(), changed);
        }
        let person = store.get_person("linked").await.unwrap().unwrap();
        assert_eq!(person.socials, Some(vec![link("site", "a")]));
        assert!(store.get_person("gone").await.unwrap().is_none());
    }

    #[test]
    fn links_are_read_again_once_what_reads_them_settled() {
        let mut readers = Readers::default();
        assert!(!readers.is_due(1, 0));
        // Still loading, then the same at two looks.
        assert!(!readers.is_due(2, 60));
        assert!(readers.is_due(2, 120));
        readers.read = Some(2);
        assert!(!readers.is_due(2, 180));
        // Another version of a plugin; a failure waits, unless it changes again.
        assert!(!readers.is_due(3, 240));
        assert!(readers.is_due(3, 300));
        readers.retry_at = 300 + RETRY_AFTER;
        assert!(!readers.is_due(3, 360));
        assert!(readers.is_due(3, 300 + RETRY_AFTER));
        assert!(!readers.is_due(4, 420));
        assert!(readers.is_due(4, 480));
    }

    #[test]
    fn links_left_unread_are_read_again_with_the_same_readers() {
        let mut readers = Readers::default();
        assert!(!readers.is_due(1, 0));
        assert!(readers.is_due(1, 60));
        readers.read = Some(1);
        assert!(!readers.is_due(1, 120));
        // gallery-dl couldn't be asked: read again after the delay.
        readers.incomplete = true;
        readers.retry_at = 120 + RETRY_AFTER;
        assert!(!readers.is_due(1, 180));
        assert!(readers.is_due(1, 120 + RETRY_AFTER));
    }
}
