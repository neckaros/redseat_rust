//! The links of people. A link pasted on a person is read as an account of its site
//! (`platform` and `id`) by the library's url plugins, else by the sites gallery-dl
//! knows; a link neither reads is kept as it is (`link`). Those are read again when the
//! plugins or the list of sites change ([`ModelController::read_plain_links`]): a site
//! supported later finds the people who already have a link to it.

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{LazyLock, Mutex},
};

use rs_plugin_common_interfaces::{
    PluginType,
    url::{RsLink, RsLinkType},
};

use super::{ModelController, people::PersonForUpdate, users::ConnectedUser};
use crate::{
    domain::people::PeopleQuery,
    error::RsResult,
    model::plugins::PluginQuery,
    tools::{
        gallery_dl::sites,
        log::{LogServiceType, log_error, log_info},
    },
};

/// Seconds between two looks at what reads links: nothing is read when it is the same.
pub const LINKS_TASK_INTERVAL: u64 = 60;

/// What read the plain links of each library last ([`ModelController::link_readers`]).
/// In memory: they are read once more when the server starts.
static READ_BY: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

fn is_plain(link: &RsLink) -> bool {
    link.platform == "link"
}

/// Whether a link they have is this account: a post may have the same id.
fn is_account(known: &RsLink, account: &RsLink) -> bool {
    matches!(
        known.kind,
        None | Some(RsLinkType::Profile | RsLinkType::Other)
    ) && known.platform == account.platform
        && known.id.eq_ignore_ascii_case(&account.id)
}

/// The change that puts accounts in place of a person's plain links: `accounts` is what
/// each link reads as. An account they already have is not added again.
fn with_accounts(
    socials: &[RsLink],
    accounts: &HashMap<String, RsLink>,
) -> Option<PersonForUpdate> {
    let (mut added, mut removed): (Vec<RsLink>, Vec<RsLink>) = Default::default();
    for link in socials.iter().filter(|link| is_plain(link)) {
        let Some(account) = accounts.get(&link.id) else {
            continue;
        };
        removed.push(link.clone());
        if !(socials.iter().chain(&added)).any(|known| is_account(known, account)) {
            added.push(account.clone());
        }
    }
    (!removed.is_empty()).then(|| PersonForUpdate {
        add_socials: Some(added),
        remove_socials: Some(removed),
        ..Default::default()
    })
}

impl ModelController {
    /// A link of a person, as the url plugins read it, else as the account it is on a
    /// site gallery-dl knows, else as it is.
    pub(super) async fn read_person_link(
        &self,
        library_id: &str,
        url: &str,
        user: &ConnectedUser,
    ) -> RsResult<RsLink> {
        let library = Some(library_id.to_owned());
        let link = self.exec_parse(library, url.to_owned(), user).await?;
        let account = is_plain(&link).then(|| sites::account_link(url)).flatten();
        Ok(account.unwrap_or(link))
    }

    /// What reads the links of a library: its url plugins that are loaded, with their
    /// version, and the sites gallery-dl knows.
    async fn link_readers(&self, library_id: &str) -> RsResult<u64> {
        let query = PluginQuery {
            kind: Some(PluginType::UrlParser),
            library: Some(library_id.to_string()),
            ..Default::default()
        };
        let mut paths: Vec<String> = (self.store.get_plugins(query).await?.into_iter())
            .map(|plugin| plugin.path)
            .collect();
        paths.sort();
        let mut readers = DefaultHasher::new();
        {
            let loaded = self.plugin_manager.plugins.read().await;
            for path in paths {
                if let Some(plugin) = loaded.iter().find(|plugin| plugin.filename == path) {
                    (path, plugin.infos.version).hash(&mut readers);
                }
            }
        }
        sites::hash_profile_pages(&mut readers);
        Ok(readers.finish())
    }

    /// Reads the plain links of people again, in each library whose url plugins or the
    /// sites gallery-dl knows changed since they were last read: those that are now an
    /// account take its form. A library encrypted by its clients is left alone; one that
    /// failed is read again the next time.
    pub async fn read_plain_links(&self) -> RsResult<()> {
        for library in self.store.get_libraries().await? {
            if library.crypt == Some(true) {
                continue;
            }
            let readers = self.link_readers(&library.id).await?;
            let read_by = |library: &str| {
                let read_by = READ_BY.lock().unwrap_or_else(|e| e.into_inner());
                read_by.get(library).copied()
            };
            if read_by(&library.id) == Some(readers) {
                continue;
            }
            if let Err(error) = self.read_plain_links_of(&library.id).await {
                log_error(
                    LogServiceType::Plugin,
                    format!("Reading the links of people again failed: {error:#}"),
                );
                continue;
            }
            let mut read_by = READ_BY.lock().unwrap_or_else(|e| e.into_inner());
            read_by.insert(library.id, readers);
        }
        Ok(())
    }

    async fn read_plain_links_of(&self, library_id: &str) -> RsResult<()> {
        let user = &ConnectedUser::ServerAdmin;
        let people = self
            .get_people(library_id, PeopleQuery::default(), user)
            .await?;
        let mut changed = 0;
        let mut failure = None;
        for person in people {
            let socials = person.socials.unwrap_or_default();
            let mut accounts = HashMap::new();
            for link in socials.iter().filter(|link| is_plain(link)) {
                let read = self.read_person_link(library_id, &link.id, user).await?;
                // A profile only: a post or a file says less than its link.
                if !is_plain(&read) && read.kind == Some(RsLinkType::Profile) {
                    accounts.insert(link.id.clone(), read);
                }
            }
            if let Some(update) = with_accounts(&socials, &accounts) {
                // The others are changed all the same.
                match self
                    .update_person(library_id, person.id, update, user)
                    .await
                {
                    Ok(_) => changed += 1,
                    Err(error) => failure = Some(error),
                }
            }
        }
        if changed > 0 {
            log_info(
                LogServiceType::Plugin,
                format!("Links of {changed} people are now accounts of their site"),
            );
        }
        failure.map_or(Ok(()), Err)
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
        let accounts: HashMap<_, _> = [shared, plain]
            .map(|url| (url.to_string(), link("site", "a")))
            .into();
        // Two links to one account.
        let socials = [link("link", shared), other.clone(), link("link", plain)];
        let update = with_accounts(&socials, &accounts).unwrap();
        assert_eq!(update.add_socials, Some(vec![link("site", "a")]));
        let removed = vec![link("link", shared), link("link", plain)];
        assert_eq!(update.remove_socials, Some(removed));
        // An account they have, as another plugin wrote it.
        let known = RsLink {
            plugin: Some("plugin".into()),
            ..link("site", "A")
        };
        let update = with_accounts(&[known, link("link", plain)], &accounts).unwrap();
        assert_eq!(update.add_socials, Some(vec![]));
        assert_eq!(update.remove_socials, Some(vec![link("link", plain)]));

        // A post with the id of the account is not it.
        let post = RsLink {
            kind: Some(RsLinkType::Post),
            ..link("site", "a")
        };
        let update = with_accounts(&[post, link("link", plain)], &accounts).unwrap();
        assert_eq!(update.add_socials, Some(vec![link("site", "a")]));

        assert!(with_accounts(&[other, link("site", "a")], &accounts).is_none());
    }
}
