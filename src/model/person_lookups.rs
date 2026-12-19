//! The medias of a person found online (their posts, `/people/:id/search`), kept by
//! the server: a lookup plugin is read at most once in [`RESULTS_KEPT`] for the same
//! page of the same person, unless the user asks to read it again (`refresh`). A read
//! of a site is slow and, with an account, counts against it.
//!
//! What is kept is a page of one plugin's results, "nothing found" included, in the
//! library's database (`person_lookups`), whoever asked for it: a person's page or the
//! daily check of a follow (`person_follows`), which always reads the plugin. A read
//! that fails is not kept, and a refresh that fails answers what was kept. A page
//! holding a file link that may expire is not kept either ([`may_expire`]). Its key is
//! the plugin, its credential and the query: a person whose name, ids or links change
//! is read again.
//!
//! The pictures shown for the results are kept too, small, in files of the server
//! (`.cache/lookup_pictures/{library}`): their links on the sites expire. Each is named
//! after its post and its link's path, so a later read of the same posts fetches only
//! the new ones. They are fetched as soon as the results are read; their thumbnail
//! requests hold their id (`RsRequest::saved_picture`), by which the thumbnail routes
//! answer them ([`ModelController::saved_picture`]). Without the file, a thumbnail is
//! read from its link as any other.
//!
//! A result showing no picture whose link is read when it is added (a file host's page
//! a post links to) gets the picture of its link ([`name_link_pictures`]), found only
//! the first time a client shows it ([`ModelController::saved_picture`]): its link is
//! read through the request plugins (gallery-dl's sites included), and the thumbnail of
//! the file it gives is kept as any other picture. The file's name becomes the title of
//! the results kept that have none. A link without a picture is read again an hour
//! later at the earliest.
//!
//! Those the library already has are marked in each answer (`RsGroupDownload::in_library`,
//! [`ModelController::mark_in_library`]), never in what is kept: a media is added or
//! removed meanwhile.
//!
//! An hourly pass drops the results past [`RESULTS_KEPT`] and the pictures neither
//! they nor the import queue use. Nothing is kept for a library encrypted by its
//! clients (`crypt`). For one encrypted by the server they are kept as they are: its
//! password hides files from their storage, and these stay with the server, as the
//! password does.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use nanoid::nanoid;
use rs_plugin_common_interfaces::{
    PluginType, RsFileType, RsRequest,
    domain::person::Person,
    lookup::RsLookupQuery,
    request::{RsGroupDownload, RsRequestStatus},
    url::{RsLink, RsLinkType},
};
use tokio::{
    fs,
    io::AsyncReadExt,
    sync::{Semaphore, mpsc},
};

use super::{
    ModelController,
    blockers::{BlockedJob, plugin_need},
    image_files::{IMAGE_EXTENSION, MAX_IMAGE_BYTES},
    medias::origin_file,
    person_follows::{person_media_query, seen_key},
    plugins::{PluginQuery, plugin_matches_sources},
    store::sql::library::person_lookups::StoredPersonLookup,
    users::ConnectedUser,
};
use crate::{
    domain::{
        blocker::{BlockedWork, BlockedWorkKind},
        library::LibraryRole,
        plugin::PluginWithCredential,
    },
    error::RsResult,
    plugins::{sources::SourceRead, url::LookupSourceResults},
    server::{get_server_folder_path_array, get_server_local_path},
    tools::{
        file_tools::filename_from_path,
        get_time,
        image_tools::{STORED_IMAGE_FORMAT, THUMB_QUALITY, resize_image_reader},
        log::{LogServiceType, log_error},
        shared_runs::{SharedRuns, key_of},
    },
};

/// How long results are kept (ms): a little more than a day, so the daily check of a
/// follow (up to an hour late) replaces them before they go.
pub const RESULTS_KEPT: i64 = 26 * 3600 * 1000;

/// A picture's longest side, as the resized copies of the library's images.
const PICTURE_SIZE: u32 = 512;
/// Pictures of one plugin fetched at the same time, over all the libraries.
const PICTURES_AT_ONCE: usize = 4;
const PICTURE_TIMEOUT: Duration = Duration::from_secs(30);
/// A picture's file is left alone this long, used or not: the results or the queued
/// item using it may not be stored yet.
const PICTURE_MIN_AGE: Duration = Duration::from_secs(3600);
pub const PICTURES_FOLDER: &str = "lookup_pictures";
/// The most a link is read for its picture.
const LINK_TIMEOUT: Duration = Duration::from_secs(60);
/// The permits of the links read for their picture, over all the libraries; their
/// pictures are fetched with those of [`LINK_PICTURES_FETCH`].
const LINK_PICTURES: &str = "links:read";
const LINK_PICTURES_FETCH: &str = "links:fetch";

/// The most a page of results waits for the url parsers to read its links.
const PARSE_TIMEOUT: Duration = Duration::from_secs(2);

/// By plugin: the pictures of a slow site never hold up those of another.
static PICTURE_PERMITS: LazyLock<Mutex<HashMap<String, Arc<Semaphore>>>> =
    LazyLock::new(Default::default);

fn picture_permits(plugin: &str) -> Arc<Semaphore> {
    let mut permits = (PICTURE_PERMITS.lock()).unwrap_or_else(PoisonError::into_inner);
    (permits.entry(plugin.to_string()))
        .or_insert_with(|| Arc::new(Semaphore::new(PICTURES_AT_ONCE)))
        .clone()
}

/// The pictures being fetched, by library and id: who asks for one waits for it.
static FETCHES: LazyLock<SharedRuns<(String, String), (), String>> =
    LazyLock::new(|| SharedRuns::new(Duration::ZERO, 1));

fn now() -> i64 {
    get_time().as_millis() as i64
}

/// What is asked of a person's medias found online.
#[derive(Debug, Clone, Default)]
pub struct PersonMediaSearch {
    /// Searched in place of their name.
    pub name: Option<String>,
    pub page_key: Option<String>,
    /// The plugins asked (ids or paths), all of them by default.
    pub sources: Option<Vec<String>>,
    /// Reads the plugins, whatever is kept.
    pub refresh: bool,
}

/// The id results are kept by. The credential's id only: never a secret, even hashed.
fn lookup_id(plugin: &PluginWithCredential, query: &RsLookupQuery) -> String {
    let credential = plugin.credential.as_ref().map(|credential| &credential.id);
    key_of(&(&plugin.plugin.id, credential, query))
}

fn is_first_page(query: &RsLookupQuery) -> bool {
    !matches!(query, RsLookupQuery::Person(person) if person.page_key.is_some())
}

/// Whether the results hold a file link that may stop working (signed, for one): a
/// file read as it is, or an item with no page of its own. A page link read by the
/// plugins when it is used gives a new file link each time.
fn may_expire(groups: &[RsGroupDownload]) -> bool {
    groups.iter().flat_map(|group| &group.requests).any(|r| {
        let is_final = matches!(
            r.status,
            RsRequestStatus::FinalPrivate | RsRequestStatus::FinalPublic
        );
        !r.permanent && (is_final || r.origin_url.is_none())
    })
}

/// The path of a picture's link, without what changes from read to read (its host, its
/// signature).
fn picture_path(url: &str) -> &str {
    let link = url.split(['?', '#']).next().unwrap_or_default();
    let address = link.split_once("://").map_or(link, |(_, address)| address);
    address.split_once('/').map_or("", |(_, path)| path)
}

