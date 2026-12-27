use rs_plugin_common_interfaces::{
    ImageType,
    domain::media::{FileEpisode, MediaItemReference},
    lookup::{
        RsLookupBook, RsLookupMovie, RsLookupPersonFilter, RsLookupSerieFilter, RsLookupTagFilter,
    },
    request::RsGroupDownload,
};
use serde::{Deserialize, Serialize};

pub use crate::domain::image::ImageRequestOptions;
/// The payloads of the search streams' `results` events: what one source found.
/// `SearchResultGroup` for a metadata search, `SseLookupSearchEvent` for a file
/// search.
pub use rs_plugin_common_interfaces::lookup::{
    SearchResultGroup, SseLookupSearchEvent, SseLookupSearchResult,
};

pub mod backups;
pub mod blockers;
pub mod convert_samples;
pub mod credentials;
pub mod file_etag;
pub mod image_cache;
pub mod infos;
pub mod libraries;
pub mod mw_auth;
pub mod mw_range;
pub mod ping;
pub mod plugins;
pub mod sessions;
pub mod sse;
pub mod upload_keys;
pub mod users;

pub mod books;
pub mod channels;
pub mod episodes;
pub mod library_plugins;
pub mod medias;
pub mod movies;
pub mod people;
pub mod search;
pub mod series;
pub mod server_tools;
pub mod tags;

/// Options shared by book, movie, and series deletion endpoints.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteWithMediasQuery {
    #[serde(default)]
    pub delete_medias: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SearchQuery<T> {
    #[serde(flatten)]
    pub lookup: T,
    pub source: Option<String>,
    /// URL-encoded JSON containing optional `people`, `series`, and `tags` arrays.
    pub filters: Option<String>,
}

impl<T> SearchQuery<T> {
    pub fn sources(&self) -> Option<Vec<String>> {
        parse_sources(self.source.as_deref())
    }

    pub fn filters(&self) -> crate::Result<Option<LookupRelationFilters>> {
        parse_lookup_filters(self.filters.as_deref())
    }
}

#[derive(Debug, Deserialize, Default, Clone, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LookupRelationFilters {
    pub people: Option<Vec<RsLookupPersonFilter>>,
    pub series: Option<Vec<RsLookupSerieFilter>>,
    pub tags: Option<Vec<RsLookupTagFilter>>,
}

impl LookupRelationFilters {
    pub fn is_empty(&self) -> bool {
        self.people.as_ref().is_none_or(Vec::is_empty)
            && self.series.as_ref().is_none_or(Vec::is_empty)
            && self.tags.as_ref().is_none_or(Vec::is_empty)
    }

    pub fn apply_to_book(&self, lookup: &mut RsLookupBook) {
        lookup.people.clone_from(&self.people);
        lookup.series.clone_from(&self.series);
        lookup.tags.clone_from(&self.tags);
    }

    pub fn apply_to_movie(&self, lookup: &mut RsLookupMovie) {
        lookup.people.clone_from(&self.people);
        lookup.series.clone_from(&self.series);
        lookup.tags.clone_from(&self.tags);
    }
}

pub fn parse_lookup_filters(value: Option<&str>) -> crate::Result<Option<LookupRelationFilters>> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    serde_json::from_str(value).map(Some).map_err(|error| {
        crate::Error::InvalidParams(format!("Invalid plugin search filters: {error}"))
    })
}

/// Provider-specific pagination options for media/download lookups.
///
/// Page keys are opaque values interpreted by lookup plugins. Clients should
/// send the key back together with the source that produced it.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LookupPagination {
    pub name: Option<String>,
    pub page_key: Option<String>,
    pub source: Option<String>,
    /// Reads the plugins whatever results the server keeps (the medias of a person,
    /// `model::person_lookups`): no other lookup keeps any.
    #[serde(default)]
    pub refresh: bool,
}

impl LookupPagination {
    pub fn name(&self) -> Option<String> {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .map(str::to_string)
    }

    pub fn resolve(&self) -> crate::Result<(Option<String>, Option<Vec<String>>)> {
        let page_key = self
            .page_key
            .as_ref()
            .filter(|key| !key.trim().is_empty())
            .cloned();
        let sources = parse_sources(self.source.as_deref());

        if page_key.is_some() && sources.as_ref().map(Vec::len) != Some(1) {
            return Err(crate::Error::InvalidParams(
                "pageKey requires exactly one non-empty source".to_string(),
            ));
        }

        Ok((page_key, sources))
    }
}

