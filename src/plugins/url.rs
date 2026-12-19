use std::{collections::HashMap, time::Duration};

use extism::convert::Json;
use futures::StreamExt;
use http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use rs_plugin_common_interfaces::{
    ExternalImage, PluginCredential, PluginType,
    lookup::{
        RsLookupMetadataResultWrapper, RsLookupMetadataResults, RsLookupQuery,
        RsLookupSourceResult, RsLookupWrapper,
    },
    request::{
        RsGroupDownload, RsProcessingActionRequest, RsProcessingProgress, RsRequest,
        RsRequestAddResponse, RsRequestPluginRequest, RsRequestStatus, RsRequireUser, RsUserAction,
    },
    url::RsLink,
};

use rs_plugin_common_interfaces::CustomParamTypes;
use serde::{Deserialize, Serialize};

use crate::{
    Error,
    domain::{blocker::BlockerNeed, plugin::PluginWithCredential, progress::RsProgressCallback},
    error::RsResult,
    model::blockers::{
        Blockers, CHECK_REQUIRED, Seen, plugin_need, request_check, verify_need, waiting_for_check,
    },
    plugins::credentials::CREDENTIAL_REFUSED,
    plugins::sources::{AsyncReadPinBox, FileStreamResult},
    tools::{
        array_tools::AddOrSetArray,
        file_tools::{filename_from_path, get_mime_from_filename},
        http_tools::extract_header,
        log::{self, log_error, log_info},
        video_tools::ytdl::YydlContext,
    },
};

use super::{
    PluginManager, plugin_call_error, plugin_ran,
    sources::{RsRequestHeader, SourceRead},
};

/// One provider's downloadable lookup results and its optional continuation
/// cursor. `source_id` and request-level `plugin_id` both use the unique stored
/// plugin identifier for lookup filtering and later request processing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LookupSourceResults {
    pub source_id: String,
    pub source_name: String,
    pub results: Vec<RsGroupDownload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_page_key: Option<String>,
    /// When the provider was read (ms), for results the server keeps for a while
    /// (`model::person_lookups`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<i64>,
}

/// New lookup plugins can return this envelope to advertise a next page.
/// Legacy `RsLookupSourceResult` payloads continue to deserialize unchanged.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PaginatedLookupPluginResult {
    result: RsLookupSourceResult,
    #[serde(default)]
    next_page_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum LookupPluginResult {
    Paginated(PaginatedLookupPluginResult),
    Legacy(RsLookupSourceResult),
}

impl LookupPluginResult {
    fn into_parts(self) -> (RsLookupSourceResult, Option<String>) {
        match self {
            Self::Paginated(result) => (result.result, result.next_page_key),
            Self::Legacy(result) => (result, None),
        }
    }
}

fn prepare_lookup_source_results(
    plugin_id: String,
    source_name: String,
    result: LookupPluginResult,
) -> Option<LookupSourceResults> {
    let (result, next_page_key) = result.into_parts();
    let mut results = match result {
        RsLookupSourceResult::GroupRequest(groups) => groups,
        RsLookupSourceResult::Requests(requests) => requests
            .into_iter()
            .map(|request| RsGroupDownload {
                requests: vec![request],
                group: false,
                ..Default::default()
            })
            .collect(),
        RsLookupSourceResult::NotFound | RsLookupSourceResult::NotApplicable => return None,
    };

    for group in &mut results {
        for request in &mut group.requests {
            request.plugin_id = Some(plugin_id.clone());
            request.plugin_name = Some(source_name.clone());
        }
    }

    Some(LookupSourceResults {
        source_id: plugin_id,
        source_name,
        results,
        next_page_key,
        checked: None,
    })
}

#[cfg(test)]
mod lookup_pagination_tests {
    use super::{LookupPluginResult, prepare_lookup_source_results};
    use rs_plugin_common_interfaces::lookup::RsLookupSourceResult;

    #[test]
    fn lookup_result_accepts_legacy_payloads() {
        let result: LookupPluginResult = serde_json::from_value(serde_json::json!({
            "requests": []
        }))
        .expect("deserialize legacy lookup result");

        let (result, next_page_key) = result.into_parts();
        assert!(matches!(result, RsLookupSourceResult::Requests(requests) if requests.is_empty()));
        assert_eq!(next_page_key, None);
    }

    #[test]
    fn lookup_result_accepts_a_paginated_envelope() {
        let result: LookupPluginResult = serde_json::from_value(serde_json::json!({
            "result": { "requests": [] },
            "nextPageKey": "cursor-2"
        }))
        .expect("deserialize paginated lookup result");

        let (result, next_page_key) = result.into_parts();
        assert!(matches!(result, RsLookupSourceResult::Requests(requests) if requests.is_empty()));
        assert_eq!(next_page_key.as_deref(), Some("cursor-2"));
    }

    #[test]
    fn lookup_batch_uses_the_unique_stored_plugin_id_as_its_source() {
        let result: LookupPluginResult = serde_json::from_value(serde_json::json!({
            "result": {
                "requests": [{
                    "url": "https://example.test/item",
                    "jsonBody": null
                }]
            },
            "nextPageKey": "cursor-2"
        }))
        .expect("deserialize lookup result");

        let batch = prepare_lookup_source_results(
            "stored-plugin-id".to_string(),
            "Provider".to_string(),
            result,
        )
        .expect("prepare lookup result");

        assert_eq!(batch.source_id, "stored-plugin-id");
        assert_eq!(batch.next_page_key.as_deref(), Some("cursor-2"));
        assert_eq!(
            batch.results[0].requests[0].plugin_id.as_deref(),
            Some("stored-plugin-id")
        );
    }
}

/// How many times the request plugins run on a request while a plugin hands back a
/// changed link still to process (a page link, a magnet made from a torrent link).
const MAX_PLUGIN_PASSES: usize = 4;

/// Whether only yt-dlp reads it: a web page or a playlist, by its content type (when
/// known) or its URL.
pub fn read_by_ytdlp(url: &str, content_type: Option<&str>) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_lowercase();
    let content_type = content_type.unwrap_or_default().to_lowercase();
    content_type.starts_with("text/html")
        || content_type.starts_with("application/xhtml")
        || content_type.contains("mpegurl")
        || content_type.contains("dash+xml")
        || path.ends_with(".m3u8")
        || path.ends_with(".mpd")
}

/// A request no plugin takes, as the server reads it: public (a redirect) only when it
/// is a plain file, known by its content type or its URL's extension, that carries no
/// referer, cookies or headers (a client can't send them). Anything else is private:
/// the server reads it, and a page or a playlist goes to yt-dlp.
/// `content_type` is what its URL answers, when known.
fn unclaimed(mut request: RsRequest, content_type: Option<&str>) -> RsRequest {
    request.status = if plain_file(&request.url, content_type) && !request.needs_headers() {
        RsRequestStatus::FinalPublic
    } else {
        RsRequestStatus::FinalPrivate
    };
    request
}

/// Whether the link is a plain file, known by its content type (`content_type`, what it
/// answers, when known) or its extension: not a page or a playlist.
fn plain_file(url: &str, content_type: Option<&str>) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let content_type = content_type
        .map(ToOwned::to_owned)
        .or_else(|| get_mime_from_filename(path));
    content_type.is_some() && !read_by_ytdlp(url, content_type.as_deref())
}

/// The fallback, for a request no plugin takes: a page of a site gallery-dl reads (one
/// of a gallery-dl site's domains, or read as the site by gallery-dl) is read by
/// gallery-dl without credential, when
/// [`GalleryDlFallback`] allows its site (an anti-bot check it meets opens its blocker
/// in `blockers`); otherwise, or when gallery-dl can't read it, [`unclaimed`].
async fn fallback(
    request: RsRequest,
    content_type: Option<&str>,
    gallery_dl: &GalleryDlFallback,
    blockers: &Blockers,
) -> RsRequest {
    if !gallery_dl.targeted
        && !plain_file(&request.url, content_type)
        && let Some(read) = super::gallery_dl::process_unclaimed(
            &request,
            |site| gallery_dl.allows(&site.category),
            blockers,
        )
        .await
    {
        return read;
    }
    unclaimed(request, content_type)
}

/// Which sites the credential-less gallery-dl fallback may read for a request: none
/// when the request was aimed at a plugin, else those with no plugin among the ones
/// the request could use (`gallery-dl:<category>`): that plugin's answer for the link
/// (a refused credential, a rate limit, a failure) stands.
#[derive(Debug, Clone, Default)]
struct GalleryDlFallback {
    targeted: bool,
    /// The categories of the gallery-dl plugins the request could use.
    with_plugin: Vec<String>,
}

