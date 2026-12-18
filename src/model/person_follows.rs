//! People followed on a lookup plugin: the person's search run once a day by the
//! server, what is new queued for the user to import or dismiss ("Follow", the import
//! queue) or added to the library at once ("Auto import").
//!
//! A follow is a person and one plugin. In a library of photos, it is a lookup plugin
//! and its media lookup of the person (`/people/:id/search`: Instagram for their
//! Instagram link) finds posts. In a library of books, movies or shows, it is a
//! metadata plugin and its search of the titles of the person (an author's books, an
//! actor's movies) finds titles, as Found Online does.
//!
//! Its first check records what the plugin finds as seen and adds nothing: what the
//! user saw when following is theirs to add by hand. Each later check reads the
//! plugin's first page and takes every item it has not seen, oldest first, but the posts
//! published before the person was followed ([`is_older`]): an account added to their
//! links later brings none of those. Queued, an item
//! is seen at once; dismissing it later keeps it seen. Imported (at once or from the
//! queue), a post is added as the person's lookup add does (`download_library_url`, a
//! post of several files adding them all, tagged with the person), a title as a
//! metadata search's add does (with its people, series and tags), read whole from the
//! plugin by its ids first and with the person among its people. An item already in
//! the library (added by hand) is not an error: a post is the media already there,
//! given the person when it lacks them. An auto import that fails is not
//! seen: the next check tries it again; a queued item that fails stays queued, with
//! why.
//!
//! So as not to be banned, checks are few and spread out: each follow once a day (plus
//! up to an hour, so follows made together drift apart), one check per plugin each
//! time the task runs (every [`FOLLOWS_TASK_INTERVAL`] seconds), and a plugin that
//! answers 429 (rate limited) is left alone for [`RATE_LIMIT_PAUSE`]. A check that
//! fails waits twice as long each time, up to 8 days; the follow shows why. A plugin
//! whose credential was refused (401, see `plugins::credentials`) is not called at
//! all: its follows stay due, with no failure counted, and are checked at the first
//! pass once someone signs in again.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use nanoid::nanoid;
use rand::Rng;
use rs_plugin_common_interfaces::{
    PluginType, RsRequest,
    domain::{
        ElementAction, ItemWithRelations,
        external_images::ImageType,
        library::LibraryType,
        person::{Person, PersonWithRoles},
        person_follow::{
            PersonFollow, PersonFollowForAdd, PersonFollowMode, PersonFollowWithAction,
            PersonFollowsMessage, PersonQueueIds, PersonQueueMessage, PersonQueued,
            PersonQueuedContent, PersonQueuedWithAction,
        },
        rs_ids::RsIds,
    },
    lookup::{
        RsLookupBook, RsLookupMetadataResult, RsLookupMetadataResultWrapper, RsLookupMovie,
        RsLookupPerson, RsLookupPersonFilter, RsLookupQuery, RsLookupSerie,
    },
    request::RsGroupDownload,
};

