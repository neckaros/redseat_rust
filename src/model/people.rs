use crate::domain::deleted::RsDeletedExt;
pub use crate::domain::people::{
    DetectedFaceResult, PeopleQuery, PersonForAdd, PersonForUpdate, PersonForUpdateExt,
};
use std::{
    collections::HashMap,
    io::Cursor,
    sync::{Arc, Mutex},
};

use async_recursion::async_recursion;
use lazy_static::lazy_static;
use nanoid::nanoid;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum_macros::EnumString;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::{
    domain::{
        ElementAction,
        deleted::RsDeleted,
        library::LibraryRole,
        media::{FileType, Media, MediaWithAction, MediasMessage},
        people::{
            FaceBBox, FaceEmbedding, PeopleMessage, Person, PersonType, PersonWithAction,
            UnassignedFace,
        },
        tag::Tag,
    },
    error::{RsError, RsResult},
    model::medias::{MediaFileQuery, VideoProcessingImage},
    plugins::sources::{AsyncReadPinBox, FileStreamResult, Source, error::SourcesError},
    tools::{
        image_tools::{ImageSize, convert_image_reader},
        log::{LogServiceType, log_error, log_info},
        recognition::{BBox, DetectedFace, FaceRecognitionService},
        video_tools::VideoTime,
    },
};
use rs_plugin_common_interfaces::{
    ExternalImage, Gender, ImageType,
    domain::{other_ids::OtherIds, rs_ids::RsIds},
    lookup::{
        RsLookupMetadataResult, RsLookupMetadataResults, RsLookupMovie, RsLookupPerson,
        RsLookupQuery,
    },
    url::RsLink,
};
use tokio_util::io::StreamReader;

use super::{
    ModelController,
    embeddings::check_library_wide_access,
    entity_images::EntityImageConfig,
    error::{Error, Result},
    users::ConnectedUser,
};
use crate::routes::sse::SseEvent;

/// How many medias an update event of [`ModelController::send_media_update_events`]
/// tells of at most.
const MEDIAS_AN_EVENT: usize = 100;

// Default face recognition threshold when library doesn't specify one
pub const DEFAULT_FACE_THRESHOLD: f32 = 0.4;

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct PersonForInsert {
    pub id: String,
    pub person: PersonForAdd,
}

lazy_static! {
    static ref FACE_RECOGNITION_SERVICE: Mutex<Option<Arc<FaceRecognitionService>>> =
        Mutex::new(None);
}

// Temporary structure to hold face data before deduplication
#[derive(Clone)]
struct CollectedFace {
    face: DetectedFace,
    video_s: Option<f32>,
    video_percent: Option<u32>,
    bbox: FaceBBox,
}

#[derive(Serialize)]
pub struct ClusteringResult {
    pub clusters_created: usize,
}

impl ModelController {
    pub async fn get_face_recognition_service(&self) -> RsResult<Arc<FaceRecognitionService>> {
        {
            let guard = FACE_RECOGNITION_SERVICE.lock().unwrap();
            if let Some(service) = &*guard {
                return Ok(service.clone());
            }
        }

        let service =
            FaceRecognitionService::new_async("models", !crate::server::faces_on_cpu()).await?;

        let mut guard = FACE_RECOGNITION_SERVICE.lock().unwrap();
        if let Some(existing) = &*guard {
            return Ok(existing.clone());
        }

        let service = Arc::new(service);
        *guard = Some(service.clone());
        Ok(service)
    }

    /// Get the face recognition threshold for a library.
    /// Returns library.settings.face_threshold if set, otherwise DEFAULT_FACE_THRESHOLD.
    async fn get_face_threshold(&self, library_id: &str) -> RsResult<f32> {
        let library = self
            .get_internal_library(library_id)
            .await?
            .ok_or_else(|| RsError::Error(format!("Library not found: {}", library_id)))?;

        Ok(library
            .settings
            .face_threshold
            .unwrap_or(DEFAULT_FACE_THRESHOLD))
    }

    pub async fn get_people(
        &self,
        library_id: &str,
        query: PeopleQuery,
        requesting_user: &ConnectedUser,
    ) -> Result<Vec<Person>> {
        if let Ok(key) = requesting_user.check_upload_key(library_id) {
            if !key.people {
                return Err(Error::ShareTokenInsufficient);
            }
        } else {
            requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        }
        let store = self.store.get_library_store_optional(library_id).ok_or(
            Error::LibraryStoreNotFoundFor(library_id.to_string(), "get_people".to_string()),
        )?;
        let people = store.get_people(query).await?;
        Ok(people)
    }

    pub async fn get_person(
        &self,
        library_id: &str,
        tag_id: String,
        requesting_user: &ConnectedUser,
    ) -> Result<Option<Person>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store_optional(library_id).ok_or(
            Error::LibraryStoreNotFoundFor(library_id.to_string(), "get_person".to_string()),
        )?;