/// Gives the pictures shown for the results the id of their copy, named after their
/// post (what a follow knows it by) and their path: those to fetch. Posts of a same
/// link, on one page or two, so keep their own. Two different pictures of a page never
/// share an id: one left without is read from its link.
fn name_pictures(plugin: &str, groups: &mut [RsGroupDownload]) -> Vec<RsRequest> {
    let mut named: HashMap<String, RsRequest> = HashMap::new();
    for group in groups {
        let Some(key) = group.requests.first().map(seen_key) else {
            continue;
        };
        // The group's picture, and the first of its requests': clients show either.
        let request = (group.requests.iter_mut()).find_map(|r| r.thumbnail.as_deref_mut());
        for thumbnail in group.group_thumbnail.iter_mut().chain(request) {
            let id = key_of(&(plugin, &key, picture_path(&thumbnail.url)));
            thumbnail.saved_picture = (named.get(&id))
                .is_none_or(|other| other.url == thumbnail.url)
                .then(|| id.clone());
            if thumbnail.saved_picture.is_some() {
                named.entry(id).or_insert_with(|| thumbnail.clone());
            }
        }
    }
    named.into_values().collect()
}

/// The id of the picture of a link: its file is named after the link alone.
fn link_picture_id(url: &str) -> String {
    key_of(&("link picture", url))
}

/// Whether a thumbnail is the picture of its link ([`name_link_pictures`]): a page, not
/// a picture, read through the plugins when shown, never read as it is.
pub fn is_link_picture(thumbnail: &RsRequest) -> bool {
    (thumbnail.saved_picture.as_deref()).is_some_and(|id| id == link_picture_id(&thumbnail.url))
}

/// Gives the results showing no picture whose link is read when added the picture of
/// their link, as the group's thumbnail and its first request's (clients show either);
/// its ids. Found when shown: never fetched with the others.
fn name_link_pictures(groups: &mut [RsGroupDownload]) -> Vec<String> {
    let mut ids = vec![];
    for group in groups {
        let has_picture = group.group_thumbnail.is_some()
            || (group.requests.iter()).any(|request| request.thumbnail.is_some());
        let Some(first) = group.requests.first_mut() else {
            continue;
        };
        if has_picture
            || first.status != RsRequestStatus::Unprocessed
            || !first.url.starts_with("http")
        {
            continue;
        }
        let id = link_picture_id(&first.url);
        let picture = RsRequest {
            url: first.url.clone(),
            // Read as it is, a page is no image: never a whole file to download.
            status: RsRequestStatus::FinalPrivate,
            saved_picture: Some(id.clone()),
            ..Default::default()
        };
        first.thumbnail = Some(Box::new(picture.clone()));
        group.group_thumbnail = Some(picture);
        ids.push(id);
    }
    ids
}

/// The title of a file read from a link: its own, else its name without extension.
fn link_title(read: &RsRequest) -> Option<String> {
    // A check, a sign-in or a choice of files: the name is the page's, not a file's.
    if !is_final(read) {
        return None;
    }
    let name = || {
        let name = read.filename.as_deref()?;
        let stem = Path::new(name).file_stem()?.to_str()?;
        Some(stem.to_string())
    };
    (read.title.clone().filter(|title| !is_blank(title)))
        .or_else(name)
        .filter(|title| !is_blank(title))
}

fn is_final(request: &RsRequest) -> bool {
    matches!(
        request.status,
        RsRequestStatus::FinalPrivate | RsRequestStatus::FinalPublic
    )
}

fn is_blank(title: &str) -> bool {
    title.trim().is_empty()
}

/// Whether a request has no title to show.
fn untitled(request: &RsRequest) -> bool {
    request.title.as_deref().is_none_or(is_blank)
}

/// The picture of a file read from a link: its thumbnail, else itself when it is a
/// photo that can be read.
fn link_picture(read: RsRequest) -> Option<RsRequest> {
    if let Some(thumbnail) = read.thumbnail {
        return Some(*thumbnail);
    }
    let is_photo = read.kind == Some(RsFileType::Photo)
        || (read.mime.as_deref()).is_some_and(|mime| mime.starts_with("image/"));
    (is_photo && is_final(&read)).then_some(read)
}

/// The file telling a link was read and gave no picture; swept as any file no results
/// use, after [`PICTURE_MIN_AGE`]: then the link is read again.
fn no_picture_file(id: &str) -> String {
    format!("{id}.none")
}

/// The title found for the picture of a link `id` ([`link_title`]), kept as long as the
/// picture: results read again, or another page showing the link, take it.
fn title_file(id: &str) -> String {
    format!("{id}.title")
}

/// Results kept (their JSON) where those showing the picture `id` and no title are
/// given `title`; `None` when none is.
fn named_results(results: &str, id: &str, title: &str) -> Option<String> {
    let mut found: Option<LookupSourceResults> = serde_json::from_str(results).ok()?;
    let named = (found.as_mut()?.results.iter_mut())
        .filter(|group| {
            let picture = group.group_thumbnail.as_ref();
            picture.and_then(|picture| picture.saved_picture.as_deref()) == Some(id)
        })
        .filter_map(|group| group.requests.first_mut())
        .filter(|request| untitled(request))
        .map(|request| request.title = Some(title.to_string()))
        .count();
    (named > 0)
        .then(|| serde_json::to_string(&found).ok())
        .flatten()
}

/// How many files a request has, as far as its source says: an album has two at least.
fn file_count(request: &RsRequest) -> usize {
    if request.selected_file.is_some() {
        return 1;
    }
    let listed = || request.files.as_ref().map(Vec::len);
    let known = (request.file_count.map(|count| count as usize)).or_else(listed);
    let is_album = request.kind == Some(RsFileType::Album);
    (known.filter(|count| *count > 0)).unwrap_or(if is_album { 2 } else { 1 })
}

/// Marks the downloads the library has ([`RsGroupDownload::in_library`]). `links` is
/// what the url parsers read each one's page link as, and `medias` the origin of the
/// medias that may come from them, with how many files an album holds.
fn mark_downloads(
    downloads: &mut [RsGroupDownload],
    links: &[Option<RsLink>],
    medias: &[(RsLink, Option<usize>)],
) {
    for (download, link) in downloads.iter_mut().zip(links) {
        download.in_library = is_in_library(download, link.as_ref(), medias);
    }
}

/// Whether the library has every file of the download, or one album of them all. A
/// request that is one file of its page (a forum post, whose files are found one by one)
/// is known by its file's name, whichever others are found with it; one that is the page
/// itself, by how many of its files there are. An album doesn't say which files it
/// holds, only how many: it may lack some. In doubt it is not in the library: it could
/// not be added anymore.
fn is_in_library(
    download: &RsGroupDownload,
    link: Option<&RsLink>,
    medias: &[(RsLink, Option<usize>)],
) -> bool {
    let Some(page) = download.requests.first().map(seen_key) else {
        return false;
    };
    // A profile is no post: many of them may have it.
    if link.is_some_and(|link| link.kind == Some(RsLinkType::Profile)) {
        return false;
    }
    let is_of_page = |origin: &RsLink| {
        (origin.platform == "link" && origin.id == page)
            || link.is_some_and(|link| origin.platform == link.platform && origin.id == link.id)
    };
    let medias: Vec<(Option<&str>, Option<usize>)> = (medias.iter())
        .filter(|(origin, _)| is_of_page(origin))
        .map(|(origin, held)| (origin.file.as_deref().filter(|f| !f.is_empty()), *held))
        .collect();
    // One file added twice counts once.
    let names: HashSet<&str> = medias.iter().filter_map(|(file, _)| *file).collect();
    let unnamed = medias.iter().filter(|(file, _)| file.is_none()).count();

    // The parsers drop a fragment: what is left is the page of other files too.
    let is_file = |request: &RsRequest| {
        request.selected_file.is_some()
            || page.contains('#')
            || (request.url != page && file_count(request) == 1)
    };
    let has_file = |request: &RsRequest| {
        origin_file(request).is_some_and(|name| names.contains(name.as_str()))
    };
    let (files, pages): (Vec<&RsRequest>, Vec<&RsRequest>) = download
        .requests
        .iter()
        .partition(|request| is_file(request));
    let count: usize = (download.requests.iter()).map(file_count).sum();
    let whole = filename_from_path(&page);
    let chosen = (download.requests.iter()).any(|request| request.selected_file.is_some());
    let one_album = (!pages.is_empty() || files.len() > 1)
        && !chosen
        && !page.contains('#')
        && (medias.iter()).any(|(file, held)| {
            held.is_some_and(|held| held >= count) && (file.is_none() || *file == whole.as_deref())
        });
    let all_files = files.iter().all(|request| has_file(request));
    one_album || (all_files && (pages.is_empty() || names.len() + unnamed >= count))
}

