//! People followed on a lookup plugin: the person's media lookup (`/people/:id/search`)
//! run once a day by the server, what is new added to the library tagged with them.
//!
//! A follow is a person and one lookup plugin (Instagram for their Instagram link). Its
//! first check records what the plugin finds as seen and adds nothing: what the user
//! saw when following is theirs to add by hand. Each later check reads the plugin's
//! first page and adds every item it has not seen, oldest first, as the person's lookup
//! add does (`download_library_url`, a post of several files adding them all). An item
//! already in the library (added by hand: the same origin or the same file) is not an
//! error. An item that fails to be added is not seen: the next check tries it again.
//!
//! So as not to be banned, checks are few and spread out: each follow once a day (plus
//! up to an hour, so follows made together drift apart), one check per plugin each
//! time the task runs (every [`FOLLOWS_TASK_INTERVAL`] seconds), and a plugin that
//! answers 429 (rate limited) is left alone for [`RATE_LIMIT_PAUSE`]. A check that
//! fails waits twice as long each time, up to 8 days; the follow shows why.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use nanoid::nanoid;
use rand::Rng;
use rs_plugin_common_interfaces::{
    PluginType, RsRequest,
    domain::{
        ElementAction,
        person::Person,
        person_follow::{
            PersonFollow, PersonFollowForAdd, PersonFollowWithAction, PersonFollowsMessage,
        },
        rs_ids::RsIds,
    },
    lookup::{RsLookupPerson, RsLookupQuery},
    request::RsGroupDownload,
};

use super::{
    ModelController,
    error::{Error, Result},
    plugins::PluginQuery,
    store::sql::library::person_follows::{PersonFollowCheck, StoredPersonFollow},
    users::ConnectedUser,
};
use crate::{
    domain::{library::LibraryRole, plugin::PluginWithCredential},
    error::{RsError, RsResult},
    routes::{bind_downloads_to_person, sse::SseEvent},
    tools::{
        get_time,
        log::{LogServiceType, log_error, log_info},
    },
};

const HOUR: i64 = 3600 * 1000;
/// How often a follow is checked (ms).
pub const FOLLOW_INTERVAL: i64 = 24 * HOUR;
/// At most this much later (ms), at random, so follows drift apart.
const FOLLOW_JITTER: i64 = HOUR;
/// How long a plugin that answered 429 is left alone (ms).
pub const RATE_LIMIT_PAUSE: i64 = 12 * HOUR;
/// How often the task looks for follows due (s): one check per plugin each time.
pub const FOLLOWS_TASK_INTERVAL: u64 = 5 * 60;

/// Plugins rate limited, until when (ms).
static PAUSED_PLUGINS: LazyLock<Mutex<HashMap<String, i64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Follows being checked: a follow is checked once at a time.
static CHECKING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// A follow claimed for a check, released when dropped.
struct Checking(String);

impl Checking {
    /// None when the follow is being checked already.
    fn claim(id: &str) -> Option<Self> {
        let mut checking = CHECKING.lock().unwrap_or_else(|e| e.into_inner());
        checking
            .insert(id.to_string())
            .then(|| Checking(id.to_string()))
    }
}