        if RsIds::is_id(&tag_id) {
            let ids: RsIds = tag_id.clone().try_into().map_err(|_| {
                SourcesError::UnableToFindPerson(
                    library_id.to_string(),
                    tag_id.clone(),
                    "get_person".to_string(),
                )
            })?;
            if let Some(person) = store.get_person_by_external_id(ids.clone()).await? {
                Ok(Some(person))
            } else {
                self.lookup_person_metadata(library_id, ids, requesting_user)
                    .await
                    .map_err(|e| Error::ServiceError(format!("{:?}", e), None))
            }
        } else {
            let tag = store.get_person(&tag_id).await?;
            Ok(tag)
        }
    }

    /// A person saved in the library, by its id or an external id; unlike
    /// `get_person`, never one only known to metadata plugins.
    pub async fn get_saved_person(
        &self,
        library_id: &str,
        person_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<Option<Person>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store_optional(library_id).ok_or(
            Error::LibraryStoreNotFoundFor(library_id.to_string(), "get_saved_person".to_string()),
        )?;
        if RsIds::is_id(person_id) {
            match RsIds::try_from(person_id.to_string()) {
                Ok(ids) => Ok(store.get_person_by_external_id(ids).await?),
                Err(_) => Ok(None),
            }
        } else {
            Ok(store.get_person(person_id).await?)
        }
    }

    pub async fn update_person(
        &self,
        library_id: &str,
        tag_id: String,
        mut update: PersonForUpdate,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Person> {
        // A share link to one file never changes the library's people.
        check_library_wide_access(requesting_user)?;
        if let Ok(key) = requesting_user.check_upload_key(library_id) {
            if !key.people {
                return Err(Error::ShareTokenInsufficient.into());
            }
            // Upload keys can only add alts and links, nothing else
            update = PersonForUpdate {
                add_alts: update.add_alts,
                add_social_url: update.add_social_url,
                add_socials: update.add_socials,
                ..Default::default()
            };
        } else {
            requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        }
        let store = self.store.get_library_store_optional(library_id).ok_or(
            Error::LibraryStoreNotFoundFor(library_id.to_string(), "update_person".to_string()),
        )?;
        if let Some(origin) = &update.add_social_url {
            let link = self.read_person_link(library_id, origin).await?;
            update.add_socials.get_or_insert_default().push(link);
        }
        let new_accounts = [&update.socials, &update.add_socials]
            .iter()
            .any(|links| links.as_ref().is_some_and(|links| !links.is_empty()));
        store.update_person(&tag_id, update).await?;
        let person = store
            .get_person(&tag_id)
            .await?
            .ok_or(SourcesError::UnableToFindPerson(
                library_id.to_string(),
                tag_id.to_string(),
                "update_person".to_string(),
            ))?;
        self.send_people(PeopleMessage {
            library: library_id.to_string(),
            people: vec![PersonWithAction {
                person: person.clone(),
                action: ElementAction::Updated,
            }],
        });
        // After the person's event: the medias of their accounts come after it.
        if new_accounts {
            self.link_account_medias(library_id, vec![tag_id.clone()]);
        }
        Ok(person)
    }

    pub fn send_people(&self, message: PeopleMessage) {
        self.broadcast_sse(SseEvent::People(message));
    }

    pub async fn add_pesron(
        &self,
        library_id: &str,
        mut new_person: PersonForAdd,
        requesting_user: &ConnectedUser,
    ) -> Result<Person> {
        // A share link to one file never changes the library's people.
        check_library_wide_access(requesting_user).map_err(|_| Error::ShareTokenInsufficient)?;
        if let Ok(key) = requesting_user.check_upload_key(library_id) {
            if !key.people {
                return Err(Error::ShareTokenInsufficient);
            }
            // As for an update: an upload key puts no tag on people.
            new_person.tags = None;
        } else {
            requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        }
        let store = self.store.get_library_store_optional(library_id).ok_or(
            Error::LibraryStoreNotFoundFor(library_id.to_string(), "add_pesron".to_string()),
        )?;
        let backup = PersonForInsert {
            id: nanoid!(),
            person: new_person,
        };
        let new_accounts = (backup.person.socials.as_ref()).is_some_and(|links| !links.is_empty());
        store.add_person(backup.clone()).await?;
        // From the store: an upload key adds people but reads none.
        let new_person =
            store
                .get_person(&backup.id)
                .await?
                .ok_or(SourcesError::UnableToFindPerson(
                    library_id.to_string(),
                    backup.id,
                    "add_pesron".to_string(),
                ))?;
        self.send_people(PeopleMessage {
            library: library_id.to_string(),
            people: vec![PersonWithAction {
                person: new_person.clone(),
                action: ElementAction::Added,
            }],
        });
        // After the person's event: the medias of their accounts come after it.
        if new_accounts {
            self.link_account_medias(library_id, vec![new_person.id.clone()]);
        }
        Ok(new_person)
    }

    /// In the background: tags the medias posted by an account of these people with
    /// them, those they are not tagged with yet, and tells of the medias changed.
    pub(crate) fn link_account_medias(&self, library_id: &str, people: Vec<String>) {
        let (mc, library_id) = (self.clone(), library_id.to_string());
        tokio::spawn(async move {
            // Links encrypted by the clients name no account the server can read.
            if let Ok(Some(library)) = mc.store.get_library(&library_id).await {
                if library.crypt == Some(true) {
                    return;
                }
            }
            let tagged = match mc.store.get_library_store(&library_id) {
                Ok(store) => (store.link_account_medias(Some(people)).await)
                    .map_err(|error| format!("{error:#}")),
                Err(error) => Err(format!("{error:#}")),
            };
            match tagged {
                Ok(tagged) => {
                    mc.send_media_update_events(&library_id, &tagged, &ConnectedUser::ServerAdmin)
                        .await
                }
                Err(error) => log_error(
                    LogServiceType::Other,
                    format!("Tagging the medias of people's accounts failed: {error}"),
                ),
            }
        });
    }

    /// Once after the upgrade to library version 69, when gallery-dl's sites are loaded
    /// (accounts written as their profile link need them): tags the medias of the
    /// accounts people already have, and tells of the medias changed.
    pub(crate) async fn link_pending_account_medias(&self, library_id: &str) -> RsResult<()> {
        if crate::tools::gallery_dl::sites::sites().is_none() {
            return Ok(());
        }
        let store = self.store.get_library_store(library_id)?;
        let Some(tagged) = store.link_pending_account_medias().await? else {
            return Ok(());
        };
        log_info(
            LogServiceType::Other,
            format!(
                "{} medias tagged with the people of their account",
                tagged.len()
            ),
        );
        self.send_media_update_events(library_id, &tagged, &ConnectedUser::ServerAdmin)
            .await;
        Ok(())
    }

    pub async fn remove_person(
        &self,
        library_id: &str,
        tag_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Person> {
        // A share link to one file never changes the library's people.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let store = self.store.get_library_store_optional(library_id).ok_or(
            Error::LibraryStoreNotFoundFor(library_id.to_string(), "remove_person".to_string()),
        )?;
        let existing = store
            .get_person(tag_id)
            .await?
            .ok_or(SourcesError::UnableToFindPerson(
                library_id.to_string(),
                tag_id.to_string(),
                "remove_person".to_string(),
            ))?;

        let follows = store.get_person_follows(Some(tag_id.to_string())).await?;
        let queued = store.get_person_queue(Some(tag_id.to_string())).await?;
        store.remove_person(tag_id.to_string()).await?;
        for stored in follows {
            self.send_person_follow(library_id, ElementAction::Deleted, stored.follow, vec![]);
        }
        self.send_person_queue(library_id, ElementAction::Deleted, queued);
        self.add_deleted(
            library_id,
            RsDeleted::person(tag_id.to_owned()),
            requesting_user,
        )
        .await?;
        self.send_people(PeopleMessage {
            library: library_id.to_string(),
            people: vec![PersonWithAction {
                person: existing.clone(),
                action: ElementAction::Deleted,
            }],
        });
        Ok(existing)
    }

    pub async fn person_image_old(
        &self,
        library_id: &str,
        person_id: &str,
        kind: Option<ImageType>,
        size: Option<ImageSize>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
        self.library_image(
            library_id,
            ".portraits",
            person_id,
            kind,
            size,
            requesting_user,
        )
        .await
    }

    #[async_recursion]
    pub async fn person_image(
        &self,
        library_id: &str,
        person_id: &str,
        kind: Option<ImageType>,
        size: Option<ImageSize>,
        requesting_user: &ConnectedUser,
    ) -> crate::Result<FileStreamResult<AsyncReadPinBox>> {
        let kind = portrait_kind(&kind);
        let target_kind = kind.clone().unwrap_or(ImageType::Poster);
        let config = EntityImageConfig {
            folder: ".portraits",
            cache_prefix: "person",
        };
        if RsIds::is_id(person_id) {
            let person_ids: RsIds = person_id.to_string().try_into()?;
            let store = self.store.get_library_store_optional(library_id).ok_or(
                SourcesError::UnableToFindPerson(
                    library_id.to_string(),
                    person_id.to_string(),
                    "person_image".to_string(),
                ),
            )?;
            let existing_person = store.get_person_by_external_id(person_ids.clone()).await?;
            if let Some(existing_person) = existing_person {
                let image = self
                    .person_image(library_id, &existing_person.id, kind, size, requesting_user)
                    .await?;
                Ok(image)
            } else {
                let raw_lookup_query = RsLookupQuery::Person(RsLookupPerson {
                    name: Some(String::new()),
                    ids: Some(person_ids.clone()),
                    socials: None,
                    page_key: None,
                });
                let raw_result = self
                    .serve_cached_entity_image(
                        library_id,
                        person_id,
                        raw_lookup_query,
                        &target_kind,
                        &config,
                        requesting_user,
                    )
                    .await;
                if raw_result.is_ok() {
                    return raw_result;
                }

                let resolved_person = self
                    .get_person(library_id, person_id.to_string(), requesting_user)
                    .await?;
                let Some(person) = resolved_person else {
                    return raw_result;
                };

                if person.id != person_id && !RsIds::is_id(&person.id) {
                    return self
                        .person_image(library_id, &person.id, kind, size, requesting_user)
                        .await;
                }

                let lookup_query = RsLookupQuery::Person(RsLookupPerson {
                    name: Some(person.name.clone()),
                    ids: Some(person.into()),
                    socials: None,
                    page_key: None,
                });
                self.serve_cached_entity_image(
                    library_id,
                    person_id,
                    lookup_query,
                    &target_kind,
                    &config,
                    requesting_user,
                )
                .await
            }
        } else {
            let kind = self
                .portrait_slot(library_id, person_id, kind, requesting_user)
                .await?;
            if !self
                .has_library_image(
                    library_id,
                    ".portraits",
                    person_id,
                    kind.clone(),
                    requesting_user,
                )
                .await?
            {
                // Try to refresh from external source first
                let refresh_result = self
                    .refresh_person_image(library_id, person_id, &kind, requesting_user)
                    .await;
                match refresh_result {
                    Ok(_) => {
                        // External image refresh succeeded, image should now exist
                        log_info(
                            crate::tools::log::LogServiceType::Source,
                            format!(
                                "Successfully refreshed person image from external source: {} {:?}",
                                person_id,
                                kind.clone()
                            ),
                        );
                    }
                    Err(_) => {
                        // External image refresh failed, try face fallback
                        let store = self.store.get_library_store_optional(library_id).ok_or(
                            SourcesError::UnableToFindPerson(
                                library_id.to_string(),
                                person_id.to_string(),
                                "person_image".to_string(),
                            ),
                        )?;
                        if let Ok(Some(face)) = store.get_highest_confidence_face(person_id).await {
                            // Check that face has required fields
                            if let (Some(media_ref), Some(_bbox)) =
                                (face.media_ref.as_ref(), face.bbox.as_ref())
                            {
                                if !media_ref.is_empty() {
                                    // Extract face image and save as person image
                                    log_info(
                                        crate::tools::log::LogServiceType::Source,
                                        format!(
                                            "Updating person ({}) image from face: {}",
                                            person_id, face.id
                                        ),
                                    );
                                    match self
                                        .get_face_image(
                                            library_id,
                                            &face.id,
                                            &ConnectedUser::ServerAdmin,
                                        )
                                        .await
                                    {
                                        Ok(face_bytes) => {
                                            let reader = Cursor::new(face_bytes);
                                            match self
                                                .update_person_image(
                                                    library_id,
                                                    person_id,
                                                    &kind,
                                                    reader,
                                                    &ConnectedUser::ServerAdmin,
                                                )
                                                .await
                                            {
                                                Ok(_) => {
                                                    log_info(
                                                        crate::tools::log::LogServiceType::Source,
                                                        format!(
                                                            "Successfully saved face image as person image for: {}",
                                                            person_id
                                                        ),
                                                    );
                                                }
                                                Err(e) => {
                                                    log_info(
                                                        crate::tools::log::LogServiceType::Source,
                                                        format!(
                                                            "Failed to save face image as person image: {}",
                                                            e
                                                        ),
                                                    );
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            log_info(
                                                crate::tools::log::LogServiceType::Source,
                                                format!("Failed to get face image: {}", e),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let image = self
                .library_image(
                    library_id,
                    ".portraits",
                    person_id,
                    kind,
                    size,
                    requesting_user,
                )
                .await?;
            Ok(image)
        }
    }

    pub async fn update_person_image<T: AsyncRead>(
        &self,
        library_id: &str,
        person_id: &str,
        kind: &Option<ImageType>,
        reader: T,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Person> {
        let kind = &portrait_kind(kind);
        if RsIds::is_id(&person_id) {
            return Err(Error::InvalidIdForAction(
                "udpate person image".to_string(),
                person_id.to_string(),
            )
            .into());
        }
        self.update_library_image(
            library_id,
            ".portraits",
            person_id,
            kind,
            &None,
            reader,
            requesting_user,
        )
        .await?;
        if kind.is_none() {
            // The portrait an older server kept as a poster ([`portrait_kind`]) is
            // replaced too.
            self.remove_library_image_files(
                library_id,
                ".portraits",
                person_id,
                &Some(ImageType::Poster),
                &None,
            )
            .await?;
        }

        let store = self.store.get_library_store(library_id)?;
        store.update_person_portrait(person_id.to_string()).await?;
        let person = self
            .get_person(library_id, person_id.to_owned(), requesting_user)
            .await?
            .ok_or(Error::PersonNotFound(person_id.to_owned()))?;
        self.send_people(PeopleMessage {
            library: library_id.to_string(),
            people: vec![PersonWithAction {
                person: person.clone(),
                action: ElementAction::Updated,
            }],
        });
        Ok(person)
    }

    /// The slot a person's portrait is read from, for `kind` ([`portrait_kind`]): the
    /// one without a kind, or, while it is empty, the poster an older server kept.
    async fn portrait_slot(
        &self,
        library_id: &str,
        person_id: &str,
        kind: Option<ImageType>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<ImageType>> {
        if kind.is_some() {
            return Ok(kind);
        }
        let has = |kind| {
            self.has_library_image(library_id, ".portraits", person_id, kind, requesting_user)
        };
        if !has(None).await? && has(Some(ImageType::Poster)).await? {
            return Ok(Some(ImageType::Poster));
        }
        Ok(None)
    }

    pub async fn get_person_images(
        &self,
        query: RsLookupPerson,
        library_id: Option<String>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<ExternalImage>> {
        self.get_entity_images(RsLookupQuery::Person(query), library_id, requesting_user)
            .await
    }

    pub async fn search_person(
        &self,
        library_id: &str,
        query: RsLookupMovie,
        sources: Option<Vec<String>>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<(String, String, RsLookupMetadataResults)>> {
        let lookup_query = RsLookupQuery::Person(RsLookupPerson {
            name: query.name,
            ids: query.ids,
            socials: None,
            page_key: query.page_key,
        });
        self.search_entity(
            library_id,
            lookup_query,
            |r| matches!(r.metadata, RsLookupMetadataResult::Person(_)),
            None,
            sources,
            requesting_user,
        )
        .await
    }

    pub async fn search_person_stream(
        &self,
        library_id: &str,
        query: RsLookupMovie,
        sources: Option<Vec<String>>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<tokio::sync::mpsc::Receiver<(String, String, RsLookupMetadataResults)>> {
        let lookup_query = RsLookupQuery::Person(RsLookupPerson {
            name: query.name,
            ids: query.ids,
            socials: None,
            page_key: query.page_key,
        });
        self.search_entity_stream(
            library_id,
            lookup_query,
            |r| matches!(r.metadata, RsLookupMetadataResult::Person(_)),
            None,
            sources,
            requesting_user,
        )
        .await
    }

    pub async fn download_person_image(
        &self,
        query: RsLookupPerson,
        library_id: Option<String>,
        kind: &ImageType,
        requesting_user: &ConnectedUser,
    ) -> crate::Result<AsyncReadPinBox> {
        self.download_entity_image(
            RsLookupQuery::Person(query),
            library_id,
            kind,
            requesting_user,
        )
        .await
    }

    pub async fn get_person_image_url(
        &self,
        query: RsLookupPerson,
        library_id: Option<String>,
        kind: &ImageType,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<rs_plugin_common_interfaces::RsRequest>> {
        self.get_entity_image_url(
            RsLookupQuery::Person(query),
            library_id,
            kind,
            requesting_user,
        )
        .await
    }

    /// download and update image
    pub async fn refresh_person_image(
        &self,
        library_id: &str,
        person_id: &str,
        kind: &Option<ImageType>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        let person = self
            .get_person(library_id, person_id.to_string(), requesting_user)
            .await?
            .ok_or(RsError::NotFoundPerson(person_id.to_string()))?;
        let ids: RsIds = person.clone().into();
        let lookup_query = RsLookupPerson {
            name: Some(person.name.clone()),
            ids: Some(ids),
            socials: None,
            page_key: None,
        };
        let target_kind = kind.as_ref().unwrap_or(&ImageType::Poster);
        let reader = self
            .download_person_image(
                lookup_query,
                Some(library_id.to_string()),
                target_kind,
                requesting_user,
            )
            .await?;
        self.update_person_image(
            library_id,
            person_id,
            &kind.clone(),
            reader,
            &ConnectedUser::ServerAdmin,
        )
        .await?;
        Ok(())
    }

    pub async fn refresh_person(
        &self,
        library_id: &str,
        person_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Person> {
        // A share link to one file never changes the library's people.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let person = self
            .get_person(library_id, person_id.to_string(), requesting_user)
            .await?
            .ok_or(RsError::NotFoundPerson(person_id.to_string()))?;
        let ids: RsIds = person.clone().into();
        let new_person = self
            .lookup_person_metadata(library_id, ids, requesting_user)
            .await?
            .ok_or(RsError::NotFoundPerson(person_id.to_string()))?;
        let updates = PersonForUpdate::from_refresh(&person, new_person);

        let new_person = self
            .update_person(library_id, person_id.to_string(), updates, requesting_user)
            .await?;
        Ok(new_person)
    }

    // FACE RECOGNITION

    pub async fn process_media_faces(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
        service: Option<Arc<FaceRecognitionService>>,
    ) -> RsResult<Vec<DetectedFaceResult>> {
        self.process_media_faces_with_video_images(
            library_id,
            media_id,
            requesting_user,
            service,
            None,
        )
        .await
    }

    pub(super) async fn process_media_faces_with_video_images(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
        service: Option<Arc<FaceRecognitionService>>,
        video_images: Option<&[VideoProcessingImage]>,
    ) -> RsResult<Vec<DetectedFaceResult>> {
        let service = if let Some(s) = service {
            s
        } else {
            self.get_face_recognition_service().await?
        };

        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let store = self.store.get_library_store(library_id)?;

        let media = self
            .get_media(library_id, media_id.to_string(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media_id.to_string(),
                "process_media_faces".to_string(),
            ))?
            .item;

        // Process in a block to catch errors and update DB status
        let result: RsResult<Vec<DetectedFaceResult>> = async {
            let mut collected_faces = Vec::new();

            if media.kind == FileType::Video {
                let loaded_video_images = if video_images.is_none() {
                    Some(
                        self.video_processing_images(library_id, media_id, requesting_user)
                            .await?,
                    )
                } else {
                    None
                };
                let video_images = video_images
                    .or_else(|| loaded_video_images.as_deref())
                    .unwrap_or_default();

                for processing_image in video_images {
                    let mut cursor = Cursor::new(processing_image.buffer.as_slice());
                    if let Ok(response) =
                        crate::tools::image_tools::reader_to_image(&mut cursor).await
                    {
                        let faces = service
                            .detect_and_extract_faces_async(response.image)
                            .await?;
                        for face in faces {
                            let bbox = FaceBBox {
                                x1: face.bbox.x1,
                                y1: face.bbox.y1,
                                x2: face.bbox.x2,
                                y2: face.bbox.y2,
                                video_s: processing_image.video_s,
                                video_percent: None,
                            };
                            collected_faces.push(CollectedFace {
                                face,
                                video_s: processing_image.video_s,
                                video_percent: None,
                                bbox,
                            });
                        }
                    }
                }
            } else {
                // Photo processing
                let reader = self
                    .library_file(
                        library_id,
                        media_id,
                        None,
                        MediaFileQuery::default(),
                        requesting_user,
                    )
                    .await?;
                let mut reader = reader
                    .into_reader(
                        Some(library_id),
                        None,
                        None,
                        Some((self.clone(), requesting_user)),
                        None,
                    )
                    .await?;

                let image_result =
                    crate::tools::image_tools::reader_to_image(&mut reader.stream).await?;
                let faces = service
                    .detect_and_extract_faces_async(image_result.image)
                    .await?;
                for face in faces {
                    let bbox = FaceBBox {
                        x1: face.bbox.x1,
                        y1: face.bbox.y1,
                        x2: face.bbox.x2,
                        y2: face.bbox.y2,
                        video_s: None,
                        video_percent: None,
                    };
                    collected_faces.push(CollectedFace {
                        face,
                        video_s: None,
                        video_percent: None,
                        bbox,
                    });
                }
            }

            // Deduplicate similar faces (keep only highest confidence from each cluster)
            let threshold = self.get_face_threshold(library_id).await?;
            let deduplicated_faces = deduplicate_faces(collected_faces, threshold);

            // Process deduplicated faces
            let mut results = Vec::new();
            for collected_face in deduplicated_faces {
                // Try matching with threshold
                if let Some((person_id, sim)) = self
                    .match_face_to_person(library_id, &collected_face.face.embedding, threshold)
                    .await?
                {
                    // High confidence -> assign directly
                    let face_id = nanoid!();
                    store
                        .add_face_embedding(
                            face_id.clone(),
                            &person_id,
                            collected_face.face.embedding.clone(),
                            Some(media_id.to_string()),
                            Some(collected_face.bbox.clone()),
                            collected_face.face.confidence,
                            Some(collected_face.face.pose),
                            Some(sim),
                        )
                        .await?;
                    results.push(DetectedFaceResult {
                        face_id: Some(face_id),
                        confidence: collected_face.face.confidence,
                        bbox: collected_face.bbox.clone(),
                    });

                    // Notify person updated
                    if let Ok(Some(person)) = self
                        .get_person(library_id, person_id.clone(), requesting_user)
                        .await
                    {
                        self.send_people(PeopleMessage {
                            library: library_id.to_string(),
                            people: vec![PersonWithAction {
                                person: person.clone(),
                                action: ElementAction::Updated,
                            }],
                        });
                    }
                } else {
                    // No match -> stage for clustering
                    let face_id = nanoid!();
                    store
                        .add_unassigned_face(
                            face_id.clone(),
                            collected_face.face.embedding.clone(),
                            media_id.to_string(),
                            collected_face.bbox.clone(),
                            collected_face.face.confidence,
                            Some(collected_face.face.pose),
                        )
                        .await?;
                    results.push(DetectedFaceResult {
                        face_id: Some(face_id),
                        confidence: collected_face.face.confidence,
                        bbox: collected_face.bbox.clone(),
                    });
                }
            }

            // Notify media updated
            self.send_media_update_events(library_id, &[media_id.to_string()], requesting_user)
                .await;

            Ok(results)
        }
        .await;

        match result {
            Ok(res) => {
                store
                    .mark_media_face_processed(media_id.to_string())
                    .await?;
                Ok(res)
            }
            Err(e) => {
                let err_msg = format!("{:#}", e);
                crate::tools::log::log_error(
                    crate::tools::log::LogServiceType::Other,
                    format!("Error processing faces for media {}: {}", media_id, err_msg),
                );
                store
                    .mark_media_face_error(media_id.to_string(), err_msg)
                    .await?;
                Err(e)
            }
        }
    }

    pub async fn cluster_unassigned_faces(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<ClusteringResult> {
        // A share link to one file never changes the library's people.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let store = self.store.get_library_store(library_id)?;
        let unassigned = store.get_all_unassigned_faces(None, None).await?;

        if unassigned.len() < 3 {
            return Ok(ClusteringResult {
                clusters_created: 0,
            });
        }

        // Collect all face IDs before moving unassigned into closure
        let all_face_ids: Vec<String> = unassigned.iter().map(|f| f.id.clone()).collect();

        // Create lookup map from face_id to media_ref for threshold counting
        let face_to_media: std::collections::HashMap<String, String> = unassigned
            .iter()
            .map(|f| (f.id.clone(), f.media_ref.clone()))
            .collect();

        // Get threshold for this library
        let threshold = self.get_face_threshold(library_id).await?;
        let threshold_clone = threshold; // Clone for move into closure

        // Chinese Whispers clustering (CPU-bound)
        let clusters = tokio::task::spawn_blocking(move || {
            chinese_whispers_clustering(&unassigned, threshold_clone)
        })
        .await
        .map_err(|e| RsError::Error(format!("Clustering task failed: {}", e)))?;

        // Track all face IDs that were clustered (in clusters with 2+ faces)
        let mut all_clustered_face_ids = std::collections::HashSet::new();
        let mut created = 0;

        for (cluster_id, face_ids) in clusters {
            // Track all faces in this cluster
            for face_id in &face_ids {
                all_clustered_face_ids.insert(face_id.clone());
            }

            // Count unique media_refs instead of total faces
            let unique_media_count: usize = face_ids
                .iter()
                .filter_map(|face_id| face_to_media.get(face_id))
                .collect::<std::collections::HashSet<_>>()
                .len();

            if unique_media_count >= 10 {
                // First assign cluster_id to faces (required for promote_cluster_to_person to find them)
                store
                    .assign_cluster_to_faces(face_ids.clone(), cluster_id.clone())
                    .await?;

                // Then create person and promote
                let new_person = PersonForAdd {
                    name: format!("Unknown Person {}", nanoid!(5)),
                    generated: true,
                    ..Default::default()
                };
                let person = self
                    .add_pesron(library_id, new_person, &ConnectedUser::ServerAdmin)
                    .await?;
                store
                    .promote_cluster_to_person(cluster_id, person.id)
                    .await?;

                // Get unique media IDs from the faces in this cluster and send update events
                let cluster_media_ids: Vec<String> = face_ids
                    .iter()
                    .filter_map(|face_id| face_to_media.get(face_id))
                    .cloned()
                    .collect::<std::collections::HashSet<_>>()
                    .into_iter()
                    .collect();
                self.send_media_update_events(library_id, &cluster_media_ids, requesting_user)
                    .await;

                created += 1;
            } else if face_ids.len() >= 2 {
                // Cluster with 2+ faces but not enough unique media to create person - assign cluster_id
                store.assign_cluster_to_faces(face_ids, cluster_id).await?;
            }
        }

        // Mark singleton faces as processed (they were in clustering but didn't form clusters)
        let singleton_face_ids: Vec<String> = all_face_ids
            .iter()
            .filter(|id| !all_clustered_face_ids.contains(*id))
            .cloned()
            .collect();

        if !singleton_face_ids.is_empty() {
            crate::tools::log::log_info(
                crate::tools::log::LogServiceType::Other,
                format!(
                    "Marking {} singleton faces as processed",
                    singleton_face_ids.len()
                ),
            );
            store.mark_faces_as_processed(singleton_face_ids).await?;
        }

        Ok(ClusteringResult {
            clusters_created: created,
        })
    }

    pub async fn get_unassigned_faces(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<UnassignedFace>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let faces = store.get_unassigned_faces().await?;
        Ok(faces)
    }

    pub async fn get_all_unassigned_faces(
        &self,
        library_id: &str,
        limit: Option<usize>,
        created_before: Option<i64>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<UnassignedFace>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let faces = store
            .get_all_unassigned_faces(limit, created_before)
            .await?;
        Ok(faces)
    }

    pub async fn get_person_faces(
        &self,
        library_id: &str,
        person_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<FaceEmbedding>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let faces = store.get_person_embeddings(person_id).await?;
        Ok(faces)
    }

    pub async fn get_media_faces(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<FaceEmbedding>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let faces = store.get_media_embeddings(media_id).await?;
        Ok(faces)
    }

    pub async fn delete_face(
        &self,
        library_id: &str,
        face_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        // A share link to one file never changes the library's people.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let store = self.store.get_library_store(library_id)?;

        // Try deleting from people_faces first
        let deleted = match store.delete_face_embedding(face_id).await {
            Ok(_) => true,
            Err(_) => {
                // If not found in people_faces, try unassigned_faces
                store.delete_unassigned_face(face_id).await?;
                true
            }
        };

        // Delete cached face image if it exists (ignore errors - cache cleanup is best effort)
        if deleted {
            if let Err(e) = self
                .remove_library_image(library_id, ".faces", face_id, &None, &None, requesting_user)
                .await
            {
                log_info(
                    crate::tools::log::LogServiceType::Other,
                    format!("Failed to delete cached face image {}: {}", face_id, e),
                );
            }
        }

        Ok(())
    }

    pub async fn assign_unassigned_face_to_person(
        &self,
        library_id: &str,
        face_id: &str,
        person_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        // A share link to one file never changes the library's people.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;

        // Get media IDs before assignment
        let media_ids = self
            .get_media_ids_from_face_ids(library_id, &[face_id.to_string()], true)
            .await?;

        let store = self.store.get_library_store(library_id)?;
        store
            .assign_unassigned_face_to_person(face_id.to_string(), person_id.to_string())
            .await?;

        // Send media update events
        self.send_media_update_events(library_id, &media_ids, requesting_user)
            .await;

        // Notify person updated
        if let Ok(Some(person)) = self
            .get_person(library_id, person_id.to_string(), requesting_user)
            .await
        {
            self.send_people(PeopleMessage {
                library: library_id.to_string(),
                people: vec![PersonWithAction {
                    person: person.clone(),
                    action: ElementAction::Updated,
                }],
            });
        }

        Ok(())
    }

    pub async fn assign_unassigned_faces_to_person(
        &self,
        library_id: &str,
        face_ids: &[String],
        person_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<usize> {
        // A share link to one file never changes the library's people.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;

        // Get media IDs before assignment
        let media_ids = self
            .get_media_ids_from_face_ids(library_id, face_ids, true)
            .await?;

        let store = self.store.get_library_store(library_id)?;
        let count = store
            .assign_unassigned_faces_to_person_batch(face_ids.to_vec(), person_id.to_string())
            .await?;

        // Send media update events
        self.send_media_update_events(library_id, &media_ids, requesting_user)
            .await;

        Ok(count)
    }

    pub async fn unassign_faces_from_person(
        &self,
        library_id: &str,
        face_ids: &[String],
        requesting_user: &ConnectedUser,
    ) -> RsResult<usize> {
        // A share link to one file never changes the library's people.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;

        // Get media IDs before unassignment (faces are in people_faces)
        let media_ids = self
            .get_media_ids_from_face_ids(library_id, face_ids, false)
            .await?;

        let store = self.store.get_library_store(library_id)?;
        let count = store
            .unassign_faces_from_person_batch(face_ids.to_vec())
            .await?;

        // Send media update events
        self.send_media_update_events(library_id, &media_ids, requesting_user)
            .await;

        Ok(count)
    }

    pub async fn match_unassigned_faces_to_people(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<usize> {
        // A share link to one file never changes the library's people.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let store = self.store.get_library_store(library_id)?;
        let unassigned_faces = store.get_all_unassigned_faces(None, None).await?;

        let threshold = self.get_face_threshold(library_id).await?;
        let mut matched_count = 0;

        for face in unassigned_faces {
            // Skip faces with empty embeddings
            if face.embedding.is_empty() {
                continue;
            }

            // Try to match this face to an existing person
            match self
                .match_face_to_person(library_id, &face.embedding, threshold)
                .await
            {
                Ok(Some((person_id, _sim))) => {
                    // Match found - assign the face to this person
                    match self
                        .assign_unassigned_face_to_person(
                            library_id,
                            &face.id,
                            &person_id,
                            requesting_user,
                        )
                        .await
                    {
                        Ok(_) => {
                            matched_count += 1;
                        }
                        Err(e) => {
                            crate::tools::log::log_error(
                                crate::tools::log::LogServiceType::Scheduler,
                                format!(
                                    "Error assigning face {} to person {}: {:#}",
                                    face.id, person_id, e
                                ),
                            );
                        }
                    }
                }
                Ok(None) => {
                    // No match found - continue to next face
                }
                Err(e) => {
                    crate::tools::log::log_error(
                        crate::tools::log::LogServiceType::Scheduler,
                        format!("Error matching face {}: {:#}", face.id, e),
                    );
                }
            }
        }

        Ok(matched_count)
    }

    pub async fn get_face_image(
        &self,
        library_id: &str,
        face_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<u8>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;

        // Check if cached image exists
        if self
            .has_library_image(library_id, ".faces", face_id, None, requesting_user)
            .await?
        {
            // Load cached image
            let mut cached_image = self
                .library_image(library_id, ".faces", face_id, None, None, requesting_user)
                .await?;
            let mut buffer = Vec::new();
            cached_image.stream.read_to_end(&mut buffer).await?;
            return Ok(buffer);
        }

        // Cache miss - generate the image
        let store = self.store.get_library_store(library_id)?;

        // Get face details (media_ref and bbox)
        let (media_ref, bbox) = store
            .get_face_by_id(face_id)
            .await?
            .ok_or_else(|| RsError::NotFound(format!("Face not found: {}", face_id)))?;

        if media_ref.is_empty() {
            return Err(RsError::Error("Face has no associated media".to_string()));
        }

        let bbox = bbox.ok_or_else(|| RsError::Error("Face has no bounding box".to_string()))?;

        // Get media type
        let media = self
            .get_media(library_id, media_ref.clone(), requesting_user)
            .await?
            .ok_or_else(|| RsError::NotFound(format!("Media not found: {}", media_ref)))?
            .item;

        // Load media image based on type
        let image_result = match media.kind {
            FileType::Photo => {
                // Load full image for photos
                let reader = self
                    .library_file(
                        library_id,
                        &media_ref,
                        None,
                        MediaFileQuery::default(),
                        requesting_user,
                    )
                    .await?;
                let mut reader = reader
                    .into_reader(
                        Some(library_id),
                        None,
                        None,
                        Some((self.clone(), requesting_user)),
                        None,
                    )
                    .await?;
                crate::tools::image_tools::reader_to_image(&mut reader.stream).await?
            }
            FileType::Video => {
                // Load video frame at the seconds/percentage where face was detected, or use media_image if no time
                let video_time = if let Some(s) = bbox.video_s {
                    Some(VideoTime::Seconds(s as f64))
                } else if let Some(percent) = bbox.video_percent {
                    Some(VideoTime::Percent(percent))
                } else {
                    None
                };

                match video_time {
                    Some(time) => {
                        let thumb_buffer = self
                            .get_video_thumb(
                                library_id,
                                &media_ref,
                                time,
                                image::ImageFormat::Png,
                                Some(70),
                                requesting_user,
                            )
                            .await?;
                        let mut cursor = Cursor::new(thumb_buffer);
                        crate::tools::image_tools::reader_to_image(&mut cursor).await?
                    }
                    None => {
                        // Use media_image when no video time is specified
                        let mut reader_response = self
                            .media_image(library_id, &media_ref, None, requesting_user)
                            .await?;
                        crate::tools::image_tools::reader_to_image(&mut reader_response.stream)
                            .await?
                    }
                }
            }
            _ => {
                // For other types, use thumbnail
                let mut reader_response = self
                    .media_image(library_id, &media_ref, None, requesting_user)
                    .await?;
                crate::tools::image_tools::reader_to_image(&mut reader_response.stream).await?
            }
        };
        let image = image_result.image;

        // Crop face using bbox with 30% padding
        // Convert FaceBBox to BBox (confidence not needed for cropping)
        let bbox_for_crop = BBox {
            x1: bbox.x1,
            y1: bbox.y1,
            x2: bbox.x2,
            y2: bbox.y2,
            confidence: 0.0, // Not used for cropping
        };
        let (cropped, _offset_x, _offset_y) =
            FaceRecognitionService::crop_face_with_padding(&image, &bbox_for_crop, 0.3)?;

        // Resize to match person image sizing and encode it as a stored image (WebP)
        use crate::tools::image_tools::{ImageAndProfile, save_image_native};
        use image::{GenericImageView, ImageFormat};
        let target_size = ImageSize::Thumb.to_size(); // 258
        let (cropped_width, cropped_height) = cropped.dimensions();
        let image_bytes = tokio::task::spawn_blocking(move || {
            // Only resize if the image is larger than the target size (downscale only, no upscaling)
            let resized = if cropped_width > target_size || cropped_height > target_size {
                cropped.thumbnail(target_size, target_size)
            } else {
                cropped
            };
            let image_and_profile = ImageAndProfile {
                image: resized,
                profile: None,
            };
            save_image_native(
                image_and_profile,
                crate::tools::image_tools::STORED_IMAGE_FORMAT,
                Some(crate::tools::image_tools::PORTRAIT_QUALITY),
                false,
            )
        })
        .await
        .map_err(|e| RsError::Error(format!("Task join error: {}", e)))??;

        // Cache the generated image (use ServerAdmin for write permission)
        let reader = Cursor::new(image_bytes.clone());
        if let Err(e) = self
            .update_library_image(
                library_id,
                ".faces",
                face_id,
                &None,
                &None,
                reader,
                &ConnectedUser::ServerAdmin,
            )
            .await
        {
            // Log error but don't fail the request if caching fails
            log_info(
                crate::tools::log::LogServiceType::Other,
                format!("Failed to cache face image {}: {}", face_id, e),
            );
        }

        Ok(image_bytes)
    }

    /// Helper function to get media IDs from face IDs
    /// Checks both unassigned_faces and people_faces tables
    async fn get_media_ids_from_face_ids(
        &self,
        library_id: &str,
        face_ids: &[String],
        from_unassigned: bool,
    ) -> RsResult<Vec<String>> {
        let store = self.store.get_library_store(library_id)?;
        let mut media_ids = std::collections::HashSet::new();

        for face_id in face_ids {
            if let Ok(Some((media_ref, _))) = store.get_face_by_id(face_id).await {
                if !media_ref.is_empty() {
                    media_ids.insert(media_ref);
                }
            }
        }

        Ok(media_ids.into_iter().collect())
    }

    /// Helper function to send media update events for affected media
    pub(crate) async fn send_media_update_events(
        &self,
        library_id: &str,
        media_ids: &[String],
        requesting_user: &ConnectedUser,
    ) {
        if media_ids.is_empty() {
            return;
        }

        let store = match self.store.get_library_store(library_id) {
            Ok(s) => s,
            Err(_) => return,
        };

        // Up to 100 medias an event, each read just before its event: a person's
        // accounts may have posted thousands, a model tagged tens of thousands. Only one
        // event's medias are held at a time, and the reads pace the events.
        let user_id = requesting_user.user_id().ok();
        for chunk in media_ids.chunks(MEDIAS_AN_EVENT) {
            let mut medias = Vec::with_capacity(chunk.len());
            for media_id in chunk {
                if let Ok(Some(media)) = store.get_media(media_id, user_id.clone()).await {
                    medias.push(MediaWithAction {
                        media,
                        action: ElementAction::Updated,
                    });
                }
            }
            if !medias.is_empty() {
                self.send_media(MediasMessage {
                    library: library_id.to_string(),
                    medias,
                });
            }
        }
    }

    /// `people` events (`Updated`) with `person_ids`, up to 100 people each, each read
    /// just before its event.
    pub(crate) async fn send_people_update_events(&self, library_id: &str, person_ids: &[String]) {
        let Ok(store) = self.store.get_library_store(library_id) else {
            return;
        };
        for ids in person_ids.chunks(super::tagging::ITEMS_AN_EVENT) {
            let mut people = Vec::new();
            for id in ids {
                match store.get_person(id).await {
                    Ok(Some(person)) => people.push(PersonWithAction {
                        action: ElementAction::Updated,
                        person,
                    }),
                    Ok(None) => {}
                    Err(error) => log_error(
                        LogServiceType::Other,
                        format!("Unable to read person {id} for their event: {error:#}"),
                    ),
                }
            }
            if !people.is_empty() {
                self.send_people(PeopleMessage {
                    library: library_id.to_string(),
                    people,
                });
            }
        }
    }

    pub async fn merge_people(
        &self,
        library_id: &str,
        source_person_id: &str,
        target_person_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<usize> {
        // A share link to one file never changes the library's people.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;

        // Verify both people exist
        let source_person = self
            .get_person(library_id, source_person_id.to_string(), requesting_user)
            .await?
            .ok_or_else(|| RsError::NotFoundPerson(source_person_id.to_string()))?;
        let target_person = self
            .get_person(library_id, target_person_id.to_string(), requesting_user)
            .await?
            .ok_or_else(|| RsError::NotFoundPerson(target_person_id.to_string()))?;

        // Their own ids, when named by an external one.
        let (source_person_id, target_person_id) = (&source_person.id, &target_person.id);
        if source_person_id == target_person_id {
            return Ok(0);
        }

        // Transfer faces
        let store = self.store.get_library_store(library_id)?;
        let transferred = store
            .transfer_faces_between_people(source_person_id, target_person_id)
            .await?;

        // Delete source person (this also checks Admin permissions internally)
        self.remove_person(library_id, source_person_id, requesting_user)
            .await?;

        // The person merged into has their tags too.
        if transferred.tagged {
            self.send_people_update_events(library_id, &[target_person_id.to_string()])
                .await;
        }
        // Their medias now name the person merged into (a person can be on thousands).
        if !transferred.medias.is_empty() {
            let (mc, library) = (self.clone(), library_id.to_string());
            tokio::spawn(async move {
                mc.send_media_update_events(
                    &library,
                    &transferred.medias,
                    &ConnectedUser::ServerAdmin,
                )
                .await;
            });
        }

        Ok(transferred.faces)
    }

    pub async fn get_medias_for_face_processing(
        &self,
        library_id: &str,
        limit: usize,
    ) -> RsResult<Vec<String>> {
        let store = self.store.get_library_store(library_id)?;
        let media_ids = store.get_medias_for_face_processing(limit).await?;
        Ok(media_ids)
    }

    pub async fn count_medias_for_face_processing(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<u64> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let count = store.count_medias_for_face_processing().await?;
        Ok(count)
    }

    async fn match_face_to_person(
        &self,
        library_id: &str,
        embedding: &[f32],
        threshold: f32,
    ) -> RsResult<Option<(String, f32)>> {
        let store = self.store.get_library_store(library_id)?;
        let all_embeddings = store.get_all_embeddings().await?;

        let mut best_match: Option<(String, f32)> = None;
        for (person_id, person_emb) in all_embeddings {
            let sim = cosine_similarity(embedding, &person_emb);
            if sim >= threshold {
                if best_match.is_none() || sim > best_match.as_ref().unwrap().1 {
                    best_match = Some((person_id, sim));
                }
            }
        }
        Ok(best_match)
    }
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    // Handle empty or mismatched embeddings
    if a.is_empty() || b.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    // Assuming L2-normalized embeddings: cosine = dot product
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Deduplicate faces by clustering similar ones and keeping only the highest confidence face from each cluster.
/// Uses cosine similarity with the given threshold to determine if faces are similar.
fn deduplicate_faces(collected_faces: Vec<CollectedFace>, threshold: f32) -> Vec<CollectedFace> {
    if collected_faces.len() <= 1 {
        return collected_faces;
    }

    let n = collected_faces.len();

    // Build similarity graph: adjacency list where edges connect similar faces
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];

    // Calculate similarity for all pairs
    for i in 0..n {
        for j in (i + 1)..n {
            let sim = cosine_similarity(
                &collected_faces[i].face.embedding,
                &collected_faces[j].face.embedding,
            );
            if sim >= threshold {
                adj[i].push(j);
                adj[j].push(i);
            }
        }
    }

    // Find connected components (clusters) using DFS
    let mut visited = vec![false; n];
    let mut clusters: Vec<Vec<usize>> = Vec::new();

    for i in 0..n {
        if !visited[i] {
            let mut cluster = Vec::new();
            let mut stack = vec![i];
            visited[i] = true;

            while let Some(node) = stack.pop() {
                cluster.push(node);
                for &neighbor in &adj[node] {
                    if !visited[neighbor] {
                        visited[neighbor] = true;
                        stack.push(neighbor);
                    }
                }
            }
            clusters.push(cluster);
        }
    }

    // For each cluster, keep only the face with highest confidence
    let mut deduplicated = Vec::new();
    for cluster in clusters {
        if cluster.len() == 1 {
            // Singleton cluster - keep as is
            deduplicated.push(collected_faces[cluster[0]].clone());
        } else {
            // Multiple faces in cluster - keep the one with highest confidence
            let best_idx = cluster
                .iter()
                .max_by(|&&a, &&b| {
                    collected_faces[a]
                        .face
                        .confidence
                        .partial_cmp(&collected_faces[b].face.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .unwrap();
            deduplicated.push(collected_faces[*best_idx].clone());
        }
    }

    deduplicated
}

pub fn chinese_whispers_clustering(
    faces: &[UnassignedFace],
    threshold: f32,
) -> HashMap<String, Vec<String>> {
    let n = faces.len();
    crate::tools::log::log_info(
        crate::tools::log::LogServiceType::Other,
        format!(
            "Clustering {} unassigned faces with threshold {}",
            n, threshold
        ),
    );

    // CHANGED: Store (neighbor_index, score) for weighted voting
    let mut adj: Vec<Vec<(usize, f32)>> = vec![Vec::new(); n];
    let mut similarities = Vec::new();

    // Build graph (O(N^2))
    for i in 0..n {
        for j in i + 1..n {
            let sim = cosine_similarity(&faces[i].embedding, &faces[j].embedding);
            similarities.push(sim);

            if sim >= threshold {
                // CHANGED: Store the score
                adj[i].push((j, sim));
                adj[j].push((i, sim));
            }
        }
    }

    let edges_formed: usize = adj.iter().map(|neighbors| neighbors.len()).sum::<usize>() / 2;
    crate::tools::log::log_info(
        crate::tools::log::LogServiceType::Other,
        format!(
            "Formed {} edges (similarity >= {})",
            edges_formed, threshold
        ),
    );

    if !similarities.is_empty() {
        let min_sim = similarities.iter().fold(f32::INFINITY, |a, &b| a.min(b));
        let max_sim = similarities
            .iter()
            .fold(f32::NEG_INFINITY, |a, &b| a.max(b));
        let avg_sim = similarities.iter().sum::<f32>() / similarities.len() as f32;
        crate::tools::log::log_info(
            crate::tools::log::LogServiceType::Other,
            format!(
                "Similarity stats: min={:.3}, max={:.3}, avg={:.3}",
                min_sim, max_sim, avg_sim
            ),
        );
    }

    // Initialize labels (each node is its own class initially)
    let mut labels: Vec<usize> = (0..n).collect();

    // Iterations
    let iterations = 20;
    let mut rng = rand::thread_rng(); // Initialize RNG once

    for iter in 0..iterations {
        let mut changes = 0;
        let mut indices: Vec<usize> = (0..n).collect();

        // CHANGED: Shuffle is critical for CW stability
        indices.shuffle(&mut rng);

        for &i in &indices {
            // Find best label among neighbors using Weighted Voting
            // Key: Label, Value: Sum of similarity scores
            let mut label_scores: HashMap<usize, f32> = HashMap::new();

            // CHANGED: Weighted voting logic
            if adj[i].is_empty() {
                continue; // No neighbors, keep original label
            }

            for &(neighbor_idx, score) in &adj[i] {
                let neighbor_label = labels[neighbor_idx];
                *label_scores.entry(neighbor_label).or_insert(0.0) += score;
            }

            // Find label with highest total score
            // Uses partial_cmp for floats
            if let Some((&best_label, _)) = label_scores
                .iter()
                .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
            {
                if labels[i] != best_label {
                    labels[i] = best_label;
                    changes += 1;
                }
            }
        }

        if changes == 0 {
            crate::tools::log::log_info(
                crate::tools::log::LogServiceType::Other,
                format!("Clustering converged after {} iterations", iter + 1),
            );
            break;
        }
    }

    // Group by label
    let mut clusters = HashMap::new();
    for (i, &label) in labels.iter().enumerate() {
        // Use consistent naming (e.g. cluster_0, cluster_5)
        // Note: The 'label' is just an arbitrary index from the initial set
        let cluster_id = format!("cluster_{}", label);
        clusters
            .entry(cluster_id)
            .or_insert_with(Vec::new)
            .push(faces[i].id.clone());
    }

    let cluster_sizes: Vec<usize> = clusters.values().map(|v| v.len()).collect();
    crate::tools::log::log_info(
        crate::tools::log::LogServiceType::Other,
        format!(
            "Created {} raw clusters (sizes: {:?})",
            clusters.len(),
            cluster_sizes
        ),
    );

    // Filter out singleton clusters (only keep clusters with 2+ faces)
    clusters.retain(|_, face_ids| face_ids.len() >= 2);

    crate::tools::log::log_info(
        crate::tools::log::LogServiceType::Other,
        format!(
            "After filtering singletons: {} clusters remaining",
            clusters.len()
        ),
    );

    clusters
}

/// A person has one portrait, stored without a kind: asked or sent as a poster, it is
/// that one. (A `.Poster` file would shadow a portrait set without a kind.) One an
/// older server kept as a poster is still read while there is none without a kind
/// ([`ModelController::portrait_slot`]); a new portrait replaces it.
fn portrait_kind(kind: &Option<ImageType>) -> Option<ImageType> {
    kind.clone().filter(|kind| *kind != ImageType::Poster)
}