/// The picture ids the server gives: a SHA-256 in lowercase hexadecimal. Anything else
/// is never looked for among its files.
fn is_picture_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn picture_file(id: &str) -> String {
    format!("{id}.{IMAGE_EXTENSION}")
}

/// Where the pictures of a library are; made when the first is kept.
async fn pictures_folder(library_id: &str) -> RsResult<PathBuf> {
    let folder = get_server_local_path().await?;
    Ok(folder.join(".cache").join(PICTURES_FOLDER).join(library_id))
}

/// `None` for a file or a folder that isn't there.
fn existing<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether the picture is kept; used again, it is as recent as a new one: the results
/// using it may have been stored after a sweep listed those in use.
async fn keep_again(path: &Path) -> std::io::Result<bool> {
    let file = fs::OpenOptions::new().write(true).open(path).await;
    let Some(file) = existing(file)? else {
        return Ok(false);
    };
    file.into_std().await.set_modified(SystemTime::now())?;
    Ok(true)
}

/// Removes the files of `folder` no id of `used` names, but the recent ones. A file
/// gone meanwhile (a picture being written gets its name) is no error.
async fn sweep_pictures(folder: &Path, used: &HashSet<String>, min_age: Duration) -> RsResult<()> {
    let used: HashSet<String> = (used.iter())
        .flat_map(|id| [picture_file(id), title_file(id)])
        .collect();
    let Some(mut entries) = existing(fs::read_dir(folder).await)? else {
        return Ok(());
    };
    while let Some(entry) = entries.next_entry().await? {
        if used.contains(entry.file_name().to_string_lossy().as_ref()) {
            continue;
        }
        // Read now: on Windows an entry holds what it was when listed.
        let Some(metadata) = existing(fs::metadata(entry.path()).await)? else {
            continue;
        };
        let age = SystemTime::now().duration_since(metadata.modified()?);
        if age.unwrap_or_default() >= min_age {
            existing(fs::remove_file(entry.path()).await)?;
        }
    }
    Ok(())
}

/// Gives the results showing the picture of a link, and no title, the title found for
/// it before ([`title_file`]). What was found for them is used again: as recent as new,
/// as [`keep_again`] does for the other pictures.
async fn name_after_found_titles(folder: &Path, groups: &mut [RsGroupDownload]) {
    for group in groups {
        let picture = group
            .group_thumbnail
            .as_ref()
            .filter(|t| is_link_picture(t));
        let Some(id) = picture.and_then(|picture| picture.saved_picture.clone()) else {
            continue;
        };
        keep_again(&folder.join(picture_file(&id))).await.ok();
        if !keep_again(&folder.join(title_file(&id)))
            .await
            .unwrap_or(false)
        {
            continue;
        }
        let Some(first) = group.requests.first_mut().filter(|r| untitled(r)) else {
            continue;
        };
        if let Ok(title) = fs::read_to_string(folder.join(title_file(&id))).await {
            first.title = Some(title).filter(|title| !is_blank(title));
        }
    }
}