impl Drop for Checking {
    fn drop(&mut self) {
        CHECKING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

fn now() -> i64 {
    get_time().as_millis() as i64
}

/// The plugins rate limited at `now`.
fn paused_plugins(now: i64) -> HashSet<String> {
    let mut paused = PAUSED_PLUGINS.lock().unwrap_or_else(|e| e.into_inner());
    paused.retain(|_, until| *until > now);
    paused.keys().cloned().collect()
}

/// When the next check is due after one at `now` that failed `failures` times in a
/// row (0: it did not fail): a day, plus up to an hour; failing, 1, 2, 4, then 8 days.
fn next_check(now: i64, failures: u32) -> i64 {
    let days = 1i64 << failures.saturating_sub(1).min(3);
    now + FOLLOW_INTERVAL * days + rand::thread_rng().gen_range(0..FOLLOW_JITTER)
}

/// What a follow remembers of an item found: its link.
fn seen_key(request: &RsRequest) -> String {
    request
        .origin_url
        .clone()
        .unwrap_or_else(|| request.url.clone())
}

/// The query lookup plugins get for media of a person: its name (or `name`), ids
/// and links (an Instagram plugin reads the Instagram username from the links).
pub fn person_media_query(
    person: Person,
    name: Option<String>,
    page_key: Option<String>,
) -> RsLookupQuery {
    let name = name.unwrap_or_else(|| person.name.clone());
    let socials = person.socials.clone();
    let ids: RsIds = person.into();
    RsLookupQuery::Person(RsLookupPerson {
        name: Some(name),
        ids: Some(ids),
        socials,
        page_key,
    })
}

/// An item a plugin found: a post, the requests of its group, seen by the link of the
/// first.
#[derive(Debug)]
struct Item {
    key: String,
    requests: Vec<RsRequest>,
}

fn items(groups: Vec<RsGroupDownload>) -> Vec<Item> {
    groups
        .into_iter()
        .filter_map(|group| {
            let key = seen_key(group.requests.first()?);
            Some(Item {
                key,
                requests: group.requests,
            })
        })
        .collect()
}

/// What the plugin found (newest first) that the follow has not seen, oldest first.
fn unseen(found: Vec<Item>, seen: &HashSet<String>) -> Vec<Item> {
    let mut unseen: Vec<Item> = found
        .into_iter()
        .filter(|item| !seen.contains(&item.key))
        .collect();
    unseen.reverse();
    unseen
}

/// How adding an item ended.
#[derive(Debug, PartialEq)]
enum Outcome {
    /// The medias added: none when it is already in the library.
    Added(Vec<String>),
    /// A post of several files (the request resolved, with its files): each is added
    /// on its own.
    Files(RsRequest),
    Failed(String),
}

fn outcome(result: RsResult<Vec<String>>) -> Outcome {
    match result {
        Ok(medias) => Outcome::Added(medias),
        // Added by hand already: the same origin or the same file.
        Err(RsError::Model(Error::Duplicate(_, _))) => Outcome::Added(vec![]),
        Err(RsError::Model(Error::NeedFileSelection(resolved))) => Outcome::Files(resolved),
        Err(error) => Outcome::Failed(format!("{error:#}")),
    }
}

impl ModelController {
    pub(super) fn send_person_follow(
        &self,
        library: &str,
        action: ElementAction,
        follow: PersonFollow,
        added: Vec<String>,
    ) {
        self.broadcast_sse(SseEvent::PersonFollows(PersonFollowsMessage {
            library: library.to_string(),
            follows: vec![PersonFollowWithAction {
                action,
                follow,
                added,
            }],
        }));
    }

    /// The lookup plugin `plugin` (its id or path) of the library.
    async fn follow_plugin(
        &self,
        library_id: &str,
        plugin: &str,
    ) -> RsResult<PluginWithCredential> {
        self.get_plugins_with_credential(PluginQuery {
            kind: Some(PluginType::Lookup),
            library: Some(library_id.to_string()),
            ..Default::default()
        })
        .await?
        .find(|found| found.plugin.id == plugin || found.plugin.path == plugin)
        .ok_or_else(|| {
            Error::NotFound(format!("No lookup plugin {plugin} in library {library_id}")).into()
        })
    }

    async fn saved_person(
        &self,
        library_id: &str,
        person_id: &str,
        user: &ConnectedUser,
    ) -> RsResult<Person> {
        self.get_saved_person(library_id, person_id, user)
            .await?
            .ok_or_else(|| {
                Error::NotFound(format!(
                    "No person {person_id} saved in library {library_id}"
                ))
                .into()
            })
    }

    /// The plugins the person is followed on.
    pub async fn get_person_follows(
        &self,
        library_id: &str,
        person_id: &str,
        user: &ConnectedUser,
    ) -> RsResult<Vec<PersonFollow>> {
        user.check_library_role(library_id, LibraryRole::Read)?;
        let person = self.saved_person(library_id, person_id, user).await?;
        let store = self.store.get_library_store(library_id)?;
        Ok(store
            .get_person_follows(Some(person.id))
            .await?
            .into_iter()
            .map(|stored| stored.follow)
            .collect())
    }

    /// Follows the person on a lookup plugin (the same follow when they already are),
    /// and records at once what it finds as seen.
    pub async fn add_person_follow(
        &self,
        library_id: &str,
        person_id: &str,
        add: PersonFollowForAdd,
        user: &ConnectedUser,
    ) -> RsResult<PersonFollow> {
        user.check_library_role(library_id, LibraryRole::Write)?;
        let person = self.saved_person(library_id, person_id, user).await?;
        let plugin = self.follow_plugin(library_id, &add.plugin).await?;
        let store = self.store.get_library_store(library_id)?;
        let now = now();
        let new = StoredPersonFollow {
            follow: PersonFollow {
                id: nanoid!(),
                person: person.id,
                plugin: plugin.plugin.id,
                created: now,
                ..Default::default()
            },
            next_check: now,
            started: false,
        };
        let (stored, added) = store.add_person_follow(new).await?;
        let follow = stored.follow.clone();
        if !added {
            return Ok(follow);
        }
        self.send_person_follow(library_id, ElementAction::Added, follow.clone(), vec![]);
        let (mc, library_id) = (self.clone(), library_id.to_string());
        tokio::spawn(async move {
            if let Err(error) = mc.check_person_follow(&library_id, &stored.follow.id).await {
                log_error(
                    LogServiceType::Scheduler,
                    format!("First check of a person followed failed: {error:#}"),
                );
            }
        });
        Ok(follow)
    }

    /// Stops following the person on a plugin.
    pub async fn remove_person_follow(
        &self,
        library_id: &str,
        person_id: &str,
        follow_id: &str,
        user: &ConnectedUser,
    ) -> RsResult<PersonFollow> {
        user.check_library_role(library_id, LibraryRole::Write)?;
        let person = self.saved_person(library_id, person_id, user).await?;
        let store = self.store.get_library_store(library_id)?;
        let follow = store
            .get_person_follow(follow_id)
            .await?
            .filter(|stored| stored.follow.person == person.id)
            .ok_or_else(|| Error::NotFound(format!("No follow {follow_id} of {person_id}")))?
            .follow;
        store.remove_person_follow(&follow.id).await?;
        self.send_person_follow(library_id, ElementAction::Deleted, follow.clone(), vec![]);
        Ok(follow)
    }

    /// The scheduled pass: in every library, the follows due, at most one per plugin
    /// (and none for a plugin rate limited).
    pub async fn check_person_follows(&self) -> RsResult<()> {
        let now = now();
        let mut busy = paused_plugins(now);
        let libraries = self.get_libraries(&ConnectedUser::ServerAdmin).await?;
        for library in libraries {
            let Ok(store) = self.store.get_library_store(&library.id) else {
                continue;
            };
            for stored in store.get_due_person_follows(now).await? {
                if !busy.insert(stored.follow.plugin.clone()) {
                    continue;
                }
                if let Err(error) = self
                    .check_person_follow(&library.id, &stored.follow.id)
                    .await
                {
                    log_error(
                        LogServiceType::Scheduler,
                        format!(
                            "Check of a person followed in {} failed: {error:#}",
                            library.name
                        ),
                    );
                }
            }
        }
        Ok(())
    }

    /// Checks one follow: what its plugin finds that it has not seen is added (on its
    /// first check, only seen). Only when it is due and not being checked already; a
    /// follow of a plugin rate limited is left due.
    pub async fn check_person_follow(&self, library_id: &str, id: &str) -> RsResult<()> {
        let Some(_checking) = Checking::claim(id) else {
            return Ok(());
        };
        let store = self.store.get_library_store(library_id)?;
        // Read once claimed: a check that just ended has moved it on.
        let Some(stored) = store.get_person_follow(id).await? else {
            return Ok(());
        };
        let follow = stored.follow;
        if stored.next_check > now() || paused_plugins(now()).contains(&follow.plugin) {
            return Ok(());
        }
        let Some(person) = store.get_person(&follow.person).await? else {
            store.remove_person_follow(&follow.id).await?;
            self.send_person_follow(library_id, ElementAction::Deleted, follow, vec![]);
            return Ok(());
        };
        let now = now();
        let found = match self.follow_plugin(library_id, &follow.plugin).await {
            Ok(plugin) => {
                self.plugin_manager
                    .lookup_one(person_media_query(person, None, None), plugin)
                    .await
            }
            Err(error) => Err((format!("{error:#}"), 404)),
        };
        let found: Vec<Item> = match found {
            Ok(found) => items(found.map(|found| found.results).unwrap_or_default()),
            Err((message, code)) => {
                if code == 429 {
                    PAUSED_PLUGINS
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(follow.plugin.clone(), now + RATE_LIMIT_PAUSE);
                }
                let failures = follow.failures + 1;
                let check = PersonFollowCheck {
                    last_checked: now,
                    next_check: next_check(now, failures),
                    started: stored.started,
                    added: 0,
                    failures,
                    last_error: Some(message),
                };
                return self
                    .record_check(library_id, &follow.id, check, vec![])
                    .await;
            }
        };

        let keys: Vec<String> = found.iter().map(|item| item.key.clone()).collect();
        if !stored.started {
            store.add_person_follow_seen(&follow.id, keys).await?;
            let check = PersonFollowCheck {
                last_checked: now,
                next_check: next_check(now, 0),
                started: true,
                ..Default::default()
            };
            return self
                .record_check(library_id, &follow.id, check, vec![])
                .await;
        }

        let seen = store.get_person_follow_seen(&follow.id, keys).await?;
        let mut added = vec![];
        let mut done = vec![];
        let mut last_error = None;
        for item in unseen(found, &seen) {
            let mut failed = None;
            for request in item.requests {
                let (ids, error) = self.add_followed(library_id, &follow.person, request).await;
                added.extend(ids);
                failed = error.or(failed);
            }
            match failed {
                None => done.push(item.key),
                Some(error) => {
                    log_error(
                        LogServiceType::Scheduler,
                        format!("Adding {} for a person followed failed: {error}", item.key),
                    );
                    last_error = Some(error);
                }
            }
        }
        store.add_person_follow_seen(&follow.id, done).await?;
        if !added.is_empty() {
            log_info(
                LogServiceType::Scheduler,
                format!("Added {} medias of a person followed", added.len()),
            );
        }
        let check = PersonFollowCheck {
            last_checked: now,
            next_check: next_check(now, 0),
            started: true,
            added: added.len() as u32,
            failures: 0,
            last_error,
        };
        self.record_check(library_id, &follow.id, check, added)
            .await
    }

    async fn record_check(
        &self,
        library_id: &str,
        id: &str,
        check: PersonFollowCheck,
        added: Vec<String>,
    ) -> RsResult<()> {
        let store = self.store.get_library_store(library_id)?;
        store.update_person_follow_check(id, check).await?;
        if let Some(stored) = store.get_person_follow(id).await? {
            self.send_person_follow(library_id, ElementAction::Updated, stored.follow, added);
        }
        Ok(())
    }

    /// Adds an item found for a person followed, tagged with them, as the person's
    /// lookup add does: every file of a post of several. Already in the library is not
    /// an error. The medias added, and why it failed (in part).
    async fn add_followed(
        &self,
        library_id: &str,
        person_id: &str,
        request: RsRequest,
    ) -> (Vec<String>, Option<String>) {
        let result = self.download_followed(library_id, person_id, request).await;
        let resolved = match outcome(result) {
            Outcome::Added(medias) => return (medias, None),
            Outcome::Failed(error) => return (vec![], Some(error)),
            Outcome::Files(resolved) => resolved,
        };
        let (mut added, mut failed) = (vec![], None);
        for file in resolved.files.clone().unwrap_or_default() {
            let mut one = resolved.clone();
            one.selected_file = Some(file.name);
            let result = self.download_followed(library_id, person_id, one).await;
            match outcome(result) {
                Outcome::Added(medias) => added.extend(medias),
                Outcome::Failed(error) => failed = Some(error),
                Outcome::Files(_) => failed = Some("A file of the post has files".into()),
            }
        }
        (added, failed)
    }

    async fn download_followed(
        &self,
        library_id: &str,
        person_id: &str,
        request: RsRequest,
    ) -> RsResult<Vec<String>> {
        let mut groups = vec![RsGroupDownload {
            requests: vec![request],
            group: false,
            ..Default::default()
        }];
        bind_downloads_to_person(&mut groups, person_id);
        let medias = self
            .download_library_url(library_id, groups.remove(0), &ConnectedUser::ServerAdmin)
            .await?;
        Ok(medias.into_iter().map(|media| media.id).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rs_plugin_common_interfaces::request::RsRequestFiles;

    #[test]
    fn checks_are_daily_and_wait_longer_after_failures() {
        for (failures, days) in [(0, 1), (1, 1), (2, 2), (3, 4), (4, 8), (9, 8)] {
            let next = next_check(0, failures);
            assert!(
                (FOLLOW_INTERVAL * days..FOLLOW_INTERVAL * days + FOLLOW_JITTER).contains(&next),
                "{failures} failures: {next}"
            );
        }
    }

    fn post(code: &str) -> RsRequest {
        RsRequest {
            url: format!("https://www.instagram.com/p/{code}/"),
            ..Default::default()
        }
    }

    fn group(requests: Vec<RsRequest>) -> RsGroupDownload {
        RsGroupDownload {
            requests,
            ..Default::default()
        }
    }

    #[test]
    fn what_is_not_seen_is_added_oldest_first() {
        let seen = HashSet::from([seen_key(&post("B"))]);
        let found = ["D", "C", "B", "A"].map(|code| group(vec![post(code)]));
        let keys: Vec<String> = unseen(items(found.into()), &seen)
            .into_iter()
            .map(|item| item.key)
            .collect();
        assert_eq!(
            keys,
            [post("A"), post("C"), post("D")].map(|p| seen_key(&p))
        );
    }

    #[test]
    fn a_group_found_is_one_item_with_all_its_requests() {
        let found = items(vec![
            group(vec![post("A"), post("A2")]),
            group(vec![]),
            group(vec![post("B")]),
        ]);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].key, seen_key(&post("A")));
        assert_eq!(found[0].requests.len(), 2);
    }

    #[test]
    fn already_in_the_library_is_added_without_error() {
        assert_eq!(
            outcome(Ok(vec!["m1".into()])),
            Outcome::Added(vec!["m1".into()])
        );
        let existing = crate::domain::media::Media::default();
        let duplicate =
            Err(Error::Duplicate("m1".into(), crate::domain::MediaElement::Media(existing)).into());
        assert_eq!(outcome(duplicate), Outcome::Added(vec![]));
        let several = RsRequest {
            files: Some(vec![RsRequestFiles {
                name: "a.jpg".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert!(matches!(
            outcome(Err(Error::NeedFileSelection(several).into())),
            Outcome::Files(resolved) if resolved.files.as_ref().is_some_and(|files| files.len() == 1)
        ));
        assert!(matches!(
            outcome(Err(Error::NotFound("gone".into()).into())),
            Outcome::Failed(_)
        ));
    }

    #[test]
    fn a_follow_is_checked_once_at_a_time() {
        let first = Checking::claim("follow-a").unwrap();
        assert!(Checking::claim("follow-a").is_none());
        assert!(Checking::claim("follow-b").is_some());
        drop(first);
        assert!(Checking::claim("follow-a").is_some());
    }

    #[test]
    fn an_item_is_seen_by_its_link() {
        let request = RsRequest {
            url: "https://cdn/1.jpg".into(),
            origin_url: Some("https://www.instagram.com/p/A/".into()),
            ..Default::default()
        };
        assert_eq!(seen_key(&request), "https://www.instagram.com/p/A/");
        let bare = RsRequest {
            url: "https://www.instagram.com/p/B/".into(),
            ..Default::default()
        };
        assert_eq!(seen_key(&bare), "https://www.instagram.com/p/B/");
    }
}