fn parse_sources(source: Option<&str>) -> Option<Vec<String>> {
    source.and_then(|source| {
        let sources: Vec<_> = source
            .split(',')
            .map(str::trim)
            .filter(|source| !source.is_empty())
            .map(str::to_string)
            .collect();
        (!sources.is_empty()).then_some(sources)
    })
}

pub fn bind_downloads_to_movie(downloads: &mut [RsGroupDownload], movie_id: &str) {
    for download in downloads {
        for request in &mut download.requests {
            request.movie = Some(movie_id.to_owned());
        }
        download.infos.get_or_insert_default().movie = Some(movie_id.to_owned());
    }
}

pub fn bind_downloads_to_book(downloads: &mut [RsGroupDownload], book_id: &str) {
    for download in downloads {
        for request in &mut download.requests {
            request.book = Some(FileEpisode {
                id: book_id.to_owned(),
                season: None,
                episode: None,
                episode_to: None,
            });
        }
        download.infos.get_or_insert_default().book = Some(book_id.to_owned());
    }
}

/// Tags every request (and group) with the person, keeping people already set.
pub fn bind_downloads_to_person(downloads: &mut [RsGroupDownload], person_id: &str) {
    fn add(people: &mut Option<Vec<String>>, person_id: &str) {
        let people = people.get_or_insert_default();
        if !people.iter().any(|p| p == person_id) {
            people.push(person_id.to_owned());
        }
    }
    for download in downloads {
        for request in &mut download.requests {
            add(&mut request.people, person_id);
        }
        let group_people = download
            .infos
            .get_or_insert_default()
            .add_people
            .get_or_insert_default();
        if !group_people.iter().any(|p| p.id == person_id) {
            group_people.push(MediaItemReference {
                id: person_id.to_owned(),
                conf: Some(100),
                model: None,
            });
        }
    }
}