use super::{
    ModelController,
    blockers::{BlockedJob, Seen, blocker_need, plugin_need, waiting_message},
    error::{Error, Result},
    plugins::PluginQuery,
    store::sql::library::person_follows::{PersonFollowCheck, StoredPersonFollow},
    users::ConnectedUser,
};
use crate::{
    domain::{
        blocker::{BlockedWork, BlockedWorkKind, BlockerNeed},
        library::LibraryRole,
        plugin::PluginWithCredential,
    },
    error::{RsError, RsResult},
    plugins::credentials::{CREDENTIAL_REFUSED, fingerprint},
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

type Claims = LazyLock<Mutex<HashSet<String>>>;

/// Follows being checked: a follow is checked once at a time.
static CHECKING: Claims = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Queued items being imported: an item is imported once at a time.
static IMPORTING: Claims = LazyLock::new(|| Mutex::new(HashSet::new()));

/// A follow claimed for a check, or a queued item for an import, released when
/// dropped.
struct Claim(&'static Claims, String);

impl Claim {
    /// None when it is claimed already.
    fn new(claims: &'static Claims, id: &str) -> Option<Self> {
        let mut claimed = claims.lock().unwrap_or_else(|e| e.into_inner());
        claimed
            .insert(id.to_string())
            .then(|| Claim(claims, id.to_string()))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.1);
    }
}

/// The queued items `ids` claimed for an import or a dismissal, by id, but those
/// claimed already.
fn claim_queued(ids: &[String]) -> HashMap<String, Claim> {
    ids.iter()
        .filter_map(|id| Some((id.clone(), Claim::new(&IMPORTING, id)?)))
        .collect()
}

fn claimed_ids(claims: &HashMap<String, Claim>) -> Vec<String> {
    claims.keys().cloned().collect()
}

fn importing(id: &str) -> bool {
    IMPORTING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(id)
}

fn now() -> i64 {
    get_time().as_millis() as i64
}

/// Why a check or an import failed: the message, the plugin's code (429: rate
/// limited), and what a person must do first when it met a blocker (it then waits on
/// it, no failure).
#[derive(Debug, Clone, PartialEq)]
struct Failure {
    message: String,
    code: i32,
    blocked: Option<BlockerNeed>,
}

impl Failure {
    fn new(message: impl Into<String>, code: i32) -> Self {
        Self {
            message: message.into(),
            code,
            blocked: None,
        }
    }

    /// The failure of a call of `plugin`: its message and code, and the blocker they
    /// say it met (401, 428).
    fn of_plugin(plugin: &PluginWithCredential, (message, code): (String, i32)) -> Self {
        let credential = plugin.credential.as_ref().map(|c| c.id.as_str());
        Self {
            blocked: plugin_need(&plugin.plugin.id, credential, code, &message),
            message,
            code,
        }
    }

    fn blocked(need: BlockerNeed) -> Self {
        Self {
            message: waiting_message(&need),
            code: 0,
            blocked: Some(need),
        }
    }
}

/// A blocker met, with the work that waits on it once its claim is let go of.
type Blocked = (BlockerNeed, BlockedWork, Seen);

/// What runs a follow's check again once its blocker is done.
fn follow_job(library_id: &str, follow: &str) -> BlockedJob {
    BlockedJob::CheckFollow {
        library: library_id.to_string(),
        follow: follow.to_string(),
    }
}

/// Leaves a plugin that answered 429 alone for [`RATE_LIMIT_PAUSE`].
fn pause_plugin(plugin: &str) {
    PAUSED_PLUGINS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(plugin.to_string(), now() + RATE_LIMIT_PAUSE);
}

/// The plugins rate limited at `now`.
fn paused_plugins(now: i64) -> HashSet<String> {
    let mut paused = PAUSED_PLUGINS.lock().unwrap_or_else(|e| e.into_inner());
    paused.retain(|_, until| *until > now);
    paused.keys().cloned().collect()
}

/// What a check at `now` that failed with the plugin's `message` and `code` records,
/// after `failures` in a row before it. None when the plugin's credential was
/// refused (401): the follow stays due, with no failure, until someone signs in again.
fn failed_check(
    now: i64,
    started: bool,
    failures: u32,
    message: String,
    code: i32,
) -> Option<PersonFollowCheck> {
    if code == CREDENTIAL_REFUSED {
        return None;
    }
    let failures = failures + 1;
    Some(PersonFollowCheck {
        last_checked: now,
        next_check: next_check(now, failures),
        started,
        added: 0,
        failures,
        last_error: Some(message),
    })
}

/// When the next check is due after one at `now` that failed `failures` times in a
/// row (0: it did not fail): a day, plus up to an hour; failing, 1, 2, 4, then 8 days.
fn next_check(now: i64, failures: u32) -> i64 {
    let days = 1i64 << failures.saturating_sub(1).min(3);
    now + FOLLOW_INTERVAL * days + rand::thread_rng().gen_range(0..FOLLOW_JITTER)
}

/// What a follow remembers of an item found: its link.
pub(super) fn seen_key(request: &RsRequest) -> String {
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

/// How a follow searches, by its library's type.
#[derive(Debug, Clone, PartialEq)]
enum FollowSearch {
    /// A library of photos: the media lookup of the person (lookup plugins).
    Media,
    /// A library of books, movies or shows: the search of the person's titles
    /// (metadata plugins).
    Titles(LibraryType),
}

impl FollowSearch {
    fn of(kind: LibraryType) -> Option<Self> {
        match kind {
            LibraryType::Photos => Some(Self::Media),
            LibraryType::Books | LibraryType::Movies | LibraryType::Shows => {
                Some(Self::Titles(kind))
            }
            LibraryType::Iptv | LibraryType::Other => None,
        }
    }

    fn plugin_type(&self) -> PluginType {
        match self {
            Self::Media => PluginType::Lookup,
            Self::Titles(_) => PluginType::LookupMetadata,
        }
    }
}

/// The query metadata plugins get for the titles of a person, as Found Online's: by
/// name, the person as a filter (their ids in the sources).
fn person_titles_query(kind: LibraryType, person: Person) -> Option<RsLookupQuery> {
    let name = person.name.trim().to_string();
    let mut ids: RsIds = person.into();
    ids.remove("redseat");
    let people = Some(vec![RsLookupPersonFilter {
        name: Some(name.clone()),
        ids: (!ids.is_empty()).then_some(ids),
        role: None,
    }]);
    let name = Some(name);
    match kind {
        LibraryType::Books => Some(RsLookupQuery::Book(RsLookupBook {
            name,
            people,
            ..Default::default()
        })),
        LibraryType::Movies => Some(RsLookupQuery::Movie(RsLookupMovie {
            name,
            people,
            ..Default::default()
        })),
        LibraryType::Shows => Some(RsLookupQuery::Serie(RsLookupSerie {
            name,
            people,
            ..Default::default()
        })),
        _ => None,
    }
}

/// The source's search of a title found by its ids: its details, people included.
fn title_ids_query(title: &RsLookupMetadataResult) -> Option<RsLookupQuery> {
    let ids = title.extract_ids()?;
    ids.as_best_external()?;
    let ids = Some(ids);
    match title {
        RsLookupMetadataResult::Book(_) => Some(RsLookupQuery::Book(RsLookupBook {
            ids,
            ..Default::default()
        })),
        RsLookupMetadataResult::Movie(_) => Some(RsLookupQuery::Movie(RsLookupMovie {
            ids,
            ..Default::default()
        })),
        RsLookupMetadataResult::Serie(_) => Some(RsLookupQuery::Serie(RsLookupSerie {
            ids,
            ..Default::default()
        })),
        _ => None,
    }
}

/// Whether two have an id of a source in common (not the library's own).
fn share_external_id(a: &RsIds, b: &RsIds) -> bool {
    let a: HashSet<String> = a.as_all_external_ids().into_iter().collect();
    b.as_all_external_ids().iter().any(|id| a.contains(id))
}

/// The title to add: its details read by its ids (the one sharing an id with it), the
/// search's people, tags, series and images where they lack them; with the person
/// followed among its people, unless it has them already.
fn title_to_import(
    found: RsLookupMetadataResultWrapper,
    details: Vec<RsLookupMetadataResultWrapper>,
    person: Option<Person>,
) -> RsLookupMetadataResultWrapper {
    let ids = found.metadata.extract_ids().unwrap_or_default();
    let whole = details.into_iter().find(|detail| {
        std::mem::discriminant(&detail.metadata) == std::mem::discriminant(&found.metadata)
            && (detail.metadata.extract_ids()).is_some_and(|other| share_external_id(&ids, &other))
    });
    let mut title = match whole {
        Some(mut whole) => {
            if let Some(searched) = found.relations {
                let relations = whole.relations.get_or_insert_with(Default::default);
                fn or_found<T>(field: &mut Option<Vec<T>>, found: Option<Vec<T>>) {
                    if field.as_ref().is_none_or(Vec::is_empty) {
                        *field = found;
                    }
                }
                or_found(&mut relations.people_details, searched.people_details);
                or_found(&mut relations.tags_details, searched.tags_details);
                or_found(&mut relations.series_details, searched.series_details);
                or_found(&mut relations.ext_images, searched.ext_images);
            }
            whole
        }
        None => found,
    };
    if let Some(person) = person {
        let relations = title.relations.get_or_insert_with(Default::default);
        let people = relations.people_details.get_or_insert_with(Vec::new);
        let ids: RsIds = person.clone().into();
        let credited = people.iter().any(|credit| {
            credit.person.id == person.id
                || share_external_id(&ids, &RsIds::from(credit.person.clone()))
        });
        if !credited {
            people.push(PersonWithRoles {
                person,
                ..Default::default()
            });
        }
    }
    title
}

/// An item a plugin found, seen by `key`: a post (the requests of its group, seen by
/// the link of the first) or a title (seen by its best id in the source).
#[derive(Debug)]
struct Item {
    key: String,
    name: Option<String>,
    thumbnail: Option<RsRequest>,
    date: Option<i64>,
    content: PersonQueuedContent,
}

fn items(groups: Vec<RsGroupDownload>) -> Vec<Item> {
    groups
        .into_iter()
        .filter_map(|group| {
            let first = group.requests.first()?;
            Some(Item {
                key: seen_key(first),
                name: first.title.clone().or_else(|| group.group_filename.clone()),
                // The group's, else the first of its requests'.
                thumbnail: group.group_thumbnail.clone().or_else(|| {
                    (group.requests.iter()).find_map(|r| r.thumbnail.as_deref().cloned())
                }),
                date: first.created,
                content: PersonQueuedContent::Requests {
                    requests: group.requests,
                },
            })
        })
        .collect()
}

fn title_items(results: Vec<RsLookupMetadataResultWrapper>) -> Vec<Item> {
    results
        .into_iter()
        .filter_map(|result| {
            let key = result.metadata.extract_ids()?.as_best_external()?;
            let (name, date) = match &result.metadata {
                RsLookupMetadataResult::Book(book) => (book.name.clone(), book.airdate),
                RsLookupMetadataResult::Movie(movie) => (movie.name.clone(), movie.airdate),
                RsLookupMetadataResult::Serie(serie) => (serie.name.clone(), None),
                _ => return None,
            };
            let images = result
                .relations
                .as_ref()
                .and_then(|relations| relations.ext_images.as_ref());
            let thumbnail = images.and_then(|images| {
                let poster = images
                    .iter()
                    .find(|image| image.kind == Some(ImageType::Poster));
                Some(poster.or(images.first())?.url.clone())
            });
            Some(Item {
                key,
                name: Some(name),
                thumbnail,
                date,
                content: PersonQueuedContent::Metadata { result },
            })
        })
        .collect()
}

/// Whether the item is a post published before its person was `followed` (ms): two days
/// before, as some sites give only a day, in a local time (36 hours off at most). A
/// title's date is its release, it says nothing of when it was found.
fn is_older(item: &Item, followed: i64) -> bool {
    matches!(item.content, PersonQueuedContent::Requests { .. })
        && item.date.is_some_and(|date| date < followed - 48 * HOUR)
}

/// What the plugin found (newest first) that is new for a person `followed` then (ms):
/// not seen and not older, oldest first.
fn unseen(found: Vec<Item>, seen: &HashSet<String>, followed: i64) -> Vec<Item> {
    let mut unseen: Vec<Item> = found
        .into_iter()
        .filter(|item| !seen.contains(&item.key) && !is_older(item, followed))
        .collect();
    unseen.reverse();
    unseen
}

/// How adding an item ended.
#[derive(Debug, PartialEq)]
enum Outcome {
    /// The medias or titles added. A post already in the library is the media there
    /// (`download_library_url`), a title already there none.
    Added(Vec<String>),
    /// A post of several files (the request resolved, with its files): each is added
    /// on its own.
    Files(RsRequest),
    Failed(Failure),
}

fn outcome(result: RsResult<Vec<String>>) -> Outcome {
    match result {
        Ok(medias) => Outcome::Added(medias),
        // A title added by hand already.
        Err(RsError::Model(Error::Duplicate(_, _))) => Outcome::Added(vec![]),
        Err(RsError::Model(Error::NeedFileSelection(resolved))) => Outcome::Files(resolved),
        Err(error) => match blocker_need(&error) {
            Some(need) => Outcome::Failed(Failure::blocked(need)),
            None => Outcome::Failed(Failure::new(format!("{error:#}"), 500)),
        },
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

    pub(super) fn send_person_queue(
        &self,
        library: &str,
        action: ElementAction,
        items: Vec<PersonQueued>,
    ) {
        if items.is_empty() {
            return;
        }
        self.broadcast_sse(SseEvent::PersonQueue(PersonQueueMessage {
            library: library.to_string(),
            items: items
                .into_iter()
                .map(|item| PersonQueuedWithAction {
                    action: action.clone(),
                    item,
                })
                .collect(),
        }));
    }

    /// How follows of the library search.
    async fn follow_search(&self, library_id: &str) -> RsResult<FollowSearch> {
        let library = self
            .get_library(library_id, &ConnectedUser::ServerAdmin)
            .await?
            .ok_or_else(|| Error::NotFound(format!("No library {library_id}")))?;
        FollowSearch::of(library.kind).ok_or_else(|| {
            Error::NotFound(format!("No one can be followed in library {library_id}")).into()
        })
    }

    /// The plugin `plugin` (its id or path) of the library a follow searches with, and
    /// its source id in the person's searches: its id for a media lookup, its path for
    /// a metadata search.
    async fn follow_plugin(
        &self,
        library_id: &str,
        search: &FollowSearch,
        plugin: &str,
    ) -> RsResult<(PluginWithCredential, String)> {
        let found = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(search.plugin_type()),
                library: Some(library_id.to_string()),
                ..Default::default()
            })
            .await?
            .find(|found| found.plugin.id == plugin || found.plugin.path == plugin)
            .ok_or_else(|| {
                Error::NotFound(format!("No plugin {plugin} in library {library_id}"))
            })?;
        let source = match search {
            FollowSearch::Media => found.plugin.id.clone(),
            FollowSearch::Titles(_) => found.plugin.path.clone(),
        };
        Ok((found, source))
    }

    /// Whether a credential an import of the follow uses is refused: its plugin's, or
    /// the library's (a library storing its files with a plugin).
    async fn follow_credential_refused(&self, library_id: &str, follow: &PersonFollow) -> bool {
        let mut credentials = vec![];
        if let Ok(search) = self.follow_search(library_id).await {
            if let Ok((plugin, _)) = self
                .follow_plugin(library_id, &search, &follow.plugin)
                .await
            {
                credentials.extend(plugin.credential);
            }
        }
        if let Ok(Some(library)) = self.store.get_library(library_id).await {
            if let Some(id) = library.credentials {
                if let Ok(Some(credential)) = self.store.get_credential(&id).await {
                    credentials.push(credential);
                }
            }
        }
        let refusals = &self.plugin_manager.credential_refusals;
        credentials
            .iter()
            .any(|credential| refusals.is_refused(&credential.id, fingerprint(credential)))
    }

    /// What the plugin finds of the person, newest first; the plugin's error and its
    /// code (429: rate limited).
    async fn find_for_follow(
        &self,
        library_id: &str,
        follow: &PersonFollow,
        person: Person,
    ) -> std::result::Result<Vec<Item>, Failure> {
        let search = self
            .follow_search(library_id)
            .await
            .map_err(|error| Failure::new(format!("{error:#}"), 404))?;
        let (plugin, _) = self
            .follow_plugin(library_id, &search, &follow.plugin)
            .await
            .map_err(|error| Failure::new(format!("{error:#}"), 404))?;
        let failed = |error| Failure::of_plugin(&plugin, error);
        match search {
            FollowSearch::Media => {
                // Read now, and kept for the person's page: see `person_lookups`.
                let person_id = person.id.clone();
                let query = person_media_query(person, None, None);
                let found = self
                    .read_person_media(library_id, &person_id, query, plugin.clone())
                    .await
                    .map_err(failed)?;
                Ok(items(found.map(|found| found.results).unwrap_or_default()))
            }
            FollowSearch::Titles(kind) => {
                let Some(query) = person_titles_query(kind, person) else {
                    return Ok(vec![]);
                };
                let found = self
                    .plugin_manager
                    .lookup_metadata_one(query, plugin.clone())
                    .await
                    .map_err(failed)?;
                Ok(title_items(
                    found.map(|found| found.results).unwrap_or_default(),
                ))
            }
        }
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

    /// Follows the person on a plugin (the same follow, in the mode asked, when they
    /// already are), and records at once what it finds as seen.
    pub async fn add_person_follow(
        &self,
        library_id: &str,
        person_id: &str,
        add: PersonFollowForAdd,
        user: &ConnectedUser,
    ) -> RsResult<PersonFollow> {
        user.check_library_role(library_id, LibraryRole::Write)?;
        let person = self.saved_person(library_id, person_id, user).await?;
        let search = self.follow_search(library_id).await?;
        let (_, source) = self.follow_plugin(library_id, &search, &add.plugin).await?;
        let store = self.store.get_library_store(library_id)?;
        let now = now();
        let new = StoredPersonFollow {
            follow: PersonFollow {
                id: nanoid!(),
                person: person.id,
                plugin: source,
                mode: add.mode,
                created: now,
                ..Default::default()
            },
            next_check: now,
            started: false,
        };
        let (stored, added) = store.add_person_follow(new).await?;
        let mut follow = stored.follow.clone();
        if !added {
            if follow.mode != add.mode {
                store
                    .update_person_follow_mode(&follow.id, add.mode)
                    .await?;
                follow.mode = add.mode;
                self.send_person_follow(library_id, ElementAction::Updated, follow.clone(), vec![]);
            }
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
                // Waiting on a blocker: checked again once it is done.
                if (self.blockers).is_waiting(&follow_job(&library.id, &stored.follow.id)) {
                    continue;
                }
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

    /// Checks one follow: what its plugin finds that it has not seen is queued or added
    /// (on its first check, only seen). Only when it is due and not being checked
    /// already; a follow of a plugin rate limited is left due.
    ///
    /// Meeting a blocker, it waits on it once its claim is let go of (a solve meanwhile
    /// runs it again, see `model::blockers`).
    pub async fn check_person_follow(&self, library_id: &str, id: &str) -> RsResult<()> {
        let blocked = {
            let Some(_checking) = Claim::new(&CHECKING, id) else {
                return Ok(());
            };
            self.check_claimed(library_id, id).await?
        };
        if let Some((need, work, seen)) = blocked {
            self.wait_on(seen, need, work, follow_job(library_id, id));
        }
        Ok(())
    }

    /// The check of a follow claimed: the blocker it met, with the work waiting on it.
    async fn check_claimed(&self, library_id: &str, id: &str) -> RsResult<Option<Blocked>> {
        let store = self.store.get_library_store(library_id)?;
        // Read once claimed: a check that just ended has moved it on.
        let Some(stored) = store.get_person_follow(id).await? else {
            return Ok(None);
        };
        let follow = stored.follow;
        if stored.next_check > now() || paused_plugins(now()).contains(&follow.plugin) {
            return Ok(None);
        }
        let Some(person) = store.get_person(&follow.person).await? else {
            store.remove_person_follow(&follow.id).await?;
            self.send_person_follow(library_id, ElementAction::Deleted, follow, vec![]);
            return Ok(None);
        };
        let now = now();
        let person_name = person.name.clone();
        // When the search starts: a blocker closed since makes what it meets stale.
        let searched = self.blockers.seen();
        let found = match self.find_for_follow(library_id, &follow, person).await {
            Ok(found) => found,
            Err(failure) => {
                // Met a blocker: it stays due, no failure, checked again once done.
                if let Some(need) = failure.blocked {
                    let work = BlockedWork {
                        kind: BlockedWorkKind::FollowCheck,
                        library: Some(library_id.to_string()),
                        name: Some(person_name),
                    };
                    return Ok(Some((need, work, searched)));
                }
                if failure.code == 429 {
                    pause_plugin(&follow.plugin);
                }
                let Some(check) = failed_check(
                    now,
                    stored.started,
                    follow.failures,
                    failure.message,
                    failure.code,
                ) else {
                    return Ok(None);
                };
                self.record_check(library_id, &follow.id, check, vec![])
                    .await?;
                return Ok(None);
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
            self.record_check(library_id, &follow.id, check, vec![])
                .await?;
            return Ok(None);
        }

        let seen = store.get_person_follow_seen(&follow.id, keys).await?;
        let unseen = unseen(found, &seen, follow.created);
        let (count, added, last_error, refused, blocked) = match follow.mode {
            PersonFollowMode::Queue => {
                let queued = self.queue_found(library_id, &follow, unseen, now).await?;
                (queued, vec![], None, false, None)
            }
            PersonFollowMode::Import => {
                let (added, last_error, refused, blocked) =
                    self.import_found(library_id, &follow, unseen).await?;
                (added.len() as u32, added, last_error, refused, blocked)
            }
        };
        let check = PersonFollowCheck {
            last_checked: now,
            // An import refused its credential: the rest waits for a new sign-in, due.
            next_check: if refused || blocked.is_some() {
                now
            } else {
                next_check(now, 0)
            },
            started: true,
            added: count,
            failures: 0,
            last_error,
        };
        self.record_check(library_id, &follow.id, check, added)
            .await?;
        Ok(blocked)
    }

    /// The rest of a post an automatic import added a part of before meeting `need`:
    /// queued, seen at once, waiting on the blocker as a queued import does.
    async fn queue_rest(
        &self,
        library_id: &str,
        follow: &PersonFollow,
        rest: Item,
        need: &BlockerNeed,
        seen: Seen,
    ) -> RsResult<()> {
        let store = self.store.get_library_store(library_id)?;
        let item = PersonQueued {
            id: nanoid!(),
            person: follow.person.clone(),
            follow: follow.id.clone(),
            plugin: follow.plugin.clone(),
            key: rest.key.clone(),
            found: now(),
            name: rest.name,
            thumbnail: rest.thumbnail,
            date: rest.date,
            content: rest.content,
            importing: false,
            last_error: Some(waiting_message(need)),
        };
        let queued = store.add_person_queued(vec![item]).await?;
        store
            .add_person_follow_seen(&follow.id, vec![rest.key])
            .await?;
        for item in &queued {
            let work = BlockedWork {
                kind: BlockedWorkKind::QueueImport,
                library: Some(library_id.to_string()),
                name: item.name.clone(),
            };
            let job = BlockedJob::QueueImport {
                library: library_id.to_string(),
                item: item.id.clone(),
            };
            self.wait_on(seen, need.clone(), work, job);
        }
        self.send_person_queue(library_id, ElementAction::Added, queued);
        Ok(())
    }

    /// Puts the items in the import queue, seen at once: how many were queued.
    async fn queue_found(
        &self,
        library_id: &str,
        follow: &PersonFollow,
        found: Vec<Item>,
        now: i64,
    ) -> RsResult<u32> {
        let store = self.store.get_library_store(library_id)?;
        let keys: Vec<String> = found.iter().map(|item| item.key.clone()).collect();
        let items = found
            .into_iter()
            .map(|item| PersonQueued {
                id: nanoid!(),
                person: follow.person.clone(),
                follow: follow.id.clone(),
                plugin: follow.plugin.clone(),
                key: item.key,
                found: now,
                name: item.name,
                thumbnail: item.thumbnail,
                date: item.date,
                content: item.content,
                importing: false,
                last_error: None,
            })
            .collect();
        let queued = store.add_person_queued(items).await?;
        store.add_person_follow_seen(&follow.id, keys).await?;
        let count = queued.len() as u32;
        if count > 0 {
            log_info(
                LogServiceType::Scheduler,
                format!("Queued {count} items of a person followed"),
            );
        }
        self.send_person_queue(library_id, ElementAction::Added, queued);
        Ok(count)
    }

    /// Adds the items to the library, each seen once added: the medias or titles
    /// added, why the last that failed did, whether a credential was refused, and the
    /// blocker it met (the rest waits for it, see [`Self::check_person_follow`]).
    async fn import_found(
        &self,
        library_id: &str,
        follow: &PersonFollow,
        found: Vec<Item>,
    ) -> RsResult<(Vec<String>, Option<String>, bool, Option<Blocked>)> {
        let store = self.store.get_library_store(library_id)?;
        let mut added = vec![];
        let mut done = vec![];
        let mut last_error = None;
        let mut refused = false;
        let mut blocked = None;
        for item in found {
            // When it starts: a blocker closed since makes what it meets stale.
            let seen = self.blockers.seen();
            let (ids, failed, rest) = self
                .import_content(library_id, &follow.person, &follow.plugin, item.content)
                .await;
            let partly = !ids.is_empty();
            added.extend(ids);
            match failed {
                None => done.push(item.key),
                // Met a blocker: the rest waits for it to be done (the follow stays
                // due, checked again then), no failure.
                Some(Failure {
                    blocked: Some(need),
                    ..
                }) => {
                    // A part of the post added already: the rest of it waits in the
                    // import queue, the post seen, so the next check doesn't add it again.
                    if let Some(rest) = rest.filter(|_| partly) {
                        let rest = Item {
                            key: item.key.clone(),
                            name: item.name.clone(),
                            thumbnail: item.thumbnail.clone(),
                            date: item.date,
                            content: rest,
                        };
                        self.queue_rest(library_id, follow, rest, &need, seen)
                            .await?;
                    }
                    let work = BlockedWork {
                        kind: BlockedWorkKind::AutoImport,
                        library: Some(library_id.to_string()),
                        name: item.name.clone(),
                    };
                    blocked = Some((need, work, seen));
                    break;
                }
                Some(Failure {
                    message: error,
                    code,
                    ..
                }) => {
                    log_error(
                        LogServiceType::Scheduler,
                        format!("Adding {} for a person followed failed: {error}", item.key),
                    );
                    last_error = Some(error);
                    // Rate limited: the rest waits for the plugin's pause to end.
                    if code == 429 {
                        pause_plugin(&follow.plugin);
                        break;
                    }
                    // Credential refused: the rest waits for a new sign-in. A download
                    // doesn't always answer the plugin's 401, so its credentials are read.
                    if code == CREDENTIAL_REFUSED
                        || self.follow_credential_refused(library_id, follow).await
                    {
                        refused = true;
                        break;
                    }
                }
            }
        }
        store.add_person_follow_seen(&follow.id, done).await?;
        if !added.is_empty() {
            log_info(
                LogServiceType::Scheduler,
                format!(
                    "Added {} medias or titles of a person followed",
                    added.len()
                ),
            );
        }
        Ok((added, last_error, refused, blocked))
    }

    /// Adds what a follow found: the medias or titles added, and why it failed (in
    /// part). Already in the library is not an error.
    async fn import_content(
        &self,
        library_id: &str,
        person_id: &str,
        plugin: &str,
        content: PersonQueuedContent,
    ) -> (Vec<String>, Option<Failure>, Option<PersonQueuedContent>) {
        match content {
            PersonQueuedContent::Requests { requests } => {
                let (mut added, mut failed) = (vec![], None);
                let mut requests = requests.into_iter();
                while let Some(request) = requests.next() {
                    let (ids, error, left) =
                        self.add_followed(library_id, person_id, request).await;
                    added.extend(ids);
                    let blocked = error.as_ref().is_some_and(|error| error.blocked.is_some());
                    failed = error.or(failed);
                    // A blocker met: the rest of the post waits for it too, the requests
                    // and files added before it not again.
                    if blocked {
                        let rest = left.into_iter().chain(requests).collect();
                        return (
                            added,
                            failed,
                            Some(PersonQueuedContent::Requests { requests: rest }),
                        );
                    }
                }
                (added, failed, None)
            }
            PersonQueuedContent::Metadata { result } => {
                let title = match self
                    .found_title(library_id, person_id, plugin, result)
                    .await
                {
                    Ok(title) => title,
                    Err(failure) => return (vec![], Some(failure), None),
                };
                match outcome(self.add_found_title(library_id, title).await) {
                    Outcome::Added(ids) => (ids, None, None),
                    Outcome::Failed(failure) => (vec![], Some(failure), None),
                    Outcome::Files(_) => (
                        vec![],
                        Some(Failure::new("A title has no files to choose", 500)),
                        None,
                    ),
                }
            }
        }
    }

    /// The title a metadata source found, read whole from it by its ids (a search's
    /// result may lack its people), with the person followed among its people. The
    /// plugin's error and its code (429: rate limited).
    async fn found_title(
        &self,
        library_id: &str,
        person_id: &str,
        plugin: &str,
        found: RsLookupMetadataResultWrapper,
    ) -> std::result::Result<RsLookupMetadataResultWrapper, Failure> {
        let failed = |error: RsError| Failure::new(format!("{error:#}"), 500);
        let details = match title_ids_query(&found.metadata) {
            Some(query) => {
                let search = self.follow_search(library_id).await.map_err(failed)?;
                let (plugin, _) =
                    (self.follow_plugin(library_id, &search, plugin).await).map_err(failed)?;
                let details = (self
                    .plugin_manager
                    .lookup_metadata_one(query, plugin.clone()))
                .await
                .map_err(|(error, code)| {
                    let failure = Failure::of_plugin(&plugin, (error, code));
                    Failure {
                        message: format!("The title's details ({code}): {}", failure.message),
                        ..failure
                    }
                })?;
                details.map(|details| details.results).unwrap_or_default()
            }
            None => vec![],
        };
        let store = self.store.get_library_store(library_id).map_err(failed)?;
        let person = (store.get_person(person_id).await).map_err(|error| failed(error.into()))?;
        Ok(title_to_import(found, details, person))
    }

    /// Adds a book, movie or show a metadata source found, with its people, series and
    /// tags, as a metadata search's add does.
    async fn add_found_title(
        &self,
        library_id: &str,
        result: RsLookupMetadataResultWrapper,
    ) -> RsResult<Vec<String>> {
        let admin = &ConnectedUser::ServerAdmin;
        let relations = result.relations;
        let id = match result.metadata {
            RsLookupMetadataResult::Book(item) => {
                let book = ItemWithRelations { item, relations };
                (self
                    .add_book(library_id, book, true, true, true, admin)
                    .await?)
                    .item
                    .id
            }
            RsLookupMetadataResult::Movie(item) => {
                let movie = ItemWithRelations { item, relations };
                (self
                    .add_movie_with_relations(library_id, movie, admin)
                    .await?)
                    .item
                    .id
            }
            RsLookupMetadataResult::Serie(item) => {
                let serie = ItemWithRelations { item, relations };
                (self
                    .add_serie_with_relations(library_id, serie, admin)
                    .await?)
                    .item
                    .id
            }
            _ => {
                return Err(
                    Error::NotFound("Found neither a book, a movie nor a show".into()).into(),
                );
            }
        };
        Ok(vec![id])
    }

    /// The library's import queue: what follows found, waiting for the user.
    pub async fn get_person_queue(
        &self,
        library_id: &str,
        user: &ConnectedUser,
    ) -> RsResult<Vec<PersonQueued>> {
        user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let mut items = store.get_person_queue(None).await?;
        for item in &mut items {
            item.importing = importing(&item.id);
        }
        Ok(items)
    }

    /// Takes items out of the import queue, but those being imported: they stay seen,
    /// so no check queues them again. The items dismissed.
    pub async fn dismiss_person_queued(
        &self,
        library_id: &str,
        ids: PersonQueueIds,
        user: &ConnectedUser,
    ) -> RsResult<Vec<PersonQueued>> {
        user.check_library_role(library_id, LibraryRole::Write)?;
        let store = self.store.get_library_store(library_id)?;
        // Claimed as an import is, so an import and a dismissal never both proceed.
        let claims = claim_queued(&ids.ids);
        let items = store.get_person_queued(claimed_ids(&claims)).await?;
        let ids = items.iter().map(|item| item.id.clone()).collect();
        store.remove_person_queued(ids).await?;
        drop(claims);
        self.send_person_queue(library_id, ElementAction::Deleted, items.clone());
        Ok(items)
    }

    /// Imports queued items, one after the other in the background, but those being
    /// imported already. Each one is `Updated` (`importing`) at once, then `Deleted`
    /// once imported, or `Updated` with why it failed, staying queued. The items
    /// being imported.
    pub async fn import_person_queued(
        &self,
        library_id: &str,
        ids: PersonQueueIds,
        user: &ConnectedUser,
    ) -> RsResult<Vec<PersonQueued>> {
        user.check_library_role(library_id, LibraryRole::Write)?;
        let claimed = self.claim_for_import(library_id, &ids.ids).await?;
        let items: Vec<PersonQueued> = claimed.iter().map(|(item, _)| item.clone()).collect();
        let (mc, library_id) = (self.clone(), library_id.to_string());
        tokio::spawn(async move { mc.import_claimed(&library_id, claimed).await });
        Ok(items)
    }

    /// Imports queued items now, one after the other (a blocker done, its imports run
    /// again), but those being imported already.
    pub(super) async fn import_queued_now(
        &self,
        library_id: &str,
        ids: Vec<String>,
    ) -> RsResult<()> {
        let claimed = self.claim_for_import(library_id, &ids).await?;
        self.import_claimed(library_id, claimed).await;
        Ok(())
    }

    /// The queued items `ids` claimed for an import, but those claimed already, each
    /// `Updated` (`importing`).
    async fn claim_for_import(
        &self,
        library_id: &str,
        ids: &[String],
    ) -> RsResult<Vec<(PersonQueued, Claim)>> {
        let store = self.store.get_library_store(library_id)?;
        // Claimed before they are read: one dismissed meanwhile is not imported.
        let mut claims = claim_queued(ids);
        let claimed: Vec<(PersonQueued, Claim)> =
            (store.get_person_queued(claimed_ids(&claims)).await?)
                .into_iter()
                .filter_map(|mut item| {
                    let claim = claims.remove(&item.id)?;
                    item.importing = true;
                    item.last_error = None;
                    Some((item, claim))
                })
                .collect();
        drop(claims);
        let items: Vec<PersonQueued> = claimed.iter().map(|(item, _)| item.clone()).collect();
        self.send_person_queue(library_id, ElementAction::Updated, items);
        Ok(claimed)
    }

    async fn import_claimed(&self, library_id: &str, claimed: Vec<(PersonQueued, Claim)>) {
        for (item, claim) in claimed {
            if let Err(error) = self.import_queued(library_id, item, claim).await {
                log_error(
                    LogServiceType::Scheduler,
                    format!("Import of a queued item failed: {error:#}"),
                );
            }
        }
    }

    /// A queued item whose blocker was dismissed: its import failed with `message`.
    pub(super) async fn fail_waiting_import(
        &self,
        library_id: &str,
        id: &str,
        message: &str,
    ) -> RsResult<()> {
        let store = self.store.get_library_store(library_id)?;
        let Some(claim) = Claim::new(&IMPORTING, id) else {
            return Ok(());
        };
        let Some(mut item) = store.get_person_queued(vec![id.to_string()]).await?.pop() else {
            return Ok(());
        };
        store
            .set_person_queued_error(id, Some(message.to_string()))
            .await?;
        drop(claim);
        item.importing = false;
        item.last_error = Some(message.to_string());
        self.send_person_queue(library_id, ElementAction::Updated, vec![item]);
        Ok(())
    }

    /// A follow whose blocker was dismissed: its check failed with `message`.
    pub(super) async fn fail_waiting_check(
        &self,
        library_id: &str,
        id: &str,
        message: &str,
    ) -> RsResult<()> {
        // Claimed as a check: a check running now records its own end.
        let Some(_checking) = Claim::new(&CHECKING, id) else {
            return Ok(());
        };
        let store = self.store.get_library_store(library_id)?;
        let Some(stored) = store.get_person_follow(id).await? else {
            return Ok(());
        };
        // Checked since it waited: its failure is no longer news.
        if stored.next_check > now() {
            return Ok(());
        }
        let failures = stored.follow.failures;
        let Some(check) = failed_check(now(), stored.started, failures, message.to_string(), 500)
        else {
            return Ok(());
        };
        self.record_check(library_id, id, check, vec![]).await
    }

    async fn import_queued(
        &self,
        library_id: &str,
        mut item: PersonQueued,
        claim: Claim,
    ) -> RsResult<()> {
        let seen = self.blockers.seen();
        let store = self.store.get_library_store(library_id)?;
        let mut blocked = None;
        let failed = if paused_plugins(now()).contains(&item.plugin) {
            Some("The source is rate limited: try again later".to_string())
        } else {
            let (added, failed, rest) = self
                .import_content(library_id, &item.person, &item.plugin, item.content.clone())
                .await;
            if let Some(Failure { code: 429, .. }) = failed {
                pause_plugin(&item.plugin);
            }
            // Met a blocker: it stays queued, waiting, imported again once done. What it
            // added already is not part of it anymore: the rerun adds only the rest.
            if let Some(Failure {
                blocked: Some(need),
                ..
            }) = &failed
            {
                blocked = Some(need.clone());
                if let Some(rest) = rest.filter(|_| !added.is_empty()) {
                    store.set_person_queued_content(&item.id, &rest).await?;
                    item.content = rest;
                }
            }
            failed.map(|failure| failure.message)
        };
        let work = BlockedWork {
            kind: BlockedWorkKind::QueueImport,
            library: Some(library_id.to_string()),
            name: item.name.clone(),
        };
        let job = BlockedJob::QueueImport {
            library: library_id.to_string(),
            item: item.id.clone(),
        };
        match failed {
            None => {
                store.remove_person_queued(vec![item.id.clone()]).await?;
                drop(claim);
                item.importing = false;
                self.send_person_queue(library_id, ElementAction::Deleted, vec![item]);
            }
            Some(error) => {
                store
                    .set_person_queued_error(&item.id, Some(error.clone()))
                    .await?;
                drop(claim);
                item.importing = false;
                item.last_error = Some(error);
                self.send_person_queue(library_id, ElementAction::Updated, vec![item]);
            }
        }
        // Waits once written and its claim let go of: a solve or a dismissal meanwhile
        // finds it free (see `model::blockers`).
        if let Some(need) = blocked {
            self.wait_on(seen, need, work, job);
        }
        Ok(())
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
    /// an error. The medias added, why it failed (in part), and when it met a blocker
    /// what is left to add: the request, or the files of its post not added yet (each
    /// a request of its selected file).
    async fn add_followed(
        &self,
        library_id: &str,
        person_id: &str,
        request: RsRequest,
    ) -> (Vec<String>, Option<Failure>, Vec<RsRequest>) {
        let result = (self.download_followed(library_id, person_id, request.clone())).await;
        let resolved = match outcome(result) {
            Outcome::Added(medias) => return (medias, None, vec![]),
            Outcome::Failed(failure) => {
                let rest = match failure.blocked {
                    Some(_) => vec![request],
                    None => vec![],
                };
                return (vec![], Some(failure), rest);
            }
            Outcome::Files(resolved) => resolved,
        };
        let (mut added, mut failed) = (vec![], None);
        let mut files = (resolved.files.clone().unwrap_or_default())
            .into_iter()
            .map(|file| {
                let mut one = resolved.clone();
                one.selected_file = Some(file.name);
                // Each file is its own download, with its own progress.
                one.upload_id = None;
                one
            });
        while let Some(one) = files.next() {
            let result = (self.download_followed(library_id, person_id, one.clone())).await;
            match outcome(result) {
                Outcome::Added(medias) => added.extend(medias),
                Outcome::Failed(failure) => {
                    if failure.blocked.is_some() {
                        let rest = std::iter::once(one).chain(files).collect();
                        return (added, Some(failure), rest);
                    }
                    failed = Some(failure);
                }
                Outcome::Files(_) => {
                    failed = Some(Failure::new("A file of the post has files", 500))
                }
            }
        }
        (added, failed, vec![])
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
        // The import waits on a blocker met, not the download.
        let medias = self
            .download_for_import(library_id, groups.remove(0), &ConnectedUser::ServerAdmin)
            .await?;
        Ok(medias.into_iter().map(|media| media.id).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rs_plugin_common_interfaces::request::RsRequestFiles;

    #[test]
    fn an_import_meeting_a_blocker_waits_on_it() {
        let need = BlockerNeed::Verify {
            domain: "a.example".into(),
            url: "https://a.example/check".into(),
        };
        let blocked = outcome(Err(Error::Blocked(need.clone()).into()));
        assert_eq!(blocked, Outcome::Failed(Failure::blocked(need)));
        let failed = outcome(Err(Error::NotFound("gone".into()).into()));
        assert!(matches!(
            failed,
            Outcome::Failed(Failure {
                blocked: None,
                code: 500,
                ..
            })
        ));
        // A plugin's 401 or 428 is a blocker, another code a failure.
        let plugin = PluginWithCredential {
            plugin: crate::domain::plugin::Plugin {
                id: "p1".into(),
                ..Default::default()
            },
            credential: None,
        };
        let refused = Failure::of_plugin(&plugin, ("session ended".into(), 401));
        assert!(
            matches!(refused.blocked, Some(BlockerNeed::SignIn { ref plugin, credential: None, .. }) if plugin == "p1")
        );
        let check = Failure::of_plugin(&plugin, ("https://www.a.example/c".into(), 428));
        assert!(
            matches!(check.blocked, Some(BlockerNeed::Verify { ref domain, .. }) if domain == "a.example")
        );
        assert!(
            Failure::of_plugin(&plugin, ("slow down".into(), 429))
                .blocked
                .is_none()
        );
    }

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
        let keys: Vec<String> = unseen(items(found.into()), &seen, 0)
            .into_iter()
            .map(|item| item.key)
            .collect();
        assert_eq!(
            keys,
            [post("A"), post("C"), post("D")].map(|p| seen_key(&p))
        );
    }

    #[test]
    fn a_post_older_than_the_follow_is_not_new() {
        let followed = 100 * 24 * HOUR;
        let dated = |code: &str, created| {
            group(vec![RsRequest {
                created,
                ..post(code)
            }])
        };
        let found = vec![
            dated("new", Some(followed + HOUR)),
            // Maybe new: a site's local day.
            dated("same day", Some(followed - 36 * HOUR)),
            dated("old", Some(followed - 49 * HOUR)),
            dated("no date", None),
        ];
        let keys: Vec<String> = unseen(items(found), &HashSet::new(), followed)
            .into_iter()
            .map(|item| item.key)
            .collect();
        assert_eq!(
            keys,
            ["no date", "same day", "new"].map(|code| seen_key(&post(code)))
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
        assert!(matches!(
            &found[0].content,
            PersonQueuedContent::Requests { requests } if requests.len() == 2
        ));
    }

    #[test]
    fn a_post_s_picture_is_the_group_s_else_the_first_of_its_requests() {
        let thumbnail = RsRequest {
            referer: Some("https://site.example/".into()),
            ..RsRequest::from_url("https://images.example/th/a.jpg")
        };
        let with_thumbnail = RsRequest {
            thumbnail: Some(Box::new(thumbnail.clone())),
            ..post("A2")
        };
        let found = items(vec![
            group(vec![post("A"), with_thumbnail.clone()]),
            RsGroupDownload {
                group_thumbnail: Some(RsRequest::from_url("https://images.example/g.jpg")),
                ..group(vec![with_thumbnail])
            },
            group(vec![post("B")]),
        ]);
        assert_eq!(found[0].thumbnail, Some(thumbnail));
        assert_eq!(
            found[1].thumbnail,
            Some(RsRequest::from_url("https://images.example/g.jpg"))
        );
        assert_eq!(found[2].thumbnail, None);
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
        let first = Claim::new(&CHECKING, "follow-a").unwrap();
        assert!(Claim::new(&CHECKING, "follow-a").is_none());
        assert!(Claim::new(&CHECKING, "follow-b").is_some());
        // An import claims apart from a check.
        assert!(Claim::new(&IMPORTING, "follow-a").is_some());
        drop(first);
        assert!(Claim::new(&CHECKING, "follow-a").is_some());
    }

    #[test]
    fn a_title_imported_is_read_whole_with_the_person_followed() {
        use rs_plugin_common_interfaces::domain::{
            Relations, external_images::ExternalImage, movie::Movie,
        };
        let movie = |name: &str, imdb: &str| {
            RsLookupMetadataResult::Movie(Movie {
                name: name.into(),
                imdb: Some(imdb.into()),
                ..Default::default()
            })
        };
        let credit = |id: &str, imdb: &str| PersonWithRoles {
            person: Person {
                id: id.into(),
                imdb: Some(imdb.into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let followed = Person {
            id: "alice".into(),
            name: "Alice".into(),
            imdb: Some("nm1".into()),
            ..Default::default()
        };
        let searched = RsLookupMetadataResultWrapper {
            metadata: movie("Heat", "tt1"),
            relations: Some(Relations {
                ext_images: Some(vec![ExternalImage::default()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            title_ids_query(&searched.metadata),
            Some(RsLookupQuery::Movie(RsLookupMovie {
                ids: searched.metadata.extract_ids(),
                ..Default::default()
            }))
        );

        // Its details: the one with its id, its cast, the search's images where it has none.
        let other = RsLookupMetadataResultWrapper {
            metadata: movie("Other", "tt2"),
            ..Default::default()
        };
        let whole = RsLookupMetadataResultWrapper {
            metadata: movie("Heat (1995)", "tt1"),
            relations: Some(Relations {
                people_details: Some(vec![credit("source:pacino", "nm2")]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let title = title_to_import(searched.clone(), vec![other, whole], Some(followed.clone()));
        let RsLookupMetadataResult::Movie(item) = &title.metadata else {
            panic!("a movie");
        };
        assert_eq!(item.name, "Heat (1995)");
        let relations = title.relations.expect("relations");
        let people: Vec<&str> = (relations.people_details.iter().flatten())
            .map(|credit| credit.person.id.as_str())
            .collect();
        assert_eq!(people, ["source:pacino", "alice"]);
        assert_eq!(relations.ext_images.map(|images| images.len()), Some(1));

        // Credited already by one of their ids: not twice. No details: the search's.
        let mut credited = searched;
        credited.relations = Some(Relations {
            people_details: Some(vec![credit("source:alice", "nm1")]),
            ..Default::default()
        });
        let title = title_to_import(credited, vec![], Some(followed));
        let people = title
            .relations
            .and_then(|relations| relations.people_details);
        assert_eq!(people.map(|people| people.len()), Some(1));
    }

    #[test]
    fn a_check_refused_its_credential_stays_due_without_a_failure() {
        assert!(failed_check(10, true, 2, "sign in again".into(), 401).is_none());

        let check = failed_check(10, true, 2, "boom".into(), 500).unwrap();
        assert_eq!(check.failures, 3);
        // 3 failures in a row: 4 days.
        let four_days = 10 + FOLLOW_INTERVAL * 4;
        assert!((four_days..four_days + FOLLOW_JITTER).contains(&check.next_check));
        assert_eq!(check.last_error.as_deref(), Some("boom"));
        assert!(check.started);
        // Forbidden content is a failure like any other.
        assert_eq!(
            failed_check(10, false, 0, "private".into(), 403)
                .unwrap()
                .failures,
            1
        );
    }

    #[test]
    fn a_plugin_rate_limited_is_left_alone_for_a_while() {
        pause_plugin("rate-limited-plugin");
        assert!(paused_plugins(now()).contains("rate-limited-plugin"));
        assert!(!paused_plugins(now() + RATE_LIMIT_PAUSE + 1).contains("rate-limited-plugin"));
    }

    #[test]
    fn a_queued_item_is_claimed_by_one_import_or_dismissal_at_a_time() {
        let ids = vec!["claim-a".to_string(), "claim-b".to_string()];
        let first = claim_queued(&ids[..1]);
        let second = claim_queued(&ids);
        assert_eq!(claimed_ids(&second), ["claim-b"]);
        drop(first);
        assert_eq!(claimed_ids(&claim_queued(&ids)), ["claim-a"]);
    }

    #[test]
    fn a_title_found_is_seen_by_its_best_id_with_its_poster() {
        use rs_plugin_common_interfaces::domain::{
            Relations, external_images::ExternalImage, movie::Movie,
        };
        let image = |kind, url: &str| ExternalImage {
            kind: Some(kind),
            url: RsRequest {
                url: url.into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let movie = RsLookupMetadataResultWrapper {
            metadata: RsLookupMetadataResult::Movie(Movie {
                name: "Heat".into(),
                imdb: Some("tt0113277".into()),
                airdate: Some(5),
                ..Default::default()
            }),
            relations: Some(Relations {
                ext_images: Some(vec![
                    image(ImageType::Background, "https://img/back.jpg"),
                    image(ImageType::Poster, "https://img/poster.jpg"),
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };
        // Without an id in the source, it can't be told apart: left out.
        let unknown = RsLookupMetadataResultWrapper {
            metadata: RsLookupMetadataResult::Movie(Movie {
                name: "?".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let found = title_items(vec![movie.clone(), unknown]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key, "imdb:tt0113277");
        assert_eq!(found[0].name.as_deref(), Some("Heat"));
        assert_eq!(found[0].date, Some(5));
        assert_eq!(
            found[0].thumbnail.as_ref().map(|t| t.url.as_str()),
            Some("https://img/poster.jpg")
        );
        assert_eq!(
            found[0].content,
            PersonQueuedContent::Metadata { result: movie }
        );
    }

    #[test]
    fn titles_are_searched_by_the_person_as_found_online_does() {
        let person = Person {
            id: "local".into(),
            name: " Michael Mann ".into(),
            imdb: Some("nm0000520".into()),
            ..Default::default()
        };
        let Some(RsLookupQuery::Movie(query)) =
            person_titles_query(LibraryType::Movies, person.clone())
        else {
            panic!("a movie search");
        };
        assert_eq!(query.name.as_deref(), Some("Michael Mann"));
        let filter = &query.people.unwrap()[0];
        assert_eq!(filter.name.as_deref(), Some("Michael Mann"));
        let ids = filter.ids.as_ref().unwrap();
        assert_eq!(ids.get("imdb"), Some("nm0000520"));
        assert!(!ids.has("redseat"));
        assert!(matches!(
            person_titles_query(LibraryType::Books, person.clone()),
            Some(RsLookupQuery::Book(_))
        ));
        assert!(matches!(
            person_titles_query(LibraryType::Shows, person.clone()),
            Some(RsLookupQuery::Serie(_))
        ));
        assert_eq!(
            FollowSearch::of(LibraryType::Photos),
            Some(FollowSearch::Media)
        );
        assert_eq!(FollowSearch::of(LibraryType::Iptv), None);
        assert_eq!(
            FollowSearch::of(LibraryType::Books).map(|search| search.plugin_type()),
            Some(PluginType::LookupMetadata)
        );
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

    /// A controller with the library `library` (files in `root`), its blockers written.
    async fn controller(root: &std::path::Path) -> ModelController {
        use crate::domain::library::{LibraryType, ServerLibrary};
        let mc = ModelController::for_tests("library").await;
        mc.start_blockers().await.unwrap();
        let library = ServerLibrary {
            id: "library".into(),
            name: "Library".into(),
            source: "PathProvider".into(),
            root: Some(root.to_string_lossy().to_string()),
            kind: LibraryType::Photos,
            ..Default::default()
        };
        mc.store.add_library(library.clone()).await.unwrap();
        mc.cache_update_library(library).await;
        mc
    }

    #[tokio::test]
    async fn an_import_meeting_a_blocker_waits_once_its_claim_is_let_go_of() {
        let root = tempfile::tempdir().unwrap();
        let mc = controller(root.path()).await;
        let need = crate::model::blockers::verify_need("https://www.a.example/check").unwrap();
        mc.blockers.open(need.clone(), mc.blockers.seen());
        let store = mc.store.get_library_store("library").unwrap();
        let id = "q-import-waits";
        store
            .add_person_queued(vec![PersonQueued {
                id: id.into(),
                person: "p1".into(),
                follow: "f1".into(),
                plugin: "plugin".into(),
                key: "https://cdn.a.example/post/1".into(),
                found: 1,
                name: Some("A post".into()),
                content: PersonQueuedContent::Requests {
                    requests: vec![RsRequest::from_url("https://cdn.a.example/post/1.jpg")],
                },
                ..Default::default()
            }])
            .await
            .unwrap();
        mc.import_queued_now("library", vec![id.into()])
            .await
            .unwrap();
        // Stays queued, saying what it waits for, no longer claimed.
        assert!(!importing(id));
        let item = store.get_person_queued(vec![id.into()]).await.unwrap();
        assert_eq!(
            item[0].last_error.as_deref(),
            Some("Waiting for an anti-bot check on a.example")
        );
        let open = mc.blockers.list();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].waiting.len(), 1);
        assert_eq!(open[0].waiting[0].kind, BlockedWorkKind::QueueImport);
        assert!(mc.blockers.is_waiting(&BlockedJob::QueueImport {
            library: "library".into(),
            item: id.into(),
        }));
    }

    #[tokio::test]
    async fn a_dismissal_never_counts_a_failure_of_a_check_running() {
        let mc = ModelController::for_tests("library").await;
        let store = mc.store.get_library_store("library").unwrap();
        let id = "f-dismissal-while-checking";
        store
            .add_person_follow(StoredPersonFollow {
                follow: PersonFollow {
                    id: id.into(),
                    person: "p1".into(),
                    plugin: "plugin".into(),
                    created: 1,
                    ..Default::default()
                },
                next_check: 0,
                started: true,
            })
            .await
            .unwrap();
        // A check runs: it records its own end.
        let checking = Claim::new(&CHECKING, id).unwrap();
        mc.fail_waiting_check("library", id, "Dismissed")
            .await
            .unwrap();
        let follow = store.get_person_follow(id).await.unwrap().unwrap();
        assert_eq!(follow.follow.failures, 0);
        drop(checking);
        mc.fail_waiting_check("library", id, "Dismissed")
            .await
            .unwrap();
        let follow = store.get_person_follow(id).await.unwrap().unwrap();
        assert_eq!(follow.follow.failures, 1);
        assert!(Claim::new(&CHECKING, id).is_some());
    }
}