impl ModelController {
    /// The person's medias the library's lookup plugins find, each plugin's as it
    /// comes: kept ([`RESULTS_KEPT`]) or read now. A plugin read goes on, and is kept,
    /// when nobody waits for it anymore.
    pub async fn find_person_media(
        &self,
        library_id: &str,
        person: Person,
        search: PersonMediaSearch,
        user: &ConnectedUser,
    ) -> RsResult<mpsc::Receiver<LookupSourceResults>> {
        user.check_library_role(library_id, LibraryRole::Read)?;
        let plugins = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::Lookup),
                library: Some(library_id.to_string()),
                ..Default::default()
            })
            .await?
            .filter(|plugin| plugin_matches_sources(plugin, search.sources.as_deref()));
        let person_id = person.id.clone();
        let person_name = person.name.clone();
        let query = person_media_query(person, search.name.clone(), search.page_key.clone());
        let (tx, rx) = mpsc::channel(16);
        for plugin in plugins {
            let (mc, tx, query) = (self.clone(), tx.clone(), query.clone());
            let (library_id, person_id) = (library_id.to_string(), person_id.clone());
            let person_name = person_name.clone();
            let refresh = search.refresh;
            tokio::spawn(async move {
                let found = mc
                    .kept_person_media(
                        &library_id,
                        (&person_id, &person_name),
                        query,
                        plugin,
                        refresh,
                    )
                    .await;
                if let Some(mut found) = found {
                    let marked =
                        (mc.mark_in_library(&library_id, &person_id, &mut found.results)).await;
                    if let Err(error) = marked {
                        log_error(
                            LogServiceType::Plugin,
                            format!("Finding the posts already in the library failed: {error:#}"),
                        );
                    }
                    // Nobody waits anymore: kept all the same.
                    tx.send(found).await.ok();
                }
            });
        }
        Ok(rx)
    }

    /// Marks the downloads the library already has, tagged with the person
    /// ([`mark_downloads`]): added again, one of another person gets this one too. A media
    /// added from a download holds its page link as its origin, as the url parsers read it
    /// then (a plugin may have come since: the link as it is counts too). When the parsers
    /// are too busy to read them all in [`PARSE_TIMEOUT`], only the links as they are count.
    async fn mark_in_library(
        &self,
        library_id: &str,
        person_id: &str,
        downloads: &mut [RsGroupDownload],
    ) -> RsResult<()> {
        let parsers: Vec<PluginWithCredential> = self
            .get_plugins_with_credential(PluginQuery {
                kind: Some(PluginType::UrlParser),
                library: Some(library_id.to_string()),
                ..Default::default()
            })
            .await?
            .collect();
        let pages: Vec<String> = (downloads.iter())
            .map(|download| download.requests.first().map(seen_key).unwrap_or_default())
            .collect();
        let parse = async {
            let mut links = vec![];
            for page in &pages {
                let parsers = parsers.iter().cloned();
                links.push(self.plugin_manager.parse(page.clone(), parsers).await);
            }
            links
        };
        let links = (tokio::time::timeout(PARSE_TIMEOUT, parse).await)
            .unwrap_or_else(|_| vec![None; pages.len()]);
        let ids = (links.iter().flatten().map(|link| link.id.clone()))
            .chain(pages)
            .collect();
        let store = self.store.get_library_store(library_id)?;
        let medias = store.get_media_origins(person_id, ids).await?;
        mark_downloads(downloads, &links, &medias);
        Ok(())
    }

    /// What is kept of one plugin's results, else what it answers now. A read that met
    /// a blocker (a sign-in, an anti-bot check) waits on it: the blocker's close tells
    /// the client to search again.
    async fn kept_person_media(
        &self,
        library_id: &str,
        (person_id, person_name): (&str, &str),
        query: RsLookupQuery,
        plugin: PluginWithCredential,
        refresh: bool,
    ) -> Option<LookupSourceResults> {
        let kept = self
            .stored_person_media(library_id, &lookup_id(&plugin, &query))
            .await
            .unwrap_or_else(|error| {
                log_error(
                    LogServiceType::Plugin,
                    format!("Reading the results kept of a person failed: {error:#}"),
                );
                None
            });
        let kept = match kept {
            Some(kept) if !refresh => return kept,
            kept => kept.flatten(),
        };
        let name = plugin.plugin.name.clone();
        let (plugin_id, credential) = (
            plugin.plugin.id.clone(),
            plugin.credential.as_ref().map(|c| c.id.clone()),
        );
        let seen = self.blockers.seen();
        match self
            .read_person_media(library_id, person_id, query, plugin)
            .await
        {
            Ok(found) => found,
            Err((error, code)) => {
                if let Some(need) = plugin_need(&plugin_id, credential.as_deref(), code, &error) {
                    self.wait_on(
                        seen,
                        need,
                        BlockedWork {
                            kind: BlockedWorkKind::PersonSearch,
                            library: Some(library_id.to_string()),
                            name: Some(person_name.to_string()),
                        },
                        BlockedJob::None,
                    );
                }
                if code != 404 {
                    log_error(
                        LogServiceType::Plugin,
                        format!("Lookup of a person's medias by {name} failed: {code} {error}"),
                    );
                }
                kept
            }
        }
    }

    /// The results kept as `id`, `None` inside when the plugin found nothing. Kept by
    /// another version of the server, in a form this one can't read: none.
    async fn stored_person_media(
        &self,
        library_id: &str,
        id: &str,
    ) -> RsResult<Option<Option<LookupSourceResults>>> {
        let store = self.store.get_library_store(library_id)?;
        let kept = store.get_person_lookup(id, now() - RESULTS_KEPT).await?;
        Ok(kept.and_then(|kept| serde_json::from_str(&kept).ok()))
    }

    /// Reads one plugin's results and keeps them, with their pictures (fetched in the
    /// background); the plugin's error and its code (429: rate limited).
    pub(super) async fn read_person_media(
        &self,
        library_id: &str,
        person_id: &str,
        query: RsLookupQuery,
        plugin: PluginWithCredential,
    ) -> std::result::Result<Option<LookupSourceResults>, (String, i32)> {
        let mut lookup = StoredPersonLookup {
            id: lookup_id(&plugin, &query),
            person: person_id.to_string(),
            plugin: plugin.plugin.id.clone(),
            asked: now(),
            ..Default::default()
        };
        let first = is_first_page(&query);
        let mut found = self.plugin_manager.lookup_one(query, plugin).await?;
        lookup.checked = now();
        if let Some(found) = &mut found {
            found.checked = Some(lookup.checked);
        }
        match self.store.get_library(library_id).await {
            Ok(Some(library)) if library.crypt != Some(true) => {}
            _ => return Ok(found),
        }
        let (pictures, links) = match &mut found {
            Some(found) => {
                let pictures = name_pictures(&lookup.plugin, &mut found.results);
                let links = name_link_pictures(&mut found.results);
                if let Ok(folder) = pictures_folder(library_id).await {
                    name_after_found_titles(&folder, &mut found.results).await;
                }
                (pictures, links)
            }
            None => (vec![], vec![]),
        };
        let permits = picture_permits(&lookup.plugin);
        lookup.pictures = (pictures.iter())
            .filter_map(|picture| picture.saved_picture.clone())
            .chain(links)
            .collect();
        if let Err(error) = self
            .keep_person_media(library_id, lookup, first, found.as_ref())
            .await
        {
            log_error(
                LogServiceType::Plugin,
                format!("Keeping the results of a person failed: {error:#}"),
            );
        }
        self.fetch_pictures(library_id, pictures, permits);
        Ok(found)
    }

    async fn keep_person_media(
        &self,
        library_id: &str,
        mut lookup: StoredPersonLookup,
        first: bool,
        found: Option<&LookupSourceResults>,
    ) -> RsResult<()> {
        let store = self.store.get_library_store(library_id)?;
        if found.is_some_and(|found| may_expire(&found.results)) {
            store.remove_person_lookup(lookup, first).await?;
            return Ok(());
        }
        lookup.results = serde_json::to_string(&found)?;
        store.save_person_lookup(lookup, first).await?;
        Ok(())
    }

    /// Fetches the pictures not kept yet, in the background, as `permits` allow.
    fn fetch_pictures(&self, library_id: &str, pictures: Vec<RsRequest>, permits: Arc<Semaphore>) {
        for picture in pictures {
            let Some(id) = picture.saved_picture.clone() else {
                continue;
            };
            let (mc, library_id) = (self.clone(), library_id.to_string());
            let permits = permits.clone();
            tokio::spawn(async move {
                let key = (library_id.clone(), id.clone());
                let fetched = FETCHES
                    .run(key, || async move {
                        let fetch = mc.fetch_picture(&library_id, &id, picture, &permits);
                        fetch.await.map_err(|error| format!("{error:#}"))
                    })
                    .await;
                if let Err(error) = fetched {
                    log_error(
                        LogServiceType::Plugin,
                        format!("Keeping the picture of a post failed: {error}"),
                    );
                }
            });
        }
    }

    async fn fetch_picture(
        &self,
        library_id: &str,
        id: &str,
        picture: RsRequest,
        permits: &Semaphore,
    ) -> RsResult<()> {
        let folder = pictures_folder(library_id).await?;
        let path = folder.join(picture_file(id));
        if keep_again(&path).await? {
            return Ok(());
        }
        let _permit = permits.acquire().await;
        // Read as it is, with its headers: no plugin runs.
        let request = RsRequest {
            status: RsRequestStatus::FinalPrivate,
            ..picture
        };
        let image = tokio::time::timeout(PICTURE_TIMEOUT, async {
            let reader = self
                .request_to_reader(library_id, request, &ConnectedUser::ServerAdmin)
                .await?;
            let reader = Box::pin(reader.stream.take(MAX_IMAGE_BYTES));
            let (format, quality) = (STORED_IMAGE_FORMAT, Some(THUMB_QUALITY));
            resize_image_reader(reader, PICTURE_SIZE, format, quality, false).await
        })
        .await
        .map_err(|_| crate::Error::Error("the picture took too long to load".to_string()))??;
        // Whole or not at all: it is read by its name. What a stop leaves is swept.
        fs::create_dir_all(&folder).await?;
        let part = folder.join(format!("{}.part", nanoid!()));
        fs::write(&part, image).await?;
        fs::rename(&part, &path).await?;
        Ok(())
    }

    /// The copy kept of the picture `thumbnail` is, waited for while it is being
    /// fetched, found first for the picture of a link ([`is_link_picture`]); `None`
    /// when there is none, or for a user who can't read the library.
    pub async fn saved_picture(
        &self,
        library_id: &str,
        thumbnail: &RsRequest,
        user: &ConnectedUser,
    ) -> Option<Vec<u8>> {
        let id = (thumbnail.saved_picture.as_deref()).filter(|id| is_picture_id(id))?;
        user.check_library_role(library_id, LibraryRole::Read)
            .ok()?;
        // The library's id comes from the address and names a folder, and an
        // administrator's role is not checked against the libraries there are.
        self.store.get_library_store_optional(library_id)?;
        let folder = pictures_folder(library_id).await.ok()?;
        // Nothing is kept for a library its clients encrypt.
        if is_link_picture(thumbnail)
            && thumbnail.url.starts_with("http")
            && matches!(self.store.get_library(library_id).await, Ok(Some(library)) if library.crypt != Some(true))
        {
            self.find_link_picture(library_id, &folder, id, &thumbnail.url)
                .await;
        }
        FETCHES
            .wait(&(library_id.to_string(), id.to_string()))
            .await;
        fs::read(folder.join(picture_file(id))).await.ok()
    }

    /// Finds the picture of a link when it isn't kept and the link wasn't read for it
    /// lately; a client showing it meanwhile waits for it. Goes on when nobody waits
    /// anymore.
    async fn find_link_picture(&self, library_id: &str, folder: &Path, id: &str, url: &str) {
        for file in [picture_file(id), no_picture_file(id)] {
            if fs::try_exists(folder.join(file)).await.unwrap_or(true) {
                return;
            }
        }
        let (mc, library, id, url) = (
            self.clone(),
            library_id.to_string(),
            id.to_string(),
            url.to_string(),
        );
        // The task holds the run to its end: a client that stops waiting leaves it
        // running, and the next one showing the picture waits for it, never reads again.
        let read = tokio::spawn(async move {
            let key = (library.clone(), id.clone());
            FETCHES
                .run(key, || async move {
                    let found = mc.read_link_picture(&library, &id, &url).await;
                    if found.is_err() {
                        mc.mark_no_picture(&library, &id).await;
                    }
                    found.map_err(|error| format!("{error:#}"))
                })
                .await
        });
        let found = read.await.unwrap_or_else(|error| Err(error.to_string()));
        if let Err(error) = found {
            log_error(
                LogServiceType::Plugin,
                format!("Finding the picture of a link failed: {error}"),
            );
        }
    }

    /// Reads a link for its picture, through the request plugins (gallery-dl's sites
    /// included), and keeps it; the file's name becomes the title of the results kept
    /// that show the picture and have none.
    async fn read_link_picture(&self, library_id: &str, id: &str, url: &str) -> RsResult<()> {
        // Found by a run that ended since it was looked for.
        let folder = pictures_folder(library_id).await?;
        for file in [picture_file(id), no_picture_file(id)] {
            if fs::try_exists(folder.join(file)).await? {
                return Ok(());
            }
        }
        let read = {
            let permits = picture_permits(LINK_PICTURES);
            let _permit = permits.acquire().await;
            let request = RsRequest::from_url(url);
            let library = Some(library_id.to_string());
            let admin = &ConnectedUser::ServerAdmin;
            let read = self.exec_request(request, library, false, None, admin, None);
            tokio::time::timeout(LINK_TIMEOUT, read)
                .await
                .map_err(|_| crate::Error::Error("the link took too long to read".to_string()))??
        };
        let SourceRead::Request(read) = read else {
            self.mark_no_picture(library_id, id).await;
            return Ok(());
        };
        if let Some(title) = link_title(&read)
            && let Err(error) = self.keep_link_title(library_id, id, title).await
        {
            log_error(
                LogServiceType::Plugin,
                format!("Naming the results of a link failed: {error:#}"),
            );
        }
        match link_picture(read) {
            Some(picture) => {
                let permits = picture_permits(LINK_PICTURES_FETCH);
                self.fetch_picture(library_id, id, picture, &permits).await
            }
            None => {
                self.mark_no_picture(library_id, id).await;
                Ok(())
            }
        }
    }

    /// Tells the link of the picture `id` gave none, for a while ([`no_picture_file`]).
    async fn mark_no_picture(&self, library_id: &str, id: &str) {
        let marked = async {
            let folder = pictures_folder(library_id).await?;
            fs::create_dir_all(&folder).await?;
            fs::write(folder.join(no_picture_file(id)), b"").await?;
            RsResult::Ok(())
        };
        if let Err(error) = marked.await {
            log_error(
                LogServiceType::Plugin,
                format!("Marking a link without picture failed: {error:#}"),
            );
        }
    }

    /// Keeps the title found for the picture of a link ([`title_file`]) and gives it to
    /// the results kept showing it that have none.
    async fn keep_link_title(&self, library_id: &str, id: &str, title: String) -> RsResult<()> {
        let folder = pictures_folder(library_id).await?;
        fs::create_dir_all(&folder).await?;
        // Whole or not at all: it is read by its name. What a stop leaves is swept.
        let part = folder.join(format!("{}.part", nanoid!()));
        fs::write(&part, &title).await?;
        fs::rename(&part, folder.join(title_file(id))).await?;
        let store = self.store.get_library_store(library_id)?;
        let picture = id.to_string();
        let update = move |results: &str| named_results(results, &picture, &title);
        store.update_person_lookups_showing(id, update).await?;
        Ok(())
    }

    /// Drops the results kept long enough, then the pictures nothing uses and those of
    /// the libraries removed.
    pub async fn clean_person_lookups(&self) -> RsResult<()> {
        let libraries = self.get_libraries(&ConnectedUser::ServerAdmin).await?;
        for library in &libraries {
            if let Err(error) = self.clean_library_lookups(&library.id).await {
                log_error(
                    LogServiceType::Scheduler,
                    format!(
                        "Cleaning the results kept in {} failed: {error:#}",
                        library.name
                    ),
                );
            }
        }
        let folder = get_server_folder_path_array(vec![".cache", PICTURES_FOLDER]).await?;
        let mut entries = fs::read_dir(folder).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let known = (libraries.iter()).any(|library| name.to_str() == Some(&library.id));
            if !known && entry.file_type().await?.is_dir() {
                fs::remove_dir_all(entry.path()).await?;
            }
        }
        Ok(())
    }

    async fn clean_library_lookups(&self, library_id: &str) -> RsResult<()> {
        let store = self.store.get_library_store(library_id)?;
        store
            .remove_person_lookups_before(now() - RESULTS_KEPT)
            .await?;
        let used = store.get_person_lookup_pictures().await?;
        sweep_pictures(&pictures_folder(library_id).await?, &used, PICTURE_MIN_AGE).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rs_plugin_common_interfaces::lookup::RsLookupPerson;

    fn plugin(id: &str) -> PluginWithCredential {
        let mut plugin = PluginWithCredential::default();
        plugin.plugin.id = id.to_owned();
        plugin
    }

    fn query(name: &str, page_key: Option<&str>) -> RsLookupQuery {
        RsLookupQuery::Person(RsLookupPerson {
            name: Some(name.to_owned()),
            page_key: page_key.map(str::to_owned),
            ..Default::default()
        })
    }

    /// A post (its page link) showing `picture`.
    fn post(code: &str, picture: &str) -> RsGroupDownload {
        let page = format!("https://site.example/p/{code}");
        RsGroupDownload {
            requests: vec![RsRequest {
                permanent: true,
                origin_url: Some(page.clone()),
                thumbnail: Some(Box::new(RsRequest::from_url(picture))),
                ..RsRequest::from_url(page)
            }],
            ..Default::default()
        }
    }

    fn picture_of(group: &RsGroupDownload) -> Option<String> {
        (group.requests[0].thumbnail.as_ref()?.saved_picture).clone()
    }

    /// A post linking to a file host's page, read when added.
    fn post_linking(url: &str) -> RsGroupDownload {
        RsGroupDownload {
            requests: vec![RsRequest {
                origin_url: Some("https://forum.example/posts/1".into()),
                ..RsRequest::from_url(url)
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_link_without_picture_shows_the_picture_of_its_link() {
        let photo = RsGroupDownload {
            requests: vec![RsRequest {
                status: RsRequestStatus::FinalPrivate,
                ..RsRequest::from_url("https://img.example/a.jpg")
            }],
            ..Default::default()
        };
        let mut groups = vec![
            post_linking("https://host.example/f/1"),
            post("a", "https://img.example/a.jpg"),
            photo,
            post_linking("not a link"),
        ];
        let named = name_pictures("p", &mut groups);
        let links = name_link_pictures(&mut groups);
        assert_eq!(links, vec![link_picture_id("https://host.example/f/1")]);
        let picture = groups[0].group_thumbnail.clone().unwrap();
        assert_eq!(groups[0].requests[0].thumbnail.as_deref(), Some(&picture));
        assert!(is_link_picture(&picture));
        // Never read as it is for a whole file.
        assert_eq!(picture.status, RsRequestStatus::FinalPrivate);
        // A plugin's picture stays its own, fetched at once.
        assert!(!is_link_picture(
            &groups[1].requests[0].thumbnail.clone().unwrap()
        ));
        assert_eq!(named.len(), 1);
        // A file read as it is, or no link: no picture to find.
        assert!(groups[2].group_thumbnail.is_none() && groups[3].group_thumbnail.is_none());
        // A picture whose id names another link is no picture of a link.
        let other = RsRequest {
            url: "https://host.example/f/2".into(),
            ..picture
        };
        assert!(!is_link_picture(&other));
    }

    #[test]
    fn the_name_of_a_link_s_file_titles_the_results_without_one() {
        let mut groups = vec![
            post_linking("https://host.example/f/1"),
            post_linking("https://host.example/f/1"),
            post_linking("https://host.example/f/2"),
        ];
        groups[1].requests[0].title = Some("Named".into());
        name_link_pictures(&mut groups);
        let found = Some(LookupSourceResults {
            source_id: "p".into(),
            source_name: "P".into(),
            results: groups,
            next_page_key: None,
            checked: None,
        });
        let results = serde_json::to_string(&found).unwrap();
        let id = link_picture_id("https://host.example/f/1");
        let named = named_results(&results, &id, "clip one").unwrap();
        let named: Option<LookupSourceResults> = serde_json::from_str(&named).unwrap();
        let titles: Vec<Option<String>> = (named.unwrap().results.iter())
            .map(|group| group.requests[0].title.clone())
            .collect();
        assert_eq!(
            titles,
            vec![Some("clip one".into()), Some("Named".into()), None]
        );
        // Nothing to name: left as it is.
        let other = link_picture_id("https://host.example/f/3");
        assert!(named_results(&results, &other, "x").is_none());
        assert!(named_results("null", &id, "x").is_none());
    }

    #[tokio::test]
    async fn results_read_again_take_the_titles_found_for_their_links() {
        let folder = tempfile::tempdir().unwrap();
        let mut groups = vec![
            post_linking("https://host.example/f/1"),
            post_linking("https://host.example/f/1"),
            post_linking("https://host.example/f/2"),
        ];
        groups[1].requests[0].title = Some("Named".into());
        groups[2].requests[0].title = Some(" ".into());
        name_link_pictures(&mut groups);
        let id = link_picture_id("https://host.example/f/1");
        let blank = link_picture_id("https://host.example/f/2");
        std::fs::write(folder.path().join(title_file(&blank)), "clip two").unwrap();
        std::fs::write(folder.path().join(title_file(&id)), "clip one").unwrap();
        name_after_found_titles(folder.path(), &mut groups).await;
        let titles: Vec<Option<&str>> = (groups.iter())
            .map(|group| group.requests[0].title.as_deref())
            .collect();
        assert_eq!(
            titles,
            vec![Some("clip one"), Some("Named"), Some("clip two")]
        );
    }

    #[test]
    fn a_link_read_gives_its_file_s_thumbnail_and_name() {
        let video = RsRequest {
            status: RsRequestStatus::FinalPublic,
            filename: Some("clip one.mp4".into()),
            thumbnail: Some(Box::new(RsRequest::from_url("https://img.example/c.png"))),
            ..RsRequest::from_url("https://cdn.example/c.mp4")
        };
        assert_eq!(link_title(&video).as_deref(), Some("clip one"));
        let titled = RsRequest {
            title: Some("A clip".into()),
            ..video.clone()
        };
        assert_eq!(link_title(&titled).as_deref(), Some("A clip"));
        // A blank title is none: the file's name is taken.
        let blank = RsRequest {
            title: Some("  ".into()),
            ..video.clone()
        };
        assert_eq!(link_title(&blank).as_deref(), Some("clip one"));
        // A check, a sign-in or a choice of files names no file.
        for status in [
            RsRequestStatus::RequireUser,
            RsRequestStatus::NeedFileSelection,
            RsRequestStatus::RequireAdd,
        ] {
            let page = RsRequest {
                status,
                ..video.clone()
            };
            assert!(link_title(&page).is_none());
        }
        assert_eq!(
            link_picture(video.clone())
                .map(|picture| picture.url)
                .as_deref(),
            Some("https://img.example/c.png")
        );
        let photo = RsRequest {
            thumbnail: None,
            mime: Some("image/jpeg".into()),
            ..video.clone()
        };
        assert_eq!(
            link_picture(photo.clone()).unwrap().url,
            "https://cdn.example/c.mp4"
        );
        // A video without thumbnail, or a photo still to read: none.
        let bare = RsRequest {
            thumbnail: None,
            ..video
        };
        assert!(link_picture(bare).is_none());
        let unread = RsRequest {
            status: RsRequestStatus::Unprocessed,
            ..photo
        };
        assert!(link_picture(unread).is_none());
        assert!(link_title(&RsRequest::from_url("https://host.example/d/1")).is_none());
    }

    #[test]
    fn results_are_kept_by_plugin_person_and_page() {
        let id = lookup_id(&plugin("a"), &query("Ann", None));
        assert_eq!(id, lookup_id(&plugin("a"), &query("Ann", None)));
        assert_ne!(id, lookup_id(&plugin("b"), &query("Ann", None)));
        assert_ne!(id, lookup_id(&plugin("a"), &query("Bob", None)));
        assert_ne!(id, lookup_id(&plugin("a"), &query("Ann", Some("13"))));
        assert!(is_first_page(&query("Ann", None)));
        assert!(!is_first_page(&query("Ann", Some("13"))));
    }

    #[test]
    fn a_post_keeps_its_picture_when_its_link_changes() {
        let mut groups = vec![
            post("a", "https://cdn1.example/a.jpg?sig=1"),
            post("b", "https://cdn.example/b.jpg?sig=1"),
        ];
        let pictures = name_pictures("plugin", &mut groups);
        assert_eq!(pictures.len(), 2);
        let (a, b) = (picture_of(&groups[0]), picture_of(&groups[1]));
        assert!(a.as_deref().is_some_and(is_picture_id));
        assert_ne!(a, b);
        assert!(pictures.iter().any(|picture| picture.saved_picture == a));

        let mut again = vec![post("a", "https://cdn2.example/a.jpg?sig=2")];
        name_pictures("plugin", &mut again);
        assert_eq!(picture_of(&again[0]), a);
        name_pictures("another", &mut again);
        assert_ne!(picture_of(&again[0]), a);
    }

    #[test]
    fn different_pictures_never_share_an_id() {
        // A group's own picture, and its first request's.
        let mut group = post("a", "https://cdn.example/first.jpg");
        group.group_thumbnail = Some(RsRequest::from_url("https://cdn.example/cover.jpg"));
        let mut groups = [group];
        assert_eq!(name_pictures("plugin", &mut groups).len(), 2);
        let cover = groups[0].group_thumbnail.as_ref().unwrap();
        assert_ne!(cover.saved_picture, picture_of(&groups[0]));

        // The same picture twice is one.
        let mut group = post("a", "https://cdn.example/a.jpg");
        group.group_thumbnail = Some(RsRequest::from_url("https://cdn.example/a.jpg"));
        let mut groups = [group];
        assert_eq!(name_pictures("plugin", &mut groups).len(), 1);
        let cover = groups[0].group_thumbnail.as_ref().unwrap();
        assert_eq!(cover.saved_picture, picture_of(&groups[0]));

        // Items of one page link, on a page then on the next: each its own.
        let item = |folder| post("a", &format!("https://cdn.example/{folder}/thumbnail.jpg"));
        let (mut page1, mut page2) = ([item("1"), item("2")], [item("3")]);
        assert_eq!(name_pictures("plugin", &mut page1).len(), 2);
        name_pictures("plugin", &mut page2);
        assert_ne!(picture_of(&page1[0]), picture_of(&page1[1]));
        assert_ne!(picture_of(&page1[0]), picture_of(&page2[0]));

        // Two pictures of one path: the second is read from its link.
        let mut groups =
            ["1", "2"].map(|id| post("a", &format!("https://cdn.example/thumbnail?id={id}")));
        assert_eq!(name_pictures("plugin", &mut groups).len(), 1);
        assert_eq!(picture_of(&groups[1]), None);
    }

    #[test]
    fn a_plugin_s_pictures_never_wait_for_another_s() {
        let slow = picture_permits("slow");
        let _taken = slow.try_acquire_many(PICTURES_AT_ONCE as u32).unwrap();
        assert!(picture_permits("slow").try_acquire().is_err());
        assert!(picture_permits("quick").try_acquire().is_ok());
    }

    fn link(platform: &str, id: &str, file: Option<&str>) -> RsLink {
        RsLink {
            platform: platform.into(),
            id: id.into(),
            kind: Some(RsLinkType::Post),
            file: file.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn a_post_is_in_the_library_with_all_its_files() {
        let page = "https://site.example/p/a";
        let marked = |request: RsRequest, medias: &[(RsLink, Option<usize>)]| {
            let mut downloads = [RsGroupDownload {
                requests: vec![request],
                ..Default::default()
            }];
            mark_downloads(&mut downloads, &[Some(link("site", "a", None))], medias);
            downloads[0].in_library
        };
        let post = |file_count| RsRequest {
            file_count,
            ..RsRequest::from_url(page)
        };
        let photo = |name| (link("site", "a", Some(name)), None);
        // How many files it has isn't known: any media.
        assert!(!marked(post(None), &[]));
        assert!(marked(post(None), &[photo("1.jpg")]));
        assert!(!marked(post(Some(2)), &[photo("1.jpg")]));
        assert!(marked(post(Some(2)), &[photo("1.jpg"), photo("2.jpg")]));
        // One album of them all, or of those that could be read.
        let album_of = |held| (link("site", "a", None), Some(held));
        assert!(marked(post(Some(2)), &[album_of(2)]));
        assert!(!marked(post(Some(2)), &[album_of(1)]));
        // One of them twice, or an archive that is one of them.
        assert!(!marked(post(Some(2)), &[photo("1.jpg"), photo("1.jpg")]));
        let archive = (link("site", "a", Some("pack.zip")), Some(9));
        assert!(!marked(post(Some(2)), &[archive]));
        // An album of which nothing else is known has two files at least.
        let mut album = post(None);
        album.kind = Some(RsFileType::Album);
        assert!(!marked(album.clone(), &[photo("1.jpg")]));
        assert!(marked(album.clone(), &[photo("1.jpg"), photo("2.jpg")]));
        // One file chosen among them.
        album.selected_file = Some("1.jpg".into());
        assert!(!marked(album.clone(), &[photo("2.jpg")]));
        assert!(marked(album, &[photo("1.jpg")]));
        // Its source lists them.
        let mut listed = post(None);
        listed.files = Some(vec![Default::default(); 2]);
        assert!(!marked(listed, &[photo("1.jpg")]));
        // Added before a plugin read the site's links.
        let as_it_is = (link("link", page, None), None);
        assert!(marked(post(None), &[as_it_is.clone()]));
        // One file before it, the other after.
        assert!(!marked(post(Some(2)), &[as_it_is.clone()]));
        assert!(marked(post(Some(2)), &[as_it_is, photo("2.jpg")]));
        // Another post, another site.
        let others = [link("site", "b", None), link("other", "a", None)];
        assert!(!marked(post(None), &others.map(|link| (link, None))));
    }

    #[test]
    fn a_download_of_several_requests_needs_them_all() {
        let page = "https://site.example/p/a";
        let mut downloads = [RsGroupDownload {
            requests: vec![RsRequest::from_url(page); 2],
            ..Default::default()
        }];
        let photo = |name| (link("link", page, Some(name)), None);
        mark_downloads(&mut downloads, &[None], &[photo("1.jpg")]);
        assert!(!downloads[0].in_library);
        mark_downloads(&mut downloads, &[None], &[photo("1.jpg"), photo("2.jpg")]);
        assert!(downloads[0].in_library);
        // Added as one album.
        let album = |held| (link("link", page, Some("a")), Some(held));
        mark_downloads(&mut downloads, &[None], &[album(1)]);
        assert!(!downloads[0].in_library);
        mark_downloads(&mut downloads, &[None], &[album(2)]);
        assert!(downloads[0].in_library);

        // Files chosen among those of the page: these ones.
        for (request, file) in downloads[0].requests.iter_mut().zip(["1.jpg", "2.jpg"]) {
            request.selected_file = Some(file.into());
        }
        mark_downloads(&mut downloads, &[None], &[photo("1.jpg"), photo("3.jpg")]);
        assert!(!downloads[0].in_library);
        mark_downloads(&mut downloads, &[None], &[photo("1.jpg"), photo("2.jpg")]);
        assert!(downloads[0].in_library);
        // An album may hold others.
        mark_downloads(&mut downloads, &[None], &[album(2)]);
        assert!(!downloads[0].in_library);
    }

    #[test]
    fn a_file_of_a_post_is_not_taken_for_another() {
        let marks = |pages: &[&str], parsed: Option<RsLink>, medias: &[(RsLink, Option<usize>)]| {
            // An image, an attachment (a link without a file's name) and an archive.
            let urls = ["files/1.jpg?v=1", "attachments/a-jpg.2/", "files/pack.zip"];
            let mut downloads: Vec<_> = (pages.iter().zip(urls))
                .map(|(page, url)| RsGroupDownload {
                    requests: vec![RsRequest {
                        origin_url: Some(page.to_string()),
                        ..RsRequest::from_url(format!("https://forum.example/{url}"))
                    }],
                    ..Default::default()
                })
                .collect();
            let links = vec![parsed; pages.len()];
            mark_downloads(&mut downloads, &links, medias);
            downloads.iter().map(|d| d.in_library).collect::<Vec<_>>()
        };
        let pages = ["1", "2", "3"].map(|id| format!("https://forum.example/posts/7/#media-{id}"));
        let pages: Vec<&str> = pages.iter().map(String::as_str).collect();
        let post = || Some(link("forum", "7", None));
        let media = |name| (link("forum", "7", Some(name)), None);
        let zip = (link("forum", "7", Some("pack.zip")), Some(9));
        assert_eq!(marks(&pages, post(), &[]), [false; 3]);
        assert_eq!(
            marks(&pages, post(), &[media("1.jpg")]),
            [true, false, false]
        );
        assert_eq!(
            marks(&pages, post(), &[media("a-jpg.2")]),
            [false, true, false]
        );
        assert_eq!(marks(&pages, post(), &[zip]), [false, false, true]);
        // As many medias as they are, but not theirs; or alone on its page of results.
        let others = ["x.jpg", "y.jpg", "z.jpg", ""].map(media);
        assert_eq!(marks(&pages, post(), &others), [false; 3]);
        assert_eq!(marks(&pages[..1], post(), &others), [false]);

        // The same page link for all of them, read by no parser.
        let same = ["https://forum.example/posts/7/"; 3];
        let as_it_is = (link("link", same[0], Some("1.jpg")), None);
        assert_eq!(
            marks(&same, None, &[as_it_is.clone()]),
            [true, false, false]
        );
        // Alone on its page of results, the file before it added.
        assert_eq!(
            marks(&same[..1], post(), &[media("0.jpg"), media("x.jpg")]),
            [false]
        );
        // A link read as a profile says nothing of its posts.
        let profile = RsLink {
            kind: Some(RsLinkType::Profile),
            ..link("forum", "7", None)
        };
        assert_eq!(
            marks(&same[..1], Some(profile), &[as_it_is, media("1.jpg")]),
            [false]
        );
    }

    #[test]
    fn a_file_link_that_may_expire_is_not_kept() {
        let mut groups = vec![post("a", "https://cdn.example/a.jpg")];
        assert!(!may_expire(&groups));
        // A page link of a plugin that doesn't say it is permanent.
        groups[0].requests[0].permanent = false;
        assert!(!may_expire(&groups));
        groups[0].requests[0].status = RsRequestStatus::FinalPublic;
        assert!(may_expire(&groups));
        groups[0].requests[0].permanent = true;
        assert!(!may_expire(&groups));
        // A file without a page.
        groups[0].requests = vec![RsRequest::from_url("https://cdn.example/a.jpg?sig=1")];
        assert!(may_expire(&groups));
    }

    #[test]
    fn only_the_ids_the_server_gives_name_files() {
        assert!(is_picture_id(&key_of(&"a")));
        for id in ["", "abc", "../../../secret"] {
            assert!(!is_picture_id(id));
        }
        assert!(!is_picture_id(&key_of(&"a").to_uppercase()));
        assert!(!is_picture_id(&"/".repeat(64)));
    }

    #[tokio::test]
    async fn pictures_nothing_uses_are_removed_once_old_enough() {
        let folder = tempfile::tempdir().unwrap();
        let files = || {
            let mut names: Vec<String> = std::fs::read_dir(folder.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        for name in [
            "old.webp",
            "stopped.part",
            "used.webp",
            "used.title",
            "used.none",
            "old.title",
        ] {
            std::fs::write(folder.path().join(name), "x").unwrap();
        }
        let used = HashSet::from(["used".to_owned()]);
        sweep_pictures(folder.path(), &used, PICTURE_MIN_AGE)
            .await
            .unwrap();
        assert_eq!(files().len(), 6);
        sweep_pictures(folder.path(), &used, Duration::ZERO)
            .await
            .unwrap();
        // The title found for a link goes with its picture; a link without one is
        // read again.
        assert_eq!(files(), ["used.title", "used.webp"]);
        // A library with no picture yet.
        sweep_pictures(&folder.path().join("none"), &used, Duration::ZERO)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_picture_used_again_outlives_a_sweep_that_didn_t_know() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("again.webp");
        assert!(!keep_again(&path).await.unwrap());
        std::fs::write(&path, "x").unwrap();
        let long_ago = SystemTime::now() - 2 * PICTURE_MIN_AGE;
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(long_ago).unwrap();
        drop(file);

        assert!(keep_again(&path).await.unwrap());
        sweep_pictures(folder.path(), &HashSet::new(), PICTURE_MIN_AGE)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"x");
    }

    /// A public Bluesky profile read through gallery-dl, then answered from what is
    /// kept: `cargo test -- --ignored live`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_results_and_pictures_are_kept() {
        use crate::domain::library::{LibraryType, ServerLibrary};
        use crate::domain::people::PersonForAdd;
        use crate::model::people::PersonForInsert;
        use crate::routes::bind_downloads_to_person;
        use rs_plugin_common_interfaces::domain::rs_ids::RsIds;

        let admin = ConnectedUser::ServerAdmin;
        let store = crate::model::store::SqliteStore::new().await.unwrap();
        let plugins = crate::plugins::PluginManager::new().await.unwrap();
        let mc = ModelController::new(store, plugins).await.unwrap();
        crate::tools::gallery_dl::initialize().await.unwrap();
        let plugin = mc.add_gallery_dl_site("bluesky", &admin).await.unwrap();
        let library = ServerLibrary {
            id: nanoid!(),
            name: "People".into(),
            source: "virtual".into(),
            root: Some(String::new()),
            kind: LibraryType::Photos,
            ..Default::default()
        };
        let id = library.id.clone();
        mc.store.add_library(library.clone()).await.unwrap();
        mc.cache_update_library(library).await;
        mc.store.add_library_to_store(&id).await.unwrap();
        let update = serde_json::from_value(serde_json::json!({"libraries": [id]})).unwrap();
        mc.update_plugin(&plugin.id, update, &admin).await.unwrap();

        let person = Person {
            id: "p1".into(),
            name: "Bluesky".into(),
            socials: Some(vec![RsLink {
                platform: "bluesky".into(),
                id: "bsky.app".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let search = async |page_key: Option<String>, refresh| {
            let search = PersonMediaSearch {
                page_key,
                refresh,
                ..Default::default()
            };
            let started = std::time::Instant::now();
            let found = mc
                .find_person_media(&id, person.clone(), search, &admin)
                .await;
            let found = found.unwrap().recv().await.unwrap();
            (found, started.elapsed())
        };
        let (read, reading) = search(None, false).await;
        let (kept, answering) = search(None, false).await;
        println!(
            "{} posts read in {reading:?}, kept in {answering:?}",
            read.results.len()
        );
        assert_eq!(
            serde_json::to_value(&read).unwrap(),
            serde_json::to_value(&kept).unwrap()
        );
        assert!(read.checked.is_some());

        // Its pictures, waited for while they are fetched; none once nothing is kept.
        let thumbnails: Vec<&RsRequest> = (kept.results.iter())
            .filter_map(|group| group.requests[0].thumbnail.as_deref())
            .collect();
        assert!(!thumbnails.is_empty());
        // No library of that name: nothing is read.
        let elsewhere = mc.saved_picture("../elsewhere", thumbnails[0], &admin);
        assert!(elsewhere.await.is_none());
        for thumbnail in &thumbnails {
            let picture = mc.saved_picture(&id, thumbnail, &admin).await.unwrap();
            println!("{} bytes", picture.len());
            assert_eq!(
                crate::tools::image_tools::image_mime(&picture),
                Some("image/webp")
            );
        }
        let (page2, _) = search(read.next_page_key.clone(), false).await;
        assert_ne!(page2.checked, read.checked);
        let (again, _) = search(None, true).await;
        assert!(again.checked > read.checked);
        // The first page read again, the second went with the one before.
        let (page2_again, _) = search(read.next_page_key.clone(), false).await;
        assert!(page2_again.checked > page2.checked);

        // A post added is marked, in what is kept too, until it is removed.
        assert!(again.results.iter().all(|post| !post.in_library));
        let index = (again.results.iter())
            .position(|post| post.requests[0].file_count == Some(1))
            .expect("a post of one file");
        let library_store = mc.store.get_library_store(&id).unwrap();
        let saved = PersonForInsert {
            id: person.id.clone(),
            person: PersonForAdd {
                name: person.name.clone(),
                ..Default::default()
            },
        };
        library_store.add_person(saved).await.unwrap();
        let mut download = [again.results[index].clone()];
        let add = async |download: &RsGroupDownload| {
            let added = mc.download_library_url(&id, download.clone(), &admin).await;
            added.unwrap()
        };
        // Added for nobody, it can still be for them.
        let other = add(&download[0]).await;
        let (kept, _) = search(None, false).await;
        assert!(kept.results.iter().all(|post| !post.in_library));
        mc.remove_media(&id, &other[0].id, &admin).await.unwrap();
        bind_downloads_to_person(&mut download, &person.id);
        let added = add(&download[0]).await;
        let (kept, _) = search(None, false).await;
        assert_eq!(kept.checked, again.checked);
        let marks: Vec<bool> = kept.results.iter().map(|post| post.in_library).collect();
        let expected: Vec<bool> = (0..marks.len()).map(|i| i == index).collect();
        assert_eq!(marks, expected);
        mc.remove_media(&id, &added[0].id, &admin).await.unwrap();
        let (kept, _) = search(None, false).await;
        assert!(kept.results.iter().all(|post| !post.in_library));

        mc.clean_person_lookups().await.unwrap();
        assert!(mc.saved_picture(&id, thumbnails[0], &admin).await.is_some());
        mc.store.remove_library(id.clone()).await.unwrap();
        mc.store.remove_library_from_store(&id).unwrap();
        mc.clean_person_lookups().await.unwrap();
        assert!(mc.saved_picture(&id, thumbnails[0], &admin).await.is_none());
    }
}