impl GalleryDlFallback {
    fn new<'a>(target: &Option<PluginTarget>, plugin_paths: impl Iterator<Item = &'a str>) -> Self {
        Self {
            targeted: target
                .as_ref()
                .is_some_and(|target| target.plugin_id.is_some() || target.plugin_name.is_some()),
            with_plugin: plugin_paths
                .filter_map(super::gallery_dl::path_category)
                .map(str::to_string)
                .collect(),
        }
    }

    fn allows(&self, category: &str) -> bool {
        !self.targeted && !self.with_plugin.iter().any(|with| with == category)
    }
}

#[cfg(test)]
mod gallery_dl_fallback_tests {
    use super::{GalleryDlFallback, PluginTarget};

    #[test]
    fn no_fallback_on_a_site_with_a_plugin_or_for_a_targeted_request() {
        let paths = ["plugin-a.wasm", "gallery-dl:twitter"];
        let fallback = GalleryDlFallback::new(&None, paths.into_iter());
        assert!(!fallback.allows("twitter"));
        assert!(fallback.allows("bluesky"));
        // An empty target aims at no plugin.
        let fallback = GalleryDlFallback::new(&Some(PluginTarget::default()), paths.into_iter());
        assert!(fallback.allows("bluesky"));
        let target = Some(PluginTarget {
            plugin_id: Some("a".into()),
            plugin_name: None,
        });
        let fallback = GalleryDlFallback::new(&target, paths.into_iter());
        assert!(!fallback.allows("bluesky"));
    }
}

#[cfg(test)]
mod blocker_tests {
    use super::PluginManager;
    use crate::{
        domain::blocker::SiteSession,
        model::{
            blockers::{Blockers, verify_need, waiting_for_check},
            site_sessions::SiteSessions,
        },
        plugins::sources::SourceRead,
    };
    use rs_plugin_common_interfaces::{
        RsRequest, RsRequestStatus,
        request::{RsRequireUser, RsUserAction},
    };

    async fn manager() -> PluginManager {
        let mut manager = PluginManager::new().await.unwrap();
        manager.blockers = Blockers::default();
        manager.site_sessions = SiteSessions::default();
        manager
    }

    #[tokio::test]
    async fn a_link_on_a_domain_waiting_for_its_check_answers_it_at_once() {
        let manager = manager().await;
        manager.blockers.open(
            verify_need("https://www.a.example/check").unwrap(),
            manager.blockers.seen(),
        );
        // No plugin, no probe: the link is never asked.
        let read = manager
            .request(
                RsRequest::from_url("https://cdn.a.example/video/1"),
                false,
                vec![],
                None,
                None,
            )
            .await
            .unwrap();
        let SourceRead::Request(read) = read else {
            panic!("a request");
        };
        assert_eq!(read.status, RsRequestStatus::RequireUser);
        assert_eq!(read.url, "https://cdn.a.example/video/1");
        assert_eq!(
            read.require_user,
            Some(RsRequireUser {
                action: RsUserAction::Verify,
                url: "https://www.a.example/check".into(),
            })
        );
    }