pub fn bind_downloads_to_series(
    downloads: &mut [RsGroupDownload],
    serie_id: &str,
    season: u32,
    episode: Option<u32>,
) {
    for download in downloads {
        for request in &mut download.requests {
            request.albums = Some(vec![serie_id.to_owned()]);
            request.season = Some(season);
            if episode.is_some() {
                request.episode = episode;
            }
        }

        let association = FileEpisode {
            id: serie_id.to_owned(),
            season: Some(season),
            episode: episode.or_else(|| download.requests.first().and_then(|r| r.episode)),
            episode_to: None,
        };
        let associations = download
            .infos
            .get_or_insert_default()
            .add_series
            .get_or_insert_default();
        if let Some(existing) = associations.iter_mut().find(|item| item.id == serie_id) {
            *existing = association;
        } else {
            associations.push(association);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn person_binding_tags_requests_and_groups_once() {
        let mut downloads = vec![RsGroupDownload {
            requests: vec![
                RsRequest {
                    url: "https://example.test/a.jpg".into(),
                    people: Some(vec!["other".into()]),
                    ..Default::default()
                },
                RsRequest {
                    url: "https://example.test/b.jpg".into(),
                    people: Some(vec!["person-id".into()]),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }];
        bind_downloads_to_person(&mut downloads, "person-id");
        bind_downloads_to_person(&mut downloads, "person-id");

        let group = &downloads[0];
        assert_eq!(
            group.requests[0].people,
            Some(vec!["other".to_string(), "person-id".to_string()])
        );
        assert_eq!(
            group.requests[1].people,
            Some(vec!["person-id".to_string()])
        );
        let group_people = group
            .infos
            .as_ref()
            .and_then(|i| i.add_people.clone())
            .unwrap();
        assert_eq!(group_people.len(), 1);
        assert_eq!(group_people[0].id, "person-id");
    }

    use super::{
        LookupPagination, SearchResultGroup, SseLookupSearchEvent, bind_downloads_to_movie,
        bind_downloads_to_person, bind_downloads_to_series, parse_lookup_filters,
    };
    use rs_plugin_common_interfaces::domain::movie::Movie;
    use rs_plugin_common_interfaces::domain::person::PersonType;
    use rs_plugin_common_interfaces::lookup::{
        RsLookupMatchType, RsLookupMetadataResult, RsLookupMetadataResultWrapper,
        RsLookupMetadataResults,
    };
    use rs_plugin_common_interfaces::request::{RsGroupDownload, RsRequest};

    /// The payloads of the search streams as this server defined them until they
    /// moved to `rs-plugin-common-interfaces` 0.48.0. The shared types must give
    /// the same JSON.
    mod legacy {
        use rs_plugin_common_interfaces::lookup::{RsLookupMatchType, RsLookupMetadataResults};
        use rs_plugin_common_interfaces::request::{RsGroupDownload, RsRequest};
        use serde::Serialize;

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        pub struct SseSearchEvent<'a> {
            pub source_id: &'a str,
            pub source_name: &'a str,
            #[serde(flatten)]
            pub data: &'a RsLookupMetadataResults,
        }

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        pub struct SearchResultGroup {
            pub source_id: String,
            pub source_name: String,
            #[serde(flatten)]
            pub data: RsLookupMetadataResults,
        }

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        pub struct SseLookupSearchEvent<'a> {
            pub source_id: &'a str,
            pub source_name: &'a str,
            pub results: &'a [SseLookupSearchResult<'a>],
            pub downloads: &'a [RsGroupDownload],
            #[serde(skip_serializing_if = "Option::is_none")]
            pub next_page_key: Option<&'a str>,
        }

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        pub struct SseLookupSearchResult<'a> {
            pub request: &'a RsRequest,
            pub match_type: Option<RsLookupMatchType>,
        }

        impl<'a> SseLookupSearchResult<'a> {
            pub fn from_groups(groups: &'a [RsGroupDownload]) -> Vec<Self> {
                groups
                    .iter()
                    .flat_map(|download| {
                        download
                            .requests
                            .iter()
                            .map(|request| SseLookupSearchResult {
                                request,
                                match_type: download.match_type.clone(),
                            })
                    })
                    .collect()
            }
        }
    }

    #[test]
    fn lookup_pagination_normalizes_name_and_source_but_preserves_page_key() {
        let pagination: LookupPagination = serde_json::from_value(serde_json::json!({
            "name": "  alternate title  ",
            "pageKey": "  cursor-2  ",
            "source": "  plugin-a  "
        }))
        .expect("deserialize lookup pagination");

        let (page_key, sources) = pagination.resolve().expect("resolve pagination");
        assert_eq!(pagination.name().as_deref(), Some("alternate title"));
        assert_eq!(page_key.as_deref(), Some("  cursor-2  "));
        assert_eq!(sources, Some(vec!["plugin-a".to_string()]));
    }

    #[test]
    fn lookup_pagination_ignores_an_empty_name_and_page_key() {
        let pagination = LookupPagination {
            name: Some("   ".to_string()),
            page_key: Some("   ".to_string()),
            source: None,
            refresh: false,
        };

        let (page_key, sources) = pagination.resolve().expect("resolve pagination");
        assert_eq!(pagination.name(), None);
        assert_eq!(page_key, None);
        assert_eq!(sources, None);
    }

    #[test]
    fn lookup_pagination_rejects_a_page_key_without_exactly_one_source() {
        for source in [None, Some("   ".to_string()), Some("a,b".to_string())] {
            let pagination = LookupPagination {
                name: None,
                page_key: Some("cursor-2".to_string()),
                source,
                refresh: false,
            };

            assert!(matches!(
                pagination.resolve(),
                Err(crate::Error::InvalidParams(_))
            ));
        }
    }

    #[test]
    fn plugin_search_filters_parse_structured_relations() {
        let filters = parse_lookup_filters(Some(
            r#"{"people":[{"name":"Ursula Le Guin"},{"name":"Greta Gerwig","role":"Director"}],"series":[{"ids":{"openlibrary":"OL1L"}}],"tags":[{"name":"Fantasy"},{"ids":{"openlib-tag":"science_fiction"}}]}"#,
        ))
        .expect("parse filters")
        .expect("filters");

        let people = filters.people.expect("people");
        assert_eq!(people[0].role, None);
        assert_eq!(people[1].role, Some(PersonType::Director));
        assert_eq!(
            filters.series.expect("series")[0]
                .ids
                .as_ref()
                .and_then(|ids| ids.get("openlibrary")),
            Some("OL1L")
        );
        assert_eq!(
            filters.tags.expect("tags")[0].name.as_deref(),
            Some("Fantasy")
        );
    }

    #[test]
    fn plugin_search_filters_reject_invalid_json_and_unknown_fields() {
        for value in ["not-json", r#"{"actor":"Someone"}"#] {
            assert!(matches!(
                parse_lookup_filters(Some(value)),
                Err(crate::Error::InvalidParams(_))
            ));
        }
        assert_eq!(parse_lookup_filters(Some("   ")).unwrap(), None);
    }

    #[test]
    fn lookup_stream_keeps_legacy_results_flattened() {
        let first = RsRequest {
            url: "https://example.test/page-1.jpg".to_string(),
            ..Default::default()
        };
        let second = RsRequest {
            url: "https://example.test/page-2.jpg".to_string(),
            ..Default::default()
        };
        let group = RsGroupDownload {
            group: true,
            group_filename: Some("Chapter 1".to_string()),
            requests: vec![first.clone(), second.clone()],
            ..Default::default()
        };

        let event =
            SseLookupSearchEvent::new("plugin-id".into(), "Plugin name".into(), vec![group], None);

        assert_eq!(event.results.len(), 2);
        assert_eq!(event.results[0].request, first);
        assert_eq!(event.results[1].request, second);
        assert_eq!(event.downloads[0].requests, [first, second]);
    }

    #[test]
    fn lookup_stream_serializes_complete_downloads_alongside_legacy_results() {
        let group = RsGroupDownload {
            group: true,
            group_filename: Some("Chapter 1".to_string()),
            requests: vec![RsRequest {
                url: "https://example.test/page-1.jpg".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let event = SseLookupSearchEvent::new(
            "plugin-id".into(),
            "Plugin name".into(),
            vec![group],
            Some("cursor-2".into()),
        );
        let value = serde_json::to_value(event).expect("serialize lookup event");

        assert_eq!(value["results"].as_array().map(Vec::len), Some(1));
        assert_eq!(value["downloads"][0]["group"], true);
        assert_eq!(value["downloads"][0]["groupFilename"], "Chapter 1");
        assert_eq!(value["nextPageKey"], "cursor-2");
        assert_eq!(
            value["downloads"][0]["requests"].as_array().map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn lookup_stream_event_keeps_the_json_of_the_server_structs() {
        let request = |url: &str| RsRequest {
            url: url.to_string(),
            plugin_id: Some("plugin-id".to_string()),
            plugin_name: Some("Plugin name".to_string()),
            ..Default::default()
        };
        let mut downloads = vec![
            RsGroupDownload {
                group: true,
                group_filename: Some("Alien (1979)".to_string()),
                requests: vec![
                    request("https://example.test/alien.cd1.mkv"),
                    request("https://example.test/alien.cd2.mkv"),
                ],
                match_type: Some(RsLookupMatchType::ExactId),
                ..Default::default()
            },
            RsGroupDownload {
                requests: vec![request("https://example.test/alien.mkv")],
                ..Default::default()
            },
        ];
        bind_downloads_to_movie(&mut downloads, "movie-id");

        for next_page_key in [Some("cursor-2"), None] {
            let results = legacy::SseLookupSearchResult::from_groups(&downloads);
            let expected = serde_json::to_string(&legacy::SseLookupSearchEvent {
                source_id: "plugin-id",
                source_name: "Plugin name",
                results: &results,
                downloads: &downloads,
                next_page_key,
            })
            .expect("serialize legacy lookup event");

            let event = SseLookupSearchEvent::new(
                "plugin-id".to_string(),
                "Plugin name".to_string(),
                downloads.clone(),
                next_page_key.map(str::to_string),
            );
            assert_eq!(
                serde_json::to_string(&event).expect("serialize lookup event"),
                expected
            );
        }

        // The legacy `results` field: every request, with its download's match type.
        let event =
            SseLookupSearchEvent::new("plugin-id".into(), "Plugin name".into(), downloads, None);
        let value = serde_json::to_value(&event).expect("serialize lookup event");
        let results = value["results"].as_array().expect("results");
        assert_eq!(results.len(), 3);
        assert_eq!(
            results[1]["request"]["url"],
            "https://example.test/alien.cd2.mkv"
        );
        assert_eq!(results[1]["request"]["movie"], "movie-id");
        assert_eq!(results[1]["matchType"], "exactId");
        assert_eq!(results[2]["matchType"], serde_json::Value::Null);
        assert!(value.get("nextPageKey").is_none());

        // The fields around the downloads, in the order clients have always received.
        let empty = SseLookupSearchEvent::new(
            "plugin-id".into(),
            "Plugin name".into(),
            vec![],
            Some("cursor-2".into()),
        );
        assert_eq!(
            serde_json::to_string(&empty).expect("serialize lookup event"),
            r#"{"sourceId":"plugin-id","sourceName":"Plugin name","results":[],"downloads":[],"nextPageKey":"cursor-2"}"#
        );
    }

    #[test]
    fn metadata_search_event_keeps_the_json_of_the_server_structs() {
        for next_page_key in [Some("2".to_string()), None] {
            let data = RsLookupMetadataResults {
                results: vec![RsLookupMetadataResultWrapper {
                    metadata: RsLookupMetadataResult::Movie(Movie {
                        id: "tmdb:348".to_string(),
                        name: "Alien".to_string(),
                        year: Some(1979),
                        ..Default::default()
                    }),
                    relations: None,
                    match_type: Some(RsLookupMatchType::ExactText),
                }],
                next_page_key,
            };
            // What the stream handlers sent, and what the search routes returned.
            let expected = serde_json::to_string(&legacy::SseSearchEvent {
                source_id: "plugin-id",
                source_name: "Plugin name",
                data: &data,
            })
            .expect("serialize legacy search event");
            let expected_group = serde_json::to_string(&legacy::SearchResultGroup {
                source_id: "plugin-id".to_string(),
                source_name: "Plugin name".to_string(),
                data: data.clone(),
            })
            .expect("serialize legacy search group");
            assert_eq!(expected, expected_group);

            let group = SearchResultGroup {
                source_id: "plugin-id".to_string(),
                source_name: "Plugin name".to_string(),
                data,
            };
            assert_eq!(
                serde_json::to_string(&group).expect("serialize search group"),
                expected
            );
        }

        let empty = SearchResultGroup {
            source_id: "plugin-id".to_string(),
            source_name: "Plugin name".to_string(),
            data: RsLookupMetadataResults {
                results: vec![],
                next_page_key: Some("2".to_string()),
            },
        };
        assert_eq!(
            serde_json::to_string(&empty).expect("serialize search group"),
            r#"{"sourceId":"plugin-id","sourceName":"Plugin name","results":[],"nextPageKey":"2"}"#
        );
    }

    #[test]
    fn lookup_stream_binds_grouped_downloads_to_the_selected_movie() {
        let mut downloads = vec![RsGroupDownload {
            group: true,
            requests: vec![RsRequest::default(), RsRequest::default()],
            ..Default::default()
        }];

        bind_downloads_to_movie(&mut downloads, "movie-id");

        assert!(
            downloads[0]
                .requests
                .iter()
                .all(|request| request.movie.as_deref() == Some("movie-id"))
        );
        assert_eq!(
            downloads[0]
                .infos
                .as_ref()
                .and_then(|infos| infos.movie.as_deref()),
            Some("movie-id")
        );
    }

    #[test]
    fn lookup_stream_binds_grouped_downloads_to_the_selected_episode() {
        let mut downloads = vec![RsGroupDownload {
            group: true,
            requests: vec![RsRequest::default(), RsRequest::default()],
            ..Default::default()
        }];

        bind_downloads_to_series(&mut downloads, "serie-id", 2, Some(3));

        assert!(downloads[0].requests.iter().all(|request| {
            request.albums.as_deref() == Some(&["serie-id".to_owned()][..])
                && request.season == Some(2)
                && request.episode == Some(3)
        }));
        let association = downloads[0]
            .infos
            .as_ref()
            .and_then(|infos| infos.add_series.as_ref())
            .and_then(|series| series.first())
            .expect("series association");
        assert_eq!(association.id, "serie-id");
        assert_eq!(association.season, Some(2));
        assert_eq!(association.episode, Some(3));
    }

    #[test]
    fn lookup_stream_season_binding_preserves_provider_episode_numbers() {
        let mut downloads = vec![RsGroupDownload {
            group: true,
            requests: vec![RsRequest {
                episode: Some(4),
                ..Default::default()
            }],
            ..Default::default()
        }];

        bind_downloads_to_series(&mut downloads, "serie-id", 2, None);

        assert_eq!(downloads[0].requests[0].episode, Some(4));
        let association = downloads[0]
            .infos
            .as_ref()
            .and_then(|infos| infos.add_series.as_ref())
            .and_then(|series| series.first())
            .expect("series association");
        assert_eq!(association.id, "serie-id");
        assert_eq!(association.season, Some(2));
        assert_eq!(association.episode, Some(4));
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImageUploadOptions {
    #[serde(rename = "type")]
    kind: ImageType,
}

#[derive(Debug, Deserialize)]
pub struct RatingUpdateBody {
    pub rating: f64,
}
