use crate::domain::backup::BackupProcessStatusExt;
use crate::model::libraries::LibraryMessageExt;
use std::{convert::Infallible, time::Duration};

use axum::{
    Router,
    extract::{Query, State},
    http::{HeaderName, HeaderValue, header::CACHE_CONTROL},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::get,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use rs_plugin_common_interfaces::domain::person_follow::{
    PersonFollowsMessage, PersonQueueMessage,
};

use crate::{
    Result,
    domain::{
        backup::{BackupFileProgress, BackupMessage, BackupWithStatus, RestoreStatus},
        blocker::BlockersMessage,
        book::BooksMessage,
        channel::ChannelMessage,
        episode::EpisodesMessage,
        library::{LibraryMessage, LibraryRole, LibraryStatusMessage},
        media::{ConvertMessage, MediasMessage, UploadProgressMessage},
        movie::MoviesMessage,
        people::PeopleMessage,
        request_processing::RequestProcessingMessage,
        serie::SeriesMessage,
        tag::TagMessage,
        view_progress::ViewProgress,
        watched::{Unwatched, Watched},
    },
    model::{
        ModelController,
        credentials::LibrarySignIns,
        embeddings::{EmbeddingProgressMessage, check_library_wide_access},
        libraries::LibrarySocketMessage,
        media_progresses::MediasProgressMessage,
        media_ratings::MediasRatingMessage,
        restore::Restores,
        tagging::TaggingProgressMessage,
        users::{ConnectedUser, UserRole},
    },
};

/// Unified SSE event that wraps all possible event types
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SseEvent {
    Library(LibraryMessage),
    LibraryStatus(LibraryStatusMessage),
    Medias(MediasMessage),
    UploadProgress(UploadProgressMessage),
    ConvertProgress(ConvertMessage),
    Episodes(EpisodesMessage),
    Series(SeriesMessage),
    Movies(MoviesMessage),
    Books(BooksMessage),
    People(PeopleMessage),
    Tags(TagMessage),
    Backups(BackupMessage),
    BackupsFiles(BackupFileProgress),
    Restores(RestoreStatus),
    MediaProgress(MediasProgressMessage),
    MediaRating(MediasRatingMessage),
    Watched(Watched),
    Unwatched(Unwatched),
    ViewProgress(ViewProgress),
    RequestProcessing(RequestProcessingMessage),
    Channels(ChannelMessage),
    EmbeddingProgress(EmbeddingProgressMessage),
    TaggingProgress(TaggingProgressMessage),
    PersonFollows(PersonFollowsMessage),
    PersonQueue(PersonQueueMessage),
    Blockers(BlockersMessage),
}

impl SseEvent {
    /// Returns the event name for SSE "event:" field
    pub fn event_name(&self) -> &'static str {
        match self {
            SseEvent::Library(_) => "library",
            SseEvent::LibraryStatus(_) => "library-status",
            SseEvent::Medias(_) => "medias",
            SseEvent::UploadProgress(_) => "upload_progress",
            SseEvent::ConvertProgress(_) => "convert_progress",
            SseEvent::Episodes(_) => "episodes",
            SseEvent::Series(_) => "series",
            SseEvent::Movies(_) => "movies",
            SseEvent::Books(_) => "books",
            SseEvent::People(_) => "people",
            SseEvent::Tags(_) => "tags",
            SseEvent::Backups(_) => "backups",
            SseEvent::BackupsFiles(_) => "backups-files",
            SseEvent::Restores(_) => "restores",
            SseEvent::MediaProgress(_) => "media_progress",
            SseEvent::MediaRating(_) => "media_rating",
            SseEvent::Watched(_) => "watched",
            SseEvent::Unwatched(_) => "unwatched",
            SseEvent::ViewProgress(_) => "view_progress",
            SseEvent::RequestProcessing(_) => "request_processing",
            SseEvent::Channels(_) => "channels",
            SseEvent::EmbeddingProgress(_) => "embedding_progress",
            SseEvent::TaggingProgress(_) => "tagging_progress",
            SseEvent::PersonFollows(_) => "person_follows",
            SseEvent::PersonQueue(_) => "person_queue",
            SseEvent::Blockers(_) => "blockers",
        }
    }

    /// Returns the library ID if the event is library-scoped
    pub fn library_id(&self) -> Option<&str> {
        match self {
            SseEvent::Library(m) => Some(&m.library.id),
            SseEvent::LibraryStatus(m) => Some(&m.library),
            SseEvent::Medias(m) => Some(&m.library),
            SseEvent::UploadProgress(m) => Some(&m.library),
            SseEvent::ConvertProgress(m) => Some(&m.library),
            SseEvent::Episodes(m) => Some(&m.library),
            SseEvent::Series(m) => Some(&m.library),
            SseEvent::Movies(m) => Some(&m.library),
            SseEvent::Books(m) => Some(&m.library),
            SseEvent::People(m) => Some(&m.library),
            SseEvent::Tags(m) => Some(&m.library),
            SseEvent::Backups(m) => m.backup.backup.library.as_deref(),
            SseEvent::BackupsFiles(m) => m.library.as_deref(),
            SseEvent::Restores(m) => m.library.as_deref(),
            SseEvent::MediaProgress(m) => Some(&m.library),
            SseEvent::MediaRating(m) => Some(&m.library),
            SseEvent::Watched(_) => None,
            SseEvent::Unwatched(_) => None,
            SseEvent::ViewProgress(_) => None,
            SseEvent::RequestProcessing(m) => Some(&m.library),
            SseEvent::Channels(m) => Some(&m.library),
            SseEvent::EmbeddingProgress(m) => Some(&m.library),
            SseEvent::TaggingProgress(m) => Some(&m.library),
            SseEvent::PersonFollows(m) => Some(&m.library),
            SseEvent::PersonQueue(m) => Some(&m.library),
            SseEvent::Blockers(_) => None,
        }
    }

    /// Checks if this event should be sent to the given user
    pub fn should_send_to(&self, user: &ConnectedUser) -> bool {
        use crate::model::users::UserRole;

        match self {
            // Admin-only events
            SseEvent::LibraryStatus(m) => user
                .check_library_role(&m.library, LibraryRole::Admin)
                .is_ok(),
            SseEvent::BackupsFiles(_) | SseEvent::Restores(_) => {
                user.check_role(&UserRole::Admin).is_ok()
            }
            // Admins only, as the blockers' routes (a share token is never one).
            SseEvent::Blockers(_) => user.is_admin(),

            // Backup events: library admin or server admin
            SseEvent::Backups(m) => {
                if let Some(library) = &m.backup.backup.library {
                    user.check_library_role(library, LibraryRole::Admin).is_ok()
                } else {
                    user.check_role(&UserRole::Admin).is_ok()
                }
            }

            // User-specific events: only send to the user whose progress this is
            SseEvent::MediaProgress(m) => user
                .user_id()
                .map(|uid| uid == m.progress.user_ref)
                .unwrap_or(false),

            // User-specific events: only send to the user whose rating this is
            SseEvent::MediaRating(m) => user
                .user_id()
                .map(|uid| uid == m.rating.user_ref)
                .unwrap_or(false),

            // User-specific events: only send to the user who marked content as watched
            SseEvent::Watched(w) => user
                .user_id()
                .ok()
                .zip(w.user_ref.as_ref())
                .map(|(uid, wr)| uid == *wr)
                .unwrap_or(false),

            // User-specific events: only send to the user who unmarked content as watched
            SseEvent::Unwatched(w) => user
                .user_id()
                .ok()
                .zip(w.user_ref.as_ref())
                .map(|(uid, wr)| uid == *wr)
                .unwrap_or(false),

            // User-specific events: only send to the user whose resume position this is
            SseEvent::ViewProgress(p) => {
                user.user_id().map(|uid| uid == p.user_ref).unwrap_or(false)
            }

            // Whole-library activity: read access, but not for a token scoped to a
            // single file (the role check refuses it too).
            SseEvent::EmbeddingProgress(EmbeddingProgressMessage { library, .. })
            | SseEvent::TaggingProgress(TaggingProgressMessage { library, .. }) => {
                check_library_wide_access(user).is_ok()
                    && user.check_library_role(library, LibraryRole::Read).is_ok()
            }

            // Library-scoped events (read access required)
            _ => {
                if let Some(lib_id) = self.library_id() {
                    user.check_library_role(lib_id, LibraryRole::Read).is_ok()
                } else {
                    false
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SseQueryParams {
    /// Optional: filter to specific libraries (comma-separated)
    pub libraries: Option<String>,
}

pub fn routes(mc: ModelController) -> Router {
    Router::new().route("/", get(handler_sse)).with_state(mc)
}

async fn handler_sse(
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(params): Query<SseQueryParams>,
) -> Result<Response> {
    // Parse library filter if provided
    let library_filter: Option<Vec<String>> = params
        .libraries
        .map(|s| s.split(',').map(|l| l.trim().to_string()).collect());

    // Subscribe before reading the snapshot so updates that happen while the
    // snapshot is being built remain queued behind it.
    let mut rx = mc.sse_tx.subscribe();
    let is_server_admin = user.check_role(&UserRole::Admin).is_ok();
    let mut initial_backup_events = if is_server_admin {
        backup_snapshot_events(mc.get_backups_with_status(&user).await?)
    } else {
        Vec::new()
    };
    let mut queued_events = Vec::new();
    let queued_event_count = rx.len();
    for _ in 0..queued_event_count {
        match rx.try_recv() {
            Ok(event) if is_server_admin => {
                if let Some(event) =
                    coalesce_backup_snapshot_event(&mut initial_backup_events, event)
                {
                    queued_events.push(event);
                }
            }
            Ok(event) => queued_events.push(event),
            Err(broadcast::error::TryRecvError::Empty) => break,
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(broadcast::error::TryRecvError::Closed) => break,
        }
    }

    let sign_ins = mc.library_sign_ins.clone();
    let restores = mc.restores.clone();
    // Create stream that filters events for this user
    let stream = async_stream::stream! {
        for event in initial_backup_events {
            if event_matches_subscription(&event, &user, library_filter.as_deref()) {
                if let Some(data) = event_data_for_user(&event, &user, &sign_ins, &restores) {
                    yield Ok::<Event, Infallible>(Event::default()
                        .event(event.event_name())
                        .data(data));
                }
            }
        }

        for event in queued_events {
            if event_matches_subscription(&event, &user, library_filter.as_deref()) {
                if let Some(data) = event_data_for_user(&event, &user, &sign_ins, &restores) {
                    yield Ok::<Event, Infallible>(Event::default()
                        .event(event.event_name())
                        .data(data));
                }
            }
        }

        loop {
            match rx.recv().await {
                Ok(event) => {
                    if !event_matches_subscription(&event, &user, library_filter.as_deref()) {
                        continue;
                    }

                    // Serialize and send event
                    if let Some(data) = event_data_for_user(&event, &user, &sign_ins, &restores) {
                        yield Ok::<Event, Infallible>(Event::default()
                            .event(event.event_name())
                            .data(data));
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Client fell behind, skip missed events
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    // Channel closed, end stream
                    break;
                }
            }
        }
    };

    // Use a real SSE event rather than a comment. Some mobile/proxy stacks
    // buffer or discard comment-only chunks, which makes the client activity
    // watchdog tear down a healthy connection every 90 seconds.
    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(30))
                .event(Event::default().event("heartbeat").data("{}")),
        )
        .into_response();
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    response.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(response)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum LibraryEventForSocket {
    Library(LibrarySocketMessage),
}

/// The event as `user` sees it. A library is sent with its plugins to sign in again,
/// as they are when the event is sent. Only an admin of the server sees the password of a
/// backup, as on `/backups`.
fn event_data_for_user(
    event: &SseEvent,
    user: &ConnectedUser,
    sign_ins: &LibrarySignIns,
    restores: &Restores,
) -> Option<String> {
    match event {
        SseEvent::Library(message) => message.for_socket(user).and_then(|mut message| {
            message.library.sign_in = sign_ins.of(&message.library.id);
            message.library.to_restore = restores.is_waiting(&message.library.id);
            serde_json::to_string(&LibraryEventForSocket::Library(message)).ok()
        }),
        SseEvent::Backups(message) if user.check_role(&UserRole::Admin).is_err() => {
            let mut message = message.clone();
            message.backup.backup.password = None;
            serde_json::to_string(&SseEvent::Backups(message)).ok()
        }
        _ => serde_json::to_string(event).ok(),
    }
}

fn backup_snapshot_events(backups: Vec<BackupWithStatus>) -> Vec<SseEvent> {
    backups
        .into_iter()
        .map(|backup| {
            SseEvent::Backups(BackupMessage {
                action: crate::domain::ElementAction::Updated,
                backup,
            })
        })
        .collect()
}

fn coalesce_backup_snapshot_event(
    snapshot: &mut Vec<SseEvent>,
    event: SseEvent,
) -> Option<SseEvent> {
    let SseEvent::Backups(message) = event else {
        return Some(event);
    };

    let backup_id = &message.backup.backup.id;
    if let Some(existing) = snapshot.iter_mut().find(|event| {
        matches!(event, SseEvent::Backups(existing) if existing.backup.backup.id == *backup_id)
    }) {
        *existing = SseEvent::Backups(message);
    } else {
        snapshot.push(SseEvent::Backups(message));
    }

    None
}

fn event_matches_subscription(
    event: &SseEvent,
    user: &ConnectedUser,
    library_filter: Option<&[String]>,
) -> bool {
    if !event.should_send_to(user) {
        return false;
    }

    if let (Some(filter), Some(library_id)) = (library_filter, event.library_id()) {
        return filter.iter().any(|filtered| filtered == library_id);
    }

    true
}

#[cfg(test)]
mod tests {
    use super::{
        LibrarySignIns, SseEvent, backup_snapshot_events, coalesce_backup_snapshot_event,
        event_data_for_user,
    };
    use crate::domain::backup::BackupProcessStatusExt;
    use crate::domain::library::{LibraryRole, LibraryType};
    use crate::domain::{
        ElementAction,
        backup::{Backup, BackupMessage, BackupProcessStatus, BackupStatus, BackupWithStatus},
        book::{Book, BookWithAction, BooksMessage},
        library::{LibraryMessage, ServerLibrary},
        view_progress::ViewProgress,
        watched::{Unwatched, Watched},
    };
    use crate::model::embeddings::{EmbeddingPassState, EmbeddingProgressMessage};
    use crate::model::users::{ConnectedUser, ServerUser, ServerUserLibrariesRights, UserRole};
    use crate::tools::auth::{ClaimsLocal, ClaimsLocalType};
    use rs_plugin_common_interfaces::MediaType;

    fn connected_user(id: &str) -> ConnectedUser {
        ConnectedUser::Server(ServerUser {
            id: id.to_string(),
            name: id.to_string(),
            role: UserRole::Read,
            ..Default::default()
        })
    }

    #[test]
    fn books_sse_event_name_library_and_serialization() {
        let event = SseEvent::Books(BooksMessage {
            library: "lib-books".to_string(),
            books: vec![BookWithAction {
                action: ElementAction::Added,
                book: rs_plugin_common_interfaces::domain::ItemWithRelations {
                    item: Book {
                        id: "book-1".to_string(),
                        name: "Book 1".to_string(),
                        ..Default::default()
                    },
                    relations: None,
                },
            }],
        });
        assert_eq!(event.event_name(), "books");
        assert_eq!(event.library_id(), Some("lib-books"));
        let serialized = serde_json::to_string(&event).unwrap();
        assert!(serialized.contains("\"books\""));
        assert!(serialized.contains("\"library\":\"lib-books\""));
    }

    #[test]
    fn library_sse_events_do_not_expose_passwords() {
        let event = SseEvent::Library(LibraryMessage {
            action: ElementAction::Updated,
            library: ServerLibrary {
                id: "library-1".to_string(),
                password: Some("do-not-serialize".to_string()),
                ..Default::default()
            },
        });

        let serialized = event_data_for_user(
            &event,
            &ConnectedUser::ServerAdmin,
            &LibrarySignIns::default(),
            &crate::model::restore::Restores::default(),
        )
        .unwrap();
        let json: serde_json::Value = serde_json::from_str(&serialized).unwrap();

        assert_eq!(json["library"]["library"]["passwordProtected"], true);
        assert!(json["library"]["library"].get("password").is_none());
        assert!(!serialized.contains("do-not-serialize"));
    }

    #[test]
    fn book_watched_events_are_serialized_and_user_scoped() {
        let owner = connected_user("user-a");
        let other = connected_user("user-b");
        let event = SseEvent::Watched(Watched {
            kind: MediaType::Book,
            id: "book:isbn13/9783161484100".to_string(),
            user_ref: Some("user-a".to_string()),
            date: 1_725_000_000_123,
            modified: 1_725_000_000_456,
        });

        assert_eq!(event.event_name(), "watched");
        assert!(event.should_send_to(&owner));
        assert!(!event.should_send_to(&other));
        let serialized = serde_json::to_value(&event).unwrap();
        assert_eq!(serialized["watched"]["type"], "book");
        assert_eq!(serialized["watched"]["id"], "book:isbn13/9783161484100");
    }

    #[test]
    fn book_unwatched_events_include_aliases_and_remain_user_scoped() {
        let owner = connected_user("user-a");
        let other = connected_user("user-b");
        let event = SseEvent::Unwatched(Unwatched {
            kind: MediaType::Book,
            ids: vec![
                "book:isbn13/9783161484100".to_string(),
                "oleid:OL123M".to_string(),
            ],
            user_ref: Some("user-a".to_string()),
            modified: 1_725_000_000_456,
        });

        assert_eq!(event.event_name(), "unwatched");
        assert!(event.should_send_to(&owner));
        assert!(!event.should_send_to(&other));
        let serialized = serde_json::to_value(&event).unwrap();
        assert_eq!(serialized["unwatched"]["type"], "book");
        assert_eq!(serialized["unwatched"]["ids"][1], "oleid:OL123M");
    }

    #[test]
    fn view_progress_events_are_serialized_and_user_scoped() {
        let owner = connected_user("user-a");
        let other = connected_user("user-b");
        let event = SseEvent::ViewProgress(ViewProgress {
            kind: MediaType::Movie,
            id: "movie:imdb/tt0111161".to_string(),
            user_ref: "user-a".to_string(),
            progress: 1_200_000,
            parent: None,
            modified: 1_725_000_000_456,
        });

        assert_eq!(event.event_name(), "view_progress");
        assert!(event.should_send_to(&owner));
        assert!(!event.should_send_to(&other));
        let serialized = serde_json::to_value(&event).unwrap();
        assert_eq!(serialized["viewProgress"]["type"], "movie");
        assert_eq!(serialized["viewProgress"]["id"], "movie:imdb/tt0111161");
        assert_eq!(serialized["viewProgress"]["progress"], 1_200_000);
        assert_eq!(serialized["viewProgress"]["modified"], 1_725_000_000_456u64);
    }

    #[test]
    fn backup_snapshot_includes_idle_state_after_server_restart() {
        let backup = Backup {
            id: "backup-1".to_string(),
            name: "Server backup".to_string(),
            source: "PluginProvider".to_string(),
            plugin: Some("pcloud".to_string()),
            credentials: Some("credential-1".to_string()),
            library: None,
            path: "/Backups/server".to_string(),
            schedule: None,
            filter: None,
            last: None,
            password: None,
            size: 0,
            max_versions: 1,
            max_database_versions: 3,
        };

        let events = backup_snapshot_events(vec![BackupWithStatus {
            backup,
            status: None,
        }]);

        assert_eq!(events.len(), 1);
        let SseEvent::Backups(message) = &events[0] else {
            panic!("expected a backup snapshot event");
        };
        assert_eq!(message.backup.backup.id, "backup-1");
        assert!(message.backup.status.is_none());
        assert!(matches!(message.action, ElementAction::Updated));
    }

    /// An admin of its library follows a backup, without what opens its files.
    #[test]
    fn only_an_admin_of_the_server_sees_the_password_of_a_backup() {
        let backup = serde_json::from_value(serde_json::json!({
            "id": "backup-1", "name": "Backup", "source": "PathProvider", "path": "/b",
            "library": "library-1", "password": "the password", "size": 0,
            "maxVersions": 1, "maxDatabaseVersions": 1,
        }))
        .unwrap();
        let event = backup_snapshot_events(vec![BackupWithStatus {
            backup,
            status: None,
        }])
        .remove(0);
        let library_admin = ConnectedUser::Server(ServerUser {
            id: "user".to_string(),
            role: UserRole::Read,
            libraries: vec![ServerUserLibrariesRights {
                id: "library-1".to_string(),
                name: "Library".to_string(),
                kind: LibraryType::Photos,
                roles: vec![LibraryRole::Admin],
                limits: Default::default(),
            }],
            ..Default::default()
        });
        assert!(event.should_send_to(&library_admin));
        let data = |user| {
            event_data_for_user(
                &event,
                user,
                &LibrarySignIns::default(),
                &crate::model::restore::Restores::default(),
            )
            .unwrap()
        };
        assert!(!data(&library_admin).contains("the password"));
        assert!(data(&library_admin).contains("backup-1"));
        assert!(data(&ConnectedUser::ServerAdmin).contains("the password"));
    }

    #[test]
    fn queued_backup_updates_replace_older_snapshot_state() {
        let backup = Backup {
            id: "backup-1".to_string(),
            name: "Server backup".to_string(),
            source: "PluginProvider".to_string(),
            plugin: Some("pcloud".to_string()),
            credentials: Some("credential-1".to_string()),
            library: None,
            path: "/Backups/server".to_string(),
            schedule: None,
            filter: None,
            last: None,
            password: None,
            size: 0,
            max_versions: 1,
            max_database_versions: 3,
        };
        let mut snapshot = backup_snapshot_events(vec![BackupWithStatus {
            backup: backup.clone(),
            status: Some(BackupProcessStatus::new_from_backup(&backup, 2, 1, 100, 50)),
        }]);
        let latest_status = BackupProcessStatus::new_from_backup_done(&backup);
        let queued = SseEvent::Backups(BackupMessage {
            action: ElementAction::Updated,
            backup: BackupWithStatus {
                backup,
                status: Some(latest_status),
            },
        });

        assert!(coalesce_backup_snapshot_event(&mut snapshot, queued).is_none());
        assert_eq!(snapshot.len(), 1);
        let SseEvent::Backups(message) = &snapshot[0] else {
            panic!("expected a backup snapshot event");
        };
        assert!(matches!(
            message.backup.status.as_ref().map(|status| &status.status),
            Some(BackupStatus::Done)
        ));
    }

    #[test]
    fn embedding_progress_events_are_serialized_and_library_scoped() {
        let reader_of = |library: &str| {
            ConnectedUser::Server(ServerUser {
                id: "reader".to_string(),
                name: "reader".to_string(),
                role: UserRole::Read,
                libraries: vec![ServerUserLibrariesRights {
                    id: library.to_string(),
                    name: library.to_string(),
                    kind: LibraryType::Photos,
                    roles: vec![LibraryRole::Read],
                    limits: Default::default(),
                }],
                ..Default::default()
            })
        };
        let event = SseEvent::EmbeddingProgress(EmbeddingProgressMessage {
            library: "lib-photos".to_string(),
            state: EmbeddingPassState::Running,
            embedder: "embeddinggemma-2/q4/t140".to_string(),
            processed: 12,
            embedded: 11,
            total: 5400,
        });

        assert_eq!(event.event_name(), "embedding_progress");
        assert_eq!(event.library_id(), Some("lib-photos"));
        assert!(event.should_send_to(&reader_of("lib-photos")));
        assert!(!event.should_send_to(&reader_of("lib-other")));
        assert!(!event.should_send_to(&ConnectedUser::Anonymous));
        // A share token for one file of the library does not see library-wide
        // activity; a local admin credential does.
        let share = |kind| {
            ConnectedUser::Share(ClaimsLocal {
                cr: "test".to_string(),
                kind,
                exp: ClaimsLocal::generate_seconds(60),
            })
        };
        assert!(!event.should_send_to(&share(ClaimsLocalType::File(
            "lib-photos".to_string(),
            "media-1".to_string()
        ))));
        assert!(event.should_send_to(&share(ClaimsLocalType::Admin)));
        let serialized = serde_json::to_value(&event).unwrap();
        assert_eq!(
            serialized,
            serde_json::json!({ "embeddingProgress": {
                "library": "lib-photos",
                "state": "running",
                "embedder": "embeddinggemma-2/q4/t140",
                "processed": 12,
                "embedded": 11,
                "total": 5400
            }})
        );
    }
}