    #[tokio::test]
    async fn a_link_to_keep_on_a_domain_waiting_for_its_check_waits_for_it() {
        let manager = manager().await;
        let need = verify_need("https://www.a.example/check").unwrap();
        manager.blockers.open(need.clone(), manager.blockers.seen());
        let request = RsRequest {
            permanent: false,
            ..RsRequest::from_url("https://cdn.a.example/video/1")
        };
        let error = manager
            .request_permanent(request, vec![], None, None)
            .await
            .unwrap_err();
        assert_eq!(crate::model::blockers::blocker_need(&error), Some(need));
        // Another domain: no plugin makes it permanent.
        let other = RsRequest::from_url("https://b.example/video/1");
        assert_eq!(
            manager
                .request_permanent(other, vec![], None, None)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn an_answer_waiting_for_a_check_opens_its_blocker() {
        let manager = manager().await;
        let answer = waiting_for_check(
            RsRequest::from_url("https://a.example/video/1"),
            "https://www.a.example/check",
        );
        assert_eq!(
            manager.answered(answer.clone(), manager.blockers.seen()),
            answer
        );
        let open = manager.blockers.list();
        assert_eq!(open.len(), 1);
        assert_eq!(
            open[0].need,
            verify_need("https://www.a.example/check").unwrap()
        );
        assert!(open[0].waiting.is_empty());
        // Another action opens nothing.
        let mut browser = answer;
        browser.require_user.as_mut().unwrap().action = RsUserAction::Browser;
        browser.url = "https://b.example/".into();
        manager.answered(browser, manager.blockers.seen());
        assert_eq!(manager.blockers.list().len(), 1);
    }

    #[tokio::test]
    async fn a_final_request_on_a_domain_waiting_for_its_check_waits_too() {
        let manager = manager().await;
        manager.blockers.open(
            verify_need("https://www.a.example/check").unwrap(),
            manager.blockers.seen(),
        );
        for status in [RsRequestStatus::FinalPublic, RsRequestStatus::FinalPrivate] {
            let request = RsRequest {
                status: status.clone(),
                ..RsRequest::from_url("https://cdn.a.example/file.mp4")
            };
            let read = manager
                .request(request, false, vec![], None, None)
                .await
                .unwrap();
            let read = read.request().unwrap();
            assert_eq!(read.status, RsRequestStatus::RequireUser, "{status:?}");
            assert_eq!(
                read.require_user.as_ref().map(|user| user.url.as_str()),
                Some("https://www.a.example/check")
            );
        }
    }

    #[tokio::test]
    async fn an_answer_whose_link_is_on_a_domain_waiting_for_its_check_waits_too() {
        let manager = manager().await;
        manager.blockers.open(
            verify_need("https://www.a.example/check").unwrap(),
            manager.blockers.seen(),
        );
        // A plugin's answer (or a pass) moved the link onto the domain.
        let answer = RsRequest {
            status: RsRequestStatus::FinalPublic,
            ..RsRequest::from_url("https://cdn.a.example/file.mp4")
        };
        let answered = manager.answered(answer, manager.blockers.seen());
        assert_eq!(answered.status, RsRequestStatus::RequireUser);
        let other = RsRequest {
            status: RsRequestStatus::FinalPublic,
            ..RsRequest::from_url("https://b.example/file.mp4")
        };
        let answered = manager.answered(other, manager.blockers.seen());
        assert_eq!(answered.status, RsRequestStatus::FinalPublic);
    }

    #[tokio::test]
    async fn an_answer_waiting_for_a_check_passed_since_its_request_opens_nothing() {
        let manager = manager().await;
        let started = manager.blockers.seen();
        // A session was stored for the domain while the request was processed.
        manager.blockers.session_stored("a.example");
        let answer = waiting_for_check(
            RsRequest::from_url("https://a.example/video/1"),
            "https://www.a.example/check",
        );
        manager.answered(answer, started);
        assert!(manager.blockers.list().is_empty());
    }

    #[tokio::test]
    async fn a_host_with_a_session_is_never_a_redirect() {
        let manager = manager().await;
        let _session = manager.site_sessions.insert_for_tests(SiteSession {
            domain: "a.example".into(),
            user_agent: "Browser/1".into(),
            cookies: vec![],
            stored: 0,
        });
        let public = |url: &str| RsRequest {
            status: RsRequestStatus::FinalPublic,
            ..RsRequest::from_url(url)
        };
        // Final already: kept as it is, but private.
        for url in [
            "https://a.example/file.mp4",
            "https://cdn.a.example/file.mp4",
        ] {
            let read = manager
                .request(public(url), false, vec![], None, None)
                .await
                .unwrap();
            assert_eq!(
                read.request().unwrap().status,
                RsRequestStatus::FinalPrivate,
                "{url}"
            );
        }
        let read = manager
            .request(
                public("https://b.example/file.mp4"),
                false,
                vec![],
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(read.request().unwrap().status, RsRequestStatus::FinalPublic);
    }
}

#[cfg(test)]
mod unclaimed_tests {
    use super::{read_by_ytdlp, unclaimed};
    use rs_plugin_common_interfaces::{RsRequest, RsRequestStatus};

    fn request(url: &str) -> RsRequest {
        RsRequest {
            url: url.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_file_with_headers_is_private_else_public() {
        let read = unclaimed(
            RsRequest {
                referer: Some("https://site.example/".into()),
                ..request("https://img.example/th/a.jpg")
            },
            Some("image/jpeg"),
        );
        assert_eq!(read.status, RsRequestStatus::FinalPrivate);
        assert_eq!(read.referer.as_deref(), Some("https://site.example/"));
        let read = unclaimed(request("https://img.example/a.jpg"), Some("image/jpeg"));
        assert_eq!(read.status, RsRequestStatus::FinalPublic);
        let read = unclaimed(request("https://img.example/a.jpg?token=1"), None);
        assert_eq!(read.status, RsRequestStatus::FinalPublic);
    }

    #[test]
    fn a_link_of_unknown_kind_is_read_by_the_server() {
        let read = unclaimed(request("https://site.example/get/1"), None);
        assert_eq!(read.status, RsRequestStatus::FinalPrivate);
    }

    #[test]
    fn a_page_or_a_playlist_is_read_by_the_server() {
        let page = unclaimed(
            request("https://video.example/watch/1"),
            Some("text/html; charset=utf-8"),
        );
        assert_eq!(page.status, RsRequestStatus::FinalPrivate);
        let playlist = unclaimed(request("https://video.example/a.M3U8?token=1"), None);
        assert_eq!(playlist.status, RsRequestStatus::FinalPrivate);
        assert!(read_by_ytdlp(
            "https://video.example/a",
            Some("application/vnd.apple.mpegurl")
        ));
        assert!(!read_by_ytdlp(
            "https://video.example/a.mp4",
            Some("video/mp4")
        ));
    }
}

/// Asks the request's URL what it is (a quick `HEAD`, with the request's headers): sets
/// its mime and size when it answers, and gives its content type.
async fn probe(request: &mut RsRequest) -> Option<String> {
    let client = reqwest::Client::new();
    let head = client
        .head(&request.url)
        .add_request_headers(request, &None)
        .ok()?
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .ok()?;
    let headers = head.headers();
    let content_type = extract_header(headers, CONTENT_TYPE).map(|mime| mime.to_string());
    if let Some(mime) = &content_type {
        request.mime = Some(mime.clone());
    }
    if let Some(size) = extract_header(headers, CONTENT_LENGTH).and_then(|c| c.parse::<u64>().ok())
    {
        request.size = Some(size);
    }
    content_type
}

/// Build params HashMap from plugin's stored CustomParam values
fn build_plugin_params(
    plugin_with_cred: &PluginWithCredential,
) -> Option<HashMap<String, CustomParamTypes>> {
    let params: HashMap<String, CustomParamTypes> = plugin_with_cred
        .plugin
        .params
        .iter()
        .map(|p| (p.name.clone(), p.param.clone()))
        .collect();
    if params.is_empty() {
        None
    } else {
        Some(params)
    }
}

/// Optional targeting for specific plugin by ID or name
#[derive(Debug, Clone, Default)]
pub struct PluginTarget {
    pub plugin_id: Option<String>,
    pub plugin_name: Option<String>,
}

impl PluginManager {
    /// Filter plugins based on target specification
    /// Priority: target.plugin_id > target.plugin_name > request.plugin_id > request.plugin_name > all plugins
    fn filter_plugins_by_target(
        plugins: Vec<PluginWithCredential>,
        target: &Option<PluginTarget>,
        request: Option<&RsRequest>,
    ) -> crate::Result<Vec<PluginWithCredential>> {
        // Priority 1: target argument plugin_id
        if let Some(t) = target {
            if let Some(ref id) = t.plugin_id {
                return Self::find_plugin_by_id(plugins, id);
            }
            if let Some(ref name) = t.plugin_name {
                return Self::find_plugin_by_name(plugins, name);
            }
        }

        // Priority 2: request's plugin_id/plugin_name (fallback)
        if let Some(req) = request {
            if let Some(ref id) = req.plugin_id {
                return Self::find_plugin_by_id(plugins, id);
            }
            if let Some(ref name) = req.plugin_name {
                return Self::find_plugin_by_name(plugins, name);
            }
        }

        // No filter specified → return all plugins
        Ok(plugins)
    }

    fn find_plugin_by_id(
        plugins: Vec<PluginWithCredential>,
        id: &str,
    ) -> crate::Result<Vec<PluginWithCredential>> {
        if let Some(plugin) = plugins.into_iter().find(|p| p.plugin.id == id) {
            Ok(vec![plugin])
        } else {
            Err(Error::NotFound(format!(
                "Plugin with id '{}' not found",
                id
            )))
        }
    }

    fn find_plugin_by_name(
        plugins: Vec<PluginWithCredential>,
        name: &str,
    ) -> crate::Result<Vec<PluginWithCredential>> {
        if let Some(plugin) = plugins.into_iter().find(|p| p.plugin.name == name) {
            Ok(vec![plugin])
        } else {
            Err(Error::NotFound(format!(
                "Plugin with name '{}' not found",
                name
            )))
        }
    }

    pub async fn parse(
        &self,
        url: String,
        plugins: impl Iterator<Item = PluginWithCredential>,
    ) -> Option<RsLink> {
        for plugin_with_cred in plugins {
            if let Some(plugin) = self
                .plugins
                .read()
                .await
                .iter()
                .find(|p| p.filename == plugin_with_cred.plugin.path)
                .cloned()
            {
                if plugin.infos.capabilities.contains(&PluginType::UrlParser) {
                    let res = plugin
                        .call_get_error_code::<String, Json<RsLink>>("parse", url.clone())
                        .await;
                    if let Ok(Json(res)) = res {
                        return Some(res);
                    } else if let Err((error, code)) = res {
                        if code != 404 {
                            log_error(
                                crate::tools::log::LogServiceType::Plugin,
                                format!("Error request parse: {} {:?}", code, error),
                            )
                        }
                    }
                }
            }
        }
        None
    }

    pub async fn expand(
        &self,
        link: RsLink,
        plugins: impl Iterator<Item = PluginWithCredential>,
    ) -> Option<String> {
        for plugin_with_cred in plugins {
            if let Some(plugin) = self
                .plugins
                .read()
                .await
                .iter()
                .find(|p| p.filename == plugin_with_cred.plugin.path)
                .cloned()
            {
                if plugin.infos.capabilities.contains(&PluginType::UrlParser) {
                    let res = plugin
                        .call_get_error_code::<Json<RsLink>, String>("expand", Json(link.clone()))
                        .await;
                    if let Ok(res) = res {
                        return Some(res);
                    } else if let Err((error, code)) = res {
                        if code != 404 {
                            log_error(
                                crate::tools::log::LogServiceType::Plugin,
                                format!("Error request expand {} {:?}", code, error),
                            )
                        }
                    }
                }
            }
        }
        if link.platform == "link" && link.id.starts_with("http") {
            Some(link.id)
        } else {
            None
        }
    }

    pub async fn renew_crendentials(
        &self,
        plugin_with_cred: PluginWithCredential,
    ) -> crate::Result<PluginCredential> {
        if let Some(plugin) = self
            .plugins
            .read()
            .await
            .iter()
            .find(|p| p.filename == plugin_with_cred.plugin.path)
            .map(|p| self.for_call(p, &plugin_with_cred))
        {
            let Json(res) = plugin
                .call::<Json<Option<PluginCredential>>, Json<PluginCredential>>(
                    "renew_crendentials",
                    Json(plugin_with_cred.credential.map(PluginCredential::from)),
                )
                .await?;
            Ok(res)
        } else {
            Err(crate::Error::Error(format!(
                "Plugin not found: {}",
                plugin_with_cred.plugin.path
            )))
        }
    }

    /// Fills the request's tags and description from what yt-dlp reads of its link, and
    /// answers the name the account that posted it shows. That name is no person id:
    /// it goes in the media's origin (`user_name`), where it finds a person of that name.
    pub async fn fill_infos(&self, request: &mut RsRequest) -> Option<String> {
        // A manifest names no tags, uploader or description; a site whose anti-bot
        // check is awaited is not asked.
        if request.manifest.is_some() || self.blockers.verify_blocking(&request.url).is_some() {
            return None;
        }
        let ctx = YydlContext::new().await.ok()?;
        let video = ctx.request_infos(request).await.ok()??;
        if let Some(tags) = video.tags {
            request.tags.add_or_set(tags);
        }
        if let Some(description) = video.description {
            if request.description.is_none() {
                request.description = Some(description);
            }
        }
        video.uploader.filter(|name| !name.trim().is_empty())
    }

    /// What reading a request takes next, the one place every path asks (process, the
    /// download reader, virtual libraries, thumbnails). A final request is kept as it is.
    /// Otherwise the request plugins run, again while a plugin hands back a changed link
    /// still `unprocessed` (at most [`MAX_PLUGIN_PASSES`]); a link no plugin takes gets
    /// the fallback ([`fallback`]: gallery-dl for a page of its sites, unless the request
    /// is targeted or a plugin of that site is among `plugins`, then [`unclaimed`]).
    /// Never answers `unprocessed`.
    ///
    /// A link on a domain whose anti-bot check is awaited (an open verify blocker)
    /// answers at once that it waits for it, as its plugin would (`requireUser` +
    /// `verify`), no plugin run: checked before each pass of the plugins and on the
    /// answer's own link. An answer waiting for a check opens its blocker. A request
    /// plugin claiming the link and answering 401 (its sign-in) makes the request wait
    /// for the sign-in (`Error::Blocked`) when no plugin takes it. A link to a host with
    /// a site session is never `finalPublic`: only the server can pass that site's
    /// check (see [`Self::answered`]).
    pub async fn request(
        &self,
        request: RsRequest,
        savable: bool,
        plugins: Vec<PluginWithCredential>,
        progress: RsProgressCallback,
        target: Option<PluginTarget>,
    ) -> RsResult<SourceRead> {
        let seen = self.blockers.seen();
        let read = self
            .process_request(request, savable, plugins, progress, target)
            .await?;
        Ok(match read {
            SourceRead::Request(request) => SourceRead::Request(self.answered(request, seen)),
            read => read,
        })
    }

    /// The request waiting for the check its link's domain awaits, when it awaits one.
    fn waiting_for_open_check(&self, request: &RsRequest) -> Option<RsRequest> {
        match self.blockers.verify_blocking(&request.url) {
            Some(BlockerNeed::Verify { url, .. }) => Some(waiting_for_check(request.clone(), &url)),
            _ => None,
        }
    }

    /// What every answer of [`Self::request`] (started at `seen`) goes through: one
    /// whose link is on a domain whose check is awaited waits for it; one waiting for a
    /// check opens its blocker, unless the check was passed since `seen` (a read
    /// meeting it answers 409, `docs/MEDIA_FILES.md`); one `finalPublic` to a host
    /// with a site session is `finalPrivate`.
    fn answered(&self, mut request: RsRequest, seen: Seen) -> RsRequest {
        if request.status != RsRequestStatus::RequireUser
            && let Some(waiting) = self.waiting_for_open_check(&request)
        {
            return waiting;
        }
        if let Some(need) = request_check(&request) {
            self.blockers.open(need, seen);
        }
        if request.status == RsRequestStatus::FinalPublic
            && self.site_sessions.for_url(&request.url).is_some()
        {
            request.status = RsRequestStatus::FinalPrivate;
        }
        request
    }

    async fn process_request(
        &self,
        mut request: RsRequest,
        _savable: bool,
        plugins: Vec<PluginWithCredential>,
        _progress: RsProgressCallback,
        target: Option<PluginTarget>,
    ) -> RsResult<SourceRead> {
        if let Some(waiting) = self.waiting_for_open_check(&request) {
            return Ok(SourceRead::Request(waiting));
        }
        if matches!(
            request.status,
            RsRequestStatus::FinalPrivate | RsRequestStatus::FinalPublic
        ) {
            return Ok(SourceRead::Request(request));
        }
        let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;
        let gallery_dl = GalleryDlFallback::new(
            &target,
            plugins.iter().map(|plugin| plugin.plugin.path.as_str()),
        );
        for _ in 0..MAX_PLUGIN_PASSES {
            // A pass that changed the link onto a domain whose check is awaited.
            if let Some(waiting) = self.waiting_for_open_check(&request) {
                return Ok(SourceRead::Request(waiting));
            }
            let content_type = probe(&mut request).await;
            let (processed, sign_in) = self.run_request_plugins(&request, &plugins).await;
            match (processed, sign_in) {
                (Some(processed), _) if processed.status == RsRequestStatus::Unprocessed => {
                    let changed = processed.url != request.url;
                    request = processed;
                    if !changed {
                        return Ok(SourceRead::Request(
                            fallback(
                                request,
                                content_type.as_deref(),
                                &gallery_dl,
                                &self.blockers,
                            )
                            .await,
                        ));
                    }
                }
                (Some(processed), _) => return Ok(SourceRead::Request(processed)),
                // The plugin of the link wants a sign-in: the request waits for it,
                // never read without the plugin's credential.
                (None, Some(need)) => {
                    return Err(crate::model::error::Error::Blocked(need).into());
                }
                (None, None) => {
                    return Ok(SourceRead::Request(
                        fallback(
                            request,
                            content_type.as_deref(),
                            &gallery_dl,
                            &self.blockers,
                        )
                        .await,
                    ));
                }
            }
        }
        if let Some(waiting) = self.waiting_for_open_check(&request) {
            return Ok(SourceRead::Request(waiting));
        }
        let content_type = probe(&mut request).await;
        Ok(SourceRead::Request(
            fallback(
                request,
                content_type.as_deref(),
                &gallery_dl,
                &self.blockers,
            )
            .await,
        ))
    }

    /// One pass of the request plugins: a `finalPublic` answer wins, else the last
    /// plugin that took it. `None` when no plugin takes it, with the sign-in a plugin
    /// claiming the link wants: one run for it that answered 401 (a plugin whose
    /// credential is refused, or that waits for its sign-in without one, answers 401
    /// at once for any link, unrun: that tells nothing of the link, see
    /// [`plugin_ran`]).
    async fn run_request_plugins(
        &self,
        request: &RsRequest,
        plugins: &[PluginWithCredential],
    ) -> (Option<RsRequest>, Option<BlockerNeed>) {
        let mut processed_request = None;
        let mut sign_in = None;
        for plugin_with_cred in plugins.iter() {
            let Some(plugin) = self
                .plugins
                .read()
                .await
                .iter()
                .find(|p| p.filename == plugin_with_cred.plugin.path)
                .map(|p| self.for_call(p, plugin_with_cred))
            else {
                continue;
            };
            if !plugin.infos.capabilities.contains(&PluginType::Request) {
                continue;
            }
            let req = RsRequestPluginRequest {
                request: request.clone(),
                credential: plugin_with_cred
                    .credential
                    .clone()
                    .map(PluginCredential::from),
                params: build_plugin_params(plugin_with_cred),
            };
            let res = plugin
                .call_get_error_code::<Json<RsRequestPluginRequest>, Json<RsRequest>>(
                    "process",
                    Json(req),
                )
                .await;
            match res {
                Ok(Json(mut res)) => {
                    log_info(
                        crate::tools::log::LogServiceType::Plugin,
                        format!(
                            "Request processed by plugin {}",
                            plugin_with_cred.plugin.name
                        ),
                    );
                    res.plugin_id = Some(plugin_with_cred.plugin.id.clone());
                    res.plugin_name = Some(plugin_with_cred.plugin.name.clone());
                    if res.mime.is_none() {
                        res.mime = get_mime_from_filename(&res.url);
                    }
                    if res.filename.is_none() {
                        res.filename = filename_from_path(&res.url);
                    }
                    if res.status == RsRequestStatus::FinalPublic {
                        return (Some(res), None);
                    }
                    processed_request = Some(res);
                }
                // Run for this link, the plugin wants a sign-in.
                Err(failed) if failed.1 == CREDENTIAL_REFUSED && plugin_ran(&failed) => {
                    let error = failed.0;
                    let credential = plugin_with_cred.credential.as_ref().map(|c| c.id.as_str());
                    sign_in = plugin_need(
                        &plugin_with_cred.plugin.id,
                        credential,
                        CREDENTIAL_REFUSED,
                        &error.to_string(),
                    );
                }
                // The site wants an anti-bot check (gallery-dl's challenge pages): the
                // request waits for it, as a plugin answering `requireUser` says.
                Err((error, CHECK_REQUIRED)) if verify_need(&error.to_string()).is_some() => {
                    processed_request =
                        Some(waiting_for_check(request.clone(), &error.to_string()));
                }
                Err((error, code)) => {
                    if code != 404 {
                        log_error(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Error request ({}): {} {:?}", plugin.filename, code, error),
                        )
                    }
                }
            }
        }
        (processed_request, sign_in)
    }

    pub async fn request_permanent(
        &self,
        request: RsRequest,
        plugins: Vec<PluginWithCredential>,
        _progress: RsProgressCallback,
        target: Option<PluginTarget>,
    ) -> RsResult<Option<RsRequest>> {
        if request.permanent {
            Ok(Some(request))
        } else {
            // Its domain's anti-bot check is awaited: it waits for it, no plugin run.
            if let Some(need) = self.blockers.verify_blocking(&request.url) {
                return Err(crate::model::error::Error::Blocked(need).into());
            }
            let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;
            // A plugin run for the link that wants a sign-in (401) or a check (428): the
            // request waits for it when no plugin makes it permanent.
            let mut blocked = None;
            for plugin_with_cred in plugins {
                if let Some(plugin) = self
                    .plugins
                    .read()
                    .await
                    .iter()
                    .find(|p| p.filename == plugin_with_cred.plugin.path)
                    .map(|p| self.for_call(p, &plugin_with_cred))
                {
                    if plugin.infos.capabilities.contains(&PluginType::Request) {
                        let req = RsRequestPluginRequest {
                            request: request.clone(),
                            credential: plugin_with_cred
                                .credential
                                .clone()
                                .map(PluginCredential::from),
                            params: build_plugin_params(&plugin_with_cred),
                        };
                        log_info(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("call plugin request permanent  {:?}", plugin.infos.name),
                        );
                        let res = plugin
                            .call_get_error_code::<Json<RsRequestPluginRequest>, Json<RsRequest>>(
                                "request_permanent",
                                Json(req),
                            )
                            .await;
                        if let Ok(Json(mut res)) = res {
                            log_info(
                                crate::tools::log::LogServiceType::Plugin,
                                format!("got plugin request permanent  {:?}", plugin.infos.name),
                            );
                            res.plugin_id = Some(plugin_with_cred.plugin.id.clone());
                            res.plugin_name = Some(plugin_with_cred.plugin.name.clone());
                            if res.mime.is_none() {
                                res.mime = get_mime_from_filename(&res.url);
                            }
                            if res.filename.is_none() {
                                res.filename = filename_from_path(&res.url);
                            }
                            return Ok(Some(res));
                        } else if let Err((error, code)) = res {
                            if code != 404 {
                                log_error(
                                    crate::tools::log::LogServiceType::Plugin,
                                    format!("Error request permanent {} {:?}", code, error),
                                )
                            }
                            let credential =
                                plugin_with_cred.credential.as_ref().map(|c| c.id.as_str());
                            let need = plugin_need(
                                &plugin_with_cred.plugin.id,
                                credential,
                                code,
                                &error.to_string(),
                            );
                            // Answered at once, unrun: that tells nothing of the link.
                            if plugin_ran(&(error, code)) {
                                blocked = need.or(blocked);
                            }
                        }
                    }
                }
            }
            match blocked {
                Some(need) => Err(crate::model::error::Error::Blocked(need).into()),
                None => Ok(None),
            }
        }
    }

    pub async fn lookup(
        &self,
        query: RsLookupQuery,
        plugins: Vec<PluginWithCredential>,
        target: Option<PluginTarget>,
    ) -> RsResult<Vec<LookupSourceResults>> {
        let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;

        let tasks: Vec<_> = {
            let plugins_guard = self.plugins.read().await;
            plugins
                .into_iter()
                .filter_map(|plugin_with_cred| {
                    plugins_guard
                        .iter()
                        .find(|p| p.filename == plugin_with_cred.plugin.path)
                        .filter(|p| p.infos.capabilities.contains(&PluginType::Lookup))
                        .map(|p| {
                            let plugin_runtime = self.for_call(p, &plugin_with_cred);
                            let plugin_id = plugin_with_cred.plugin.id.clone();
                            let plugin_name = plugin_with_cred.plugin.name.clone();
                            let wrapped_query = RsLookupWrapper {
                                query: query.clone(),
                                credential: plugin_with_cred
                                    .credential
                                    .clone()
                                    .map(PluginCredential::from),
                                params: build_plugin_params(&plugin_with_cred),
                            };
                            (plugin_runtime, plugin_id, plugin_name, wrapped_query)
                        })
                })
                .collect()
        };

        let handles: Vec<_> = tasks
            .into_iter()
            .map(|(plugin_runtime, plugin_id, plugin_name, wrapped_query)| {
                tokio::spawn(async move {
                    println!(
                        "Executing lookup for plugin {} lookup results... ",
                        plugin_name
                    );
                    let res = plugin_runtime
                        .call_get_error_code::<Json<RsLookupWrapper>, Json<LookupPluginResult>>(
                            "lookup",
                            Json(wrapped_query),
                        )
                        .await;
                    (plugin_id, plugin_name, res)
                })
            })
            .collect();

        let mut results: Vec<LookupSourceResults> = vec![];

        for handle in handles {
            match handle.await {
                Ok((plugin_id, plugin_name, Ok(Json(result)))) => {
                    log_info(
                        crate::tools::log::LogServiceType::Plugin,
                        format!("Lookup result from plugin {}", plugin_name),
                    );
                    if let Some(result) =
                        prepare_lookup_source_results(plugin_id, plugin_name, result)
                    {
                        results.push(result);
                    }
                }
                Ok((_, _, Err((error, code)))) => {
                    if code != 404 {
                        log_error(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Error request lookup {} {:?}", code, error),
                        );
                    }
                }
                Err(e) => {
                    log_error(
                        crate::tools::log::LogServiceType::Plugin,
                        format!("Plugin task panicked: {:?}", e),
                    );
                }
            }
        }
        Ok(results)
    }

    /// One plugin's lookup, its failure kept (`lookup` logs and skips them): a check
    /// of a person followed tells a failure, a rate limit (429) above all, from nothing
    /// found (`None`, the plugin's 404 too). The error is the plugin's message and code.
    pub async fn lookup_one(
        &self,
        query: RsLookupQuery,
        plugin_with_cred: PluginWithCredential,
    ) -> std::result::Result<Option<LookupSourceResults>, (String, i32)> {
        let plugin = self
            .plugins
            .read()
            .await
            .iter()
            .find(|p| p.filename == plugin_with_cred.plugin.path)
            .filter(|p| p.infos.capabilities.contains(&PluginType::Lookup))
            .map(|p| self.for_call(p, &plugin_with_cred))
            .ok_or_else(|| {
                (
                    format!("The plugin {} is not loaded", plugin_with_cred.plugin.name),
                    404,
                )
            })?;
        let wrapped_query = RsLookupWrapper {
            query,
            credential: plugin_with_cred
                .credential
                .clone()
                .map(PluginCredential::from),
            params: build_plugin_params(&plugin_with_cred),
        };
        match plugin
            .call_get_error_code::<Json<RsLookupWrapper>, Json<LookupPluginResult>>(
                "lookup",
                Json(wrapped_query),
            )
            .await
        {
            Ok(Json(result)) => Ok(prepare_lookup_source_results(
                plugin_with_cred.plugin.id,
                plugin_with_cred.plugin.name,
                result,
            )),
            Err((_, 404)) => Ok(None),
            Err((error, code)) => Err((error.to_string(), code)),
        }
    }

    pub async fn lookup_stream_grouped(
        self: &std::sync::Arc<Self>,
        query: RsLookupQuery,
        plugins: Vec<PluginWithCredential>,
        target: Option<PluginTarget>,
    ) -> RsResult<tokio::sync::mpsc::Receiver<LookupSourceResults>> {
        let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;
        let (tx, rx) = tokio::sync::mpsc::channel(16);

        let tasks: Vec<_> = {
            let plugins_guard = self.plugins.read().await;
            plugins
                .into_iter()
                .filter_map(|plugin_with_cred| {
                    plugins_guard
                        .iter()
                        .find(|p| p.filename == plugin_with_cred.plugin.path)
                        .filter(|p| p.infos.capabilities.contains(&PluginType::Lookup))
                        .map(|p| {
                            let plugin_runtime = self.for_call(p, &plugin_with_cred);
                            let plugin_id = plugin_with_cred.plugin.id.clone();
                            let plugin_name = plugin_with_cred.plugin.name.clone();
                            let wrapped_query = RsLookupWrapper {
                                query: query.clone(),
                                credential: plugin_with_cred
                                    .credential
                                    .clone()
                                    .map(PluginCredential::from),
                                params: build_plugin_params(&plugin_with_cred),
                            };
                            (plugin_runtime, plugin_id, plugin_name, wrapped_query)
                        })
                })
                .collect()
        };

        tokio::spawn(async move {
            let mut pending: futures::stream::FuturesUnordered<_> = tasks
                .into_iter()
                .map(|(plugin_runtime, plugin_id, plugin_name, wrapped_query)| {
                    tokio::spawn(async move {
                        println!("Executing lookup stream for plugin {} ...", plugin_name);
                        let res = plugin_runtime
                            .call_get_error_code::<Json<RsLookupWrapper>, Json<LookupPluginResult>>(
                                "lookup",
                                Json(wrapped_query),
                            )
                            .await;
                        (plugin_id, plugin_name, res)
                    })
                })
                .collect();

            while let Some(handle_result) = pending.next().await {
                match handle_result {
                    Ok((plugin_id, plugin_name, Ok(Json(result)))) => {
                        log_info(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Lookup stream result from plugin {}", plugin_name),
                        );
                        if let Some(result) =
                            prepare_lookup_source_results(plugin_id, plugin_name, result)
                        {
                            if tx.send(result).await.is_err() {
                                break;
                            }
                        }
                    }
                    Ok((_, _, Err((error, code)))) => {
                        if code != 404 {
                            log_error(
                                crate::tools::log::LogServiceType::Plugin,
                                format!("Error request lookup stream {} {:?}", code, error),
                            );
                        }
                    }
                    Err(e) => {
                        log_error(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Plugin task panicked: {:?}", e),
                        );
                    }
                }
            }
        });
        Ok(rx)
    }

    /// One metadata plugin's lookup, keeping its failure and its code (429: rate
    /// limited), where the grouped lookups only log it. None when it finds nothing.
    pub async fn lookup_metadata_one(
        &self,
        query: RsLookupQuery,
        plugin_with_cred: PluginWithCredential,
    ) -> std::result::Result<Option<RsLookupMetadataResults>, (String, i32)> {
        let plugin = self
            .plugins
            .read()
            .await
            .iter()
            .find(|p| p.filename == plugin_with_cred.plugin.path)
            .filter(|p| p.infos.capabilities.contains(&PluginType::LookupMetadata))
            .map(|p| self.for_call(p, &plugin_with_cred))
            .ok_or_else(|| {
                (
                    format!("The plugin {} is not loaded", plugin_with_cred.plugin.name),
                    404,
                )
            })?;
        let wrapped_query = RsLookupWrapper {
            query,
            credential: plugin_with_cred
                .credential
                .clone()
                .map(PluginCredential::from),
            params: build_plugin_params(&plugin_with_cred),
        };
        match plugin
            .call_get_error_code::<Json<RsLookupWrapper>, Json<RsLookupMetadataResults>>(
                "lookup_metadata",
                Json(wrapped_query),
            )
            .await
        {
            Ok(Json(results)) => Ok(Some(results)),
            Err((_, 404)) => Ok(None),
            Err((error, code)) => Err((error.to_string(), code)),
        }
    }

    pub async fn lookup_metadata(
        &self,
        query: RsLookupQuery,
        plugins: Vec<PluginWithCredential>,
        target: Option<PluginTarget>,
    ) -> RsResult<RsLookupMetadataResults> {
        let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;

        let tasks: Vec<_> = {
            let plugins_guard = self.plugins.read().await;
            plugins
                .into_iter()
                .filter_map(|plugin_with_cred| {
                    plugins_guard
                        .iter()
                        .find(|p| p.filename == plugin_with_cred.plugin.path)
                        .filter(|p| p.infos.capabilities.contains(&PluginType::LookupMetadata))
                        .map(|p| {
                            let plugin_runtime = self.for_call(p, &plugin_with_cred);
                            let plugin_name = plugin_with_cred.plugin.name.clone();
                            let wrapped_query = RsLookupWrapper {
                                query: query.clone(),
                                credential: plugin_with_cred
                                    .credential
                                    .clone()
                                    .map(PluginCredential::from),
                                params: build_plugin_params(&plugin_with_cred),
                            };
                            (plugin_runtime, plugin_name, wrapped_query)
                        })
                })
                .collect()
        };

        let handles: Vec<_> = tasks.into_iter().map(|(plugin_runtime, plugin_name, wrapped_query)| {
            tokio::spawn(async move {
                let res = plugin_runtime.call_get_error_code::<Json<RsLookupWrapper>, Json<RsLookupMetadataResults>>("lookup_metadata", Json(wrapped_query)).await;
                (plugin_name, res)
            })
        }).collect();

        let mut results = vec![];
        for handle in handles {
            match handle.await {
                Ok((plugin_name, Ok(Json(mut res)))) => {
                    log_info(
                        crate::tools::log::LogServiceType::Plugin,
                        format!("Lookup metadata result from plugin {}", plugin_name),
                    );
                    results.append(&mut res.results);
                }
                Ok((_, Err((error, code)))) => {
                    if code != 404 {
                        log_error(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Error request lookup_metadata {} {:?}", code, error),
                        );
                    }
                }
                Err(e) => {
                    log_error(
                        crate::tools::log::LogServiceType::Plugin,
                        format!("Plugin task panicked: {:?}", e),
                    );
                }
            }
        }
        Ok(RsLookupMetadataResults {
            results,
            next_page_key: None,
        })
    }

    pub async fn lookup_metadata_grouped(
        &self,
        query: RsLookupQuery,
        plugins: Vec<PluginWithCredential>,
        target: Option<PluginTarget>,
    ) -> RsResult<Vec<(String, String, RsLookupMetadataResults)>> {
        let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;

        let tasks: Vec<_> = {
            let plugins_guard = self.plugins.read().await;
            plugins
                .into_iter()
                .filter_map(|plugin_with_cred| {
                    plugins_guard
                        .iter()
                        .find(|p| p.filename == plugin_with_cred.plugin.path)
                        .filter(|p| p.infos.capabilities.contains(&PluginType::LookupMetadata))
                        .map(|p| {
                            let plugin_runtime = self.for_call(p, &plugin_with_cred);
                            let plugin_id = plugin_with_cred.plugin.path.clone();
                            let plugin_name = plugin_with_cred.plugin.name.clone();
                            let wrapped_query = RsLookupWrapper {
                                query: query.clone(),
                                credential: plugin_with_cred
                                    .credential
                                    .clone()
                                    .map(PluginCredential::from),
                                params: build_plugin_params(&plugin_with_cred),
                            };
                            (plugin_runtime, plugin_id, plugin_name, wrapped_query)
                        })
                })
                .collect()
        };

        let handles: Vec<_> = tasks.into_iter().map(|(plugin_runtime, plugin_id, plugin_name, wrapped_query)| {
            tokio::spawn(async move {
                let res = plugin_runtime.call_get_error_code::<Json<RsLookupWrapper>, Json<RsLookupMetadataResults>>("lookup_metadata", Json(wrapped_query)).await;
                (plugin_id, plugin_name, res)
            })
        }).collect();

        let mut results: Vec<(String, String, RsLookupMetadataResults)> = Vec::new();
        for handle in handles {
            match handle.await {
                Ok((plugin_id, plugin_name, Ok(Json(res)))) => {
                    log_info(
                        crate::tools::log::LogServiceType::Plugin,
                        format!("Lookup metadata result from plugin {}", plugin_name),
                    );
                    results.push((plugin_id, plugin_name, res));
                }
                Ok((_, _, Err((error, code)))) => {
                    if code != 404 {
                        log_error(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Error request lookup_metadata {} {:?}", code, error),
                        );
                    }
                }
                Err(e) => {
                    log_error(
                        crate::tools::log::LogServiceType::Plugin,
                        format!("Plugin task panicked: {:?}", e),
                    );
                }
            }
        }
        Ok(results)
    }

    pub async fn lookup_metadata_stream(
        self: &std::sync::Arc<Self>,
        query: RsLookupQuery,
        plugins: Vec<PluginWithCredential>,
        target: Option<PluginTarget>,
    ) -> RsResult<tokio::sync::mpsc::Receiver<RsLookupMetadataResults>> {
        let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;
        let (tx, rx) = tokio::sync::mpsc::channel(16);

        let tasks: Vec<_> = {
            let plugins_guard = self.plugins.read().await;
            plugins
                .into_iter()
                .filter_map(|plugin_with_cred| {
                    plugins_guard
                        .iter()
                        .find(|p| p.filename == plugin_with_cred.plugin.path)
                        .filter(|p| p.infos.capabilities.contains(&PluginType::LookupMetadata))
                        .map(|p| {
                            let plugin_runtime = self.for_call(p, &plugin_with_cred);
                            let plugin_name = plugin_with_cred.plugin.name.clone();
                            let wrapped_query = RsLookupWrapper {
                                query: query.clone(),
                                credential: plugin_with_cred
                                    .credential
                                    .clone()
                                    .map(PluginCredential::from),
                                params: build_plugin_params(&plugin_with_cred),
                            };
                            (plugin_runtime, plugin_name, wrapped_query)
                        })
                })
                .collect()
        };

        tokio::spawn(async move {
            let mut pending: futures::stream::FuturesUnordered<_> = tasks.into_iter().map(|(plugin_runtime, plugin_name, wrapped_query)| {
                tokio::spawn(async move {
                    let res = plugin_runtime.call_get_error_code::<Json<RsLookupWrapper>, Json<RsLookupMetadataResults>>("lookup_metadata", Json(wrapped_query)).await;
                    (plugin_name, res)
                })
            }).collect();

            while let Some(handle_result) = pending.next().await {
                match handle_result {
                    Ok((plugin_name, Ok(Json(res)))) => {
                        log_info(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Lookup metadata stream result from plugin {}", plugin_name),
                        );
                        if tx.send(res).await.is_err() {
                            break;
                        }
                    }
                    Ok((_, Err((error, code)))) => {
                        if code != 404 {
                            log_error(
                                crate::tools::log::LogServiceType::Plugin,
                                format!("Error request lookup_metadata {} {:?}", code, error),
                            );
                        }
                    }
                    Err(e) => {
                        log_error(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Plugin task panicked: {:?}", e),
                        );
                    }
                }
            }
        });
        Ok(rx)
    }

    pub async fn lookup_metadata_stream_grouped(
        self: &std::sync::Arc<Self>,
        query: RsLookupQuery,
        plugins: Vec<PluginWithCredential>,
        target: Option<PluginTarget>,
    ) -> RsResult<tokio::sync::mpsc::Receiver<(String, String, RsLookupMetadataResults)>> {
        let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;
        let (tx, rx) = tokio::sync::mpsc::channel(16);

        let tasks: Vec<_> = {
            let plugins_guard = self.plugins.read().await;
            plugins
                .into_iter()
                .filter_map(|plugin_with_cred| {
                    plugins_guard
                        .iter()
                        .find(|p| p.filename == plugin_with_cred.plugin.path)
                        .filter(|p| p.infos.capabilities.contains(&PluginType::LookupMetadata))
                        .map(|p| {
                            let plugin_runtime = self.for_call(p, &plugin_with_cred);
                            let plugin_id = plugin_with_cred.plugin.path.clone();
                            let plugin_name = plugin_with_cred.plugin.name.clone();
                            let wrapped_query = RsLookupWrapper {
                                query: query.clone(),
                                credential: plugin_with_cred
                                    .credential
                                    .clone()
                                    .map(PluginCredential::from),
                                params: build_plugin_params(&plugin_with_cred),
                            };
                            (plugin_runtime, plugin_id, plugin_name, wrapped_query)
                        })
                })
                .collect()
        };

        tokio::spawn(async move {
            let mut pending: futures::stream::FuturesUnordered<_> = tasks.into_iter().map(|(plugin_runtime, plugin_id, plugin_name, wrapped_query)| {
                tokio::spawn(async move {
                    let res = plugin_runtime.call_get_error_code::<Json<RsLookupWrapper>, Json<RsLookupMetadataResults>>("lookup_metadata", Json(wrapped_query)).await;
                    (plugin_id, plugin_name, res)
                })
            }).collect();

            while let Some(handle_result) = pending.next().await {
                match handle_result {
                    Ok((plugin_id, plugin_name, Ok(Json(res)))) => {
                        log_info(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Lookup metadata stream result from plugin {}", plugin_name),
                        );
                        if tx.send((plugin_id, plugin_name, res)).await.is_err() {
                            break;
                        }
                    }
                    Ok((_, _, Err((error, code)))) => {
                        if code != 404 {
                            log_error(
                                crate::tools::log::LogServiceType::Plugin,
                                format!("Error request lookup_metadata {} {:?}", code, error),
                            );
                        }
                    }
                    Err(e) => {
                        log_error(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Plugin task panicked: {:?}", e),
                        );
                    }
                }
            }
        });
        Ok(rx)
    }

    pub async fn lookup_images(
        &self,
        query: RsLookupQuery,
        plugins: Vec<PluginWithCredential>,
        target: Option<PluginTarget>,
    ) -> RsResult<Vec<ExternalImage>> {
        let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;

        let tasks: Vec<_> = {
            let plugins_guard = self.plugins.read().await;
            plugins
                .into_iter()
                .filter_map(|plugin_with_cred| {
                    plugins_guard
                        .iter()
                        .find(|p| p.filename == plugin_with_cred.plugin.path)
                        .filter(|p| p.infos.capabilities.contains(&PluginType::LookupMetadata))
                        .map(|p| {
                            let plugin_runtime = self.for_call(p, &plugin_with_cred);
                            let plugin_name = plugin_with_cred.plugin.name.clone();
                            let wrapped_query = RsLookupWrapper {
                                query: query.clone(),
                                credential: plugin_with_cred
                                    .credential
                                    .clone()
                                    .map(PluginCredential::from),
                                params: build_plugin_params(&plugin_with_cred),
                            };
                            (plugin_runtime, plugin_name, wrapped_query)
                        })
                })
                .collect()
        };

        let handles: Vec<_> = tasks
            .into_iter()
            .map(|(plugin_runtime, plugin_name, wrapped_query)| {
                tokio::spawn(async move {
                    let res = plugin_runtime
                        .call_get_error_code::<Json<RsLookupWrapper>, Json<Vec<ExternalImage>>>(
                            "lookup_metadata_images",
                            Json(wrapped_query),
                        )
                        .await;
                    (plugin_name, res)
                })
            })
            .collect();

        let mut results = vec![];
        for handle in handles {
            match handle.await {
                Ok((plugin_name, Ok(Json(mut res)))) => {
                    log_info(
                        crate::tools::log::LogServiceType::Plugin,
                        format!("Lookup metadata images result from plugin {}", plugin_name),
                    );
                    results.append(&mut res);
                }
                Ok((_, Err((error, code)))) => {
                    if code != 404 {
                        log_error(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Error request lookup_metadata_images {} {:?}", code, error),
                        );
                    }
                }
                Err(e) => {
                    log_error(
                        crate::tools::log::LogServiceType::Plugin,
                        format!("Plugin task panicked: {:?}", e),
                    );
                }
            }
        }
        Ok(results)
    }

    pub async fn lookup_images_grouped(
        &self,
        query: RsLookupQuery,
        plugins: Vec<PluginWithCredential>,
        target: Option<PluginTarget>,
    ) -> RsResult<HashMap<String, Vec<ExternalImage>>> {
        let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;

        let tasks: Vec<_> = {
            let plugins_guard = self.plugins.read().await;
            plugins
                .into_iter()
                .filter_map(|plugin_with_cred| {
                    plugins_guard
                        .iter()
                        .find(|p| p.filename == plugin_with_cred.plugin.path)
                        .filter(|p| p.infos.capabilities.contains(&PluginType::LookupMetadata))
                        .map(|p| {
                            let plugin_runtime = self.for_call(p, &plugin_with_cred);
                            let plugin_name = plugin_with_cred.plugin.name.clone();
                            let wrapped_query = RsLookupWrapper {
                                query: query.clone(),
                                credential: plugin_with_cred
                                    .credential
                                    .clone()
                                    .map(PluginCredential::from),
                                params: build_plugin_params(&plugin_with_cred),
                            };
                            (plugin_runtime, plugin_name, wrapped_query)
                        })
                })
                .collect()
        };

        let handles: Vec<_> = tasks
            .into_iter()
            .map(|(plugin_runtime, plugin_name, wrapped_query)| {
                tokio::spawn(async move {
                    let res = plugin_runtime
                        .call_get_error_code::<Json<RsLookupWrapper>, Json<Vec<ExternalImage>>>(
                            "lookup_metadata_images",
                            Json(wrapped_query),
                        )
                        .await;
                    (plugin_name, res)
                })
            })
            .collect();

        let mut results: HashMap<String, Vec<ExternalImage>> = HashMap::new();
        for handle in handles {
            match handle.await {
                Ok((plugin_name, Ok(Json(res)))) => {
                    log_info(
                        crate::tools::log::LogServiceType::Plugin,
                        format!("Lookup metadata images result from plugin {}", plugin_name),
                    );
                    results.entry(plugin_name).or_default().extend(res);
                }
                Ok((_, Err((error, code)))) => {
                    if code != 404 {
                        log_error(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Error request lookup_metadata_images {} {:?}", code, error),
                        );
                    }
                }
                Err(e) => {
                    log_error(
                        crate::tools::log::LogServiceType::Plugin,
                        format!("Plugin task panicked: {:?}", e),
                    );
                }
            }
        }
        Ok(results)
    }

    pub async fn lookup_images_stream(
        self: &std::sync::Arc<Self>,
        query: RsLookupQuery,
        plugins: Vec<PluginWithCredential>,
        target: Option<PluginTarget>,
    ) -> RsResult<tokio::sync::mpsc::Receiver<Vec<ExternalImage>>> {
        let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;
        let (tx, rx) = tokio::sync::mpsc::channel(16);

        let tasks: Vec<_> = {
            let plugins_guard = self.plugins.read().await;
            plugins
                .into_iter()
                .filter_map(|plugin_with_cred| {
                    plugins_guard
                        .iter()
                        .find(|p| p.filename == plugin_with_cred.plugin.path)
                        .filter(|p| p.infos.capabilities.contains(&PluginType::LookupMetadata))
                        .map(|p| {
                            let plugin_runtime = self.for_call(p, &plugin_with_cred);
                            let plugin_name = plugin_with_cred.plugin.name.clone();
                            let wrapped_query = RsLookupWrapper {
                                query: query.clone(),
                                credential: plugin_with_cred
                                    .credential
                                    .clone()
                                    .map(PluginCredential::from),
                                params: build_plugin_params(&plugin_with_cred),
                            };
                            (plugin_runtime, plugin_name, wrapped_query)
                        })
                })
                .collect()
        };

        tokio::spawn(async move {
            let mut pending: futures::stream::FuturesUnordered<_> = tasks
                .into_iter()
                .map(|(plugin_runtime, plugin_name, wrapped_query)| {
                    tokio::spawn(async move {
                        let res = plugin_runtime
                            .call_get_error_code::<Json<RsLookupWrapper>, Json<Vec<ExternalImage>>>(
                                "lookup_metadata_images",
                                Json(wrapped_query),
                            )
                            .await;
                        (plugin_name, res)
                    })
                })
                .collect();

            while let Some(handle_result) = pending.next().await {
                match handle_result {
                    Ok((plugin_name, Ok(Json(res)))) => {
                        log_info(
                            crate::tools::log::LogServiceType::Plugin,
                            format!(
                                "Lookup metadata images stream result from plugin {}",
                                plugin_name
                            ),
                        );
                        if tx.send(res).await.is_err() {
                            break;
                        }
                    }
                    Ok((_, Err((error, code)))) => {
                        if code != 404 {
                            log_error(
                                crate::tools::log::LogServiceType::Plugin,
                                format!(
                                    "Error request lookup_metadata_images {} {:?}",
                                    code, error
                                ),
                            );
                        }
                    }
                    Err(e) => {
                        log_error(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Plugin task panicked: {:?}", e),
                        );
                    }
                }
            }
        });
        Ok(rx)
    }

    pub async fn lookup_images_stream_grouped(
        self: &std::sync::Arc<Self>,
        query: RsLookupQuery,
        plugins: Vec<PluginWithCredential>,
        target: Option<PluginTarget>,
    ) -> RsResult<tokio::sync::mpsc::Receiver<(String, Vec<ExternalImage>)>> {
        let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;
        let (tx, rx) = tokio::sync::mpsc::channel(16);

        let tasks: Vec<_> = {
            let plugins_guard = self.plugins.read().await;
            plugins
                .into_iter()
                .filter_map(|plugin_with_cred| {
                    plugins_guard
                        .iter()
                        .find(|p| p.filename == plugin_with_cred.plugin.path)
                        .filter(|p| p.infos.capabilities.contains(&PluginType::LookupMetadata))
                        .map(|p| {
                            let plugin_runtime = self.for_call(p, &plugin_with_cred);
                            let plugin_name = plugin_with_cred.plugin.name.clone();
                            let wrapped_query = RsLookupWrapper {
                                query: query.clone(),
                                credential: plugin_with_cred
                                    .credential
                                    .clone()
                                    .map(PluginCredential::from),
                                params: build_plugin_params(&plugin_with_cred),
                            };
                            (plugin_runtime, plugin_name, wrapped_query)
                        })
                })
                .collect()
        };

        tokio::spawn(async move {
            let mut pending: futures::stream::FuturesUnordered<_> = tasks
                .into_iter()
                .map(|(plugin_runtime, plugin_name, wrapped_query)| {
                    tokio::spawn(async move {
                        let res = plugin_runtime
                            .call_get_error_code::<Json<RsLookupWrapper>, Json<Vec<ExternalImage>>>(
                                "lookup_metadata_images",
                                Json(wrapped_query),
                            )
                            .await;
                        (plugin_name, res)
                    })
                })
                .collect();

            while let Some(handle_result) = pending.next().await {
                match handle_result {
                    Ok((plugin_name, Ok(Json(res)))) => {
                        log_info(
                            crate::tools::log::LogServiceType::Plugin,
                            format!(
                                "Lookup metadata images stream result from plugin {}",
                                plugin_name
                            ),
                        );
                        if tx.send((plugin_name, res)).await.is_err() {
                            break;
                        }
                    }
                    Ok((_, Err((error, code)))) => {
                        if code != 404 {
                            log_error(
                                crate::tools::log::LogServiceType::Plugin,
                                format!(
                                    "Error request lookup_metadata_images {} {:?}",
                                    code, error
                                ),
                            );
                        }
                    }
                    Err(e) => {
                        log_error(
                            crate::tools::log::LogServiceType::Plugin,
                            format!("Plugin task panicked: {:?}", e),
                        );
                    }
                }
            }
        });
        Ok(rx)
    }

    /// Check if a request can be played/downloaded instantly without needing to add to service first
    pub async fn check_instant(
        &self,
        request: RsRequest,
        plugins: Vec<PluginWithCredential>,
        target: Option<PluginTarget>,
    ) -> RsResult<Option<bool>> {
        let plugins = Self::filter_plugins_by_target(plugins, &target, None)?;
        for plugin_with_cred in plugins {
            if let Some(plugin) = self.plugin_for_call(&plugin_with_cred).await {
                if plugin.infos.capabilities.contains(&PluginType::Request) {
                    let req = RsRequestPluginRequest {
                        request: request.clone(),
                        credential: plugin_with_cred
                            .credential
                            .clone()
                            .map(PluginCredential::from),
                        params: build_plugin_params(&plugin_with_cred),
                    };
                    let res = plugin
                        .call_get_error_code::<Json<RsRequestPluginRequest>, Json<bool>>(
                            "check_instant",
                            Json(req),
                        )
                        .await;
                    if let Ok(Json(instant)) = res {
                        return Ok(Some(instant));
                    } else if let Err((error, code)) = res {
                        if code != 404 {
                            log_error(
                                crate::tools::log::LogServiceType::Plugin,
                                format!("Error check_instant: {} {:?}", code, error),
                            );
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    /// Add a request for processing (RequireAdd status)
    /// Returns the plugin_id and the response from the plugin
    pub async fn request_add(
        &self,
        request: RsRequest,
        plugins: Vec<PluginWithCredential>,
        target: Option<PluginTarget>,
    ) -> RsResult<Option<(String, RsRequestAddResponse)>> {
        let plugins = Self::filter_plugins_by_target(plugins, &target, Some(&request))?;
        for plugin_with_cred in plugins.iter() {
            if let Some(plugin) = self.plugin_for_call(plugin_with_cred).await {
                if plugin.infos.capabilities.contains(&PluginType::Request) {
                    let req = RsRequestPluginRequest {
                        request: request.clone(),
                        credential: plugin_with_cred
                            .credential
                            .clone()
                            .map(PluginCredential::from),
                        params: build_plugin_params(&plugin_with_cred),
                    };
                    let res = plugin.call_get_error_code::<Json<RsRequestPluginRequest>, Json<RsRequestAddResponse>>("request_add", Json(req)).await;
                    if let Ok(Json(mut response)) = res {
                        // Convert relative ETA (ms) to absolute UTC timestamp (ms)
                        if let Some(relative_eta) = response.eta {
                            let now_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis() as i64)
                                .unwrap_or(0);
                            response.eta = Some(now_ms + relative_eta);
                        }
                        return Ok(Some((plugin_with_cred.plugin.id.clone(), response)));
                    } else if let Err((error, code)) = res {
                        if code != 404 {
                            log_error(
                                crate::tools::log::LogServiceType::Plugin,
                                format!("Error request_add: {} {:?}", code, error),
                            );
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    /// Get progress of a processing task
    pub async fn get_processing_progress(
        &self,
        processing_id: &str,
        plugin_with_cred: &PluginWithCredential,
    ) -> RsResult<RsProcessingProgress> {
        if let Some(plugin) = self.plugin_for_call(plugin_with_cred).await {
            let req = RsProcessingActionRequest {
                processing_id: processing_id.to_string(),
                credential: plugin_with_cred
                    .credential
                    .clone()
                    .map(PluginCredential::from),
                params: build_plugin_params(plugin_with_cred),
            };
            let res = plugin
                .call_get_error_code::<Json<RsProcessingActionRequest>, Json<RsProcessingProgress>>(
                    "get_progress",
                    Json(req),
                )
                .await;
            match res {
                Ok(Json(mut progress)) => {
                    // Convert relative ETA (ms) to absolute UTC timestamp (ms)
                    if let Some(relative_eta) = progress.eta {
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0);
                        progress.eta = Some(now_ms + relative_eta);
                    }
                    Ok(progress)
                }
                Err(error) => Err(plugin_call_error(&plugin.infos.name, "get_progress", error)),
            }
        } else {
            Err(Error::NotFound(format!(
                "Plugin not found: {}",
                plugin_with_cred.plugin.path
            )))
        }
    }

    /// Pause a processing task
    pub async fn pause_processing(
        &self,
        processing_id: &str,
        plugin_with_cred: &PluginWithCredential,
    ) -> RsResult<()> {
        if let Some(plugin) = self.plugin_for_call(plugin_with_cred).await {
            let req = RsProcessingActionRequest {
                processing_id: processing_id.to_string(),
                credential: plugin_with_cred
                    .credential
                    .clone()
                    .map(PluginCredential::from),
                params: build_plugin_params(plugin_with_cred),
            };
            let res = plugin
                .call_get_error_code::<Json<RsProcessingActionRequest>, ()>("pause", Json(req))
                .await;
            match res {
                Ok(()) => Ok(()),
                Err(error) => Err(plugin_call_error(&plugin.infos.name, "pause", error)),
            }
        } else {
            Err(Error::NotFound(format!(
                "Plugin not found: {}",
                plugin_with_cred.plugin.path
            )))
        }
    }

    /// Remove/cancel a processing task
    pub async fn remove_processing(
        &self,
        processing_id: &str,
        plugin_with_cred: &PluginWithCredential,
    ) -> RsResult<()> {
        if let Some(plugin) = self.plugin_for_call(plugin_with_cred).await {
            let req = RsProcessingActionRequest {
                processing_id: processing_id.to_string(),
                credential: plugin_with_cred
                    .credential
                    .clone()
                    .map(PluginCredential::from),
                params: build_plugin_params(plugin_with_cred),
            };
            let res = plugin
                .call_get_error_code::<Json<RsProcessingActionRequest>, ()>("remove", Json(req))
                .await;
            match res {
                Ok(()) => Ok(()),
                Err(error) => Err(plugin_call_error(&plugin.infos.name, "remove", error)),
            }
        } else {
            Err(Error::NotFound(format!(
                "Plugin not found: {}",
                plugin_with_cred.plugin.path
            )))
        }
    }
}
