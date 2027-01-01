pub use crate::domain::library::{LibrarySocketMessage, ServerLibraryForRead};
use std::{cmp::Ordering, collections::HashSet, io::ErrorKind, path::PathBuf, str::FromStr};

use nanoid::nanoid;
use rs_plugin_common_interfaces::RsRequest;
use serde::{Deserialize, Serialize};
use tokio::{
    fs::{File, create_dir_all, read_dir, remove_dir_all, remove_file},
    io::{AsyncReadExt, AsyncWriteExt},
};

use crate::{
    domain::{
        ElementAction,
        library::{
            LibraryLimits, LibraryMessage, LibraryRole, LibraryStatusMessage, LibraryType,
            ServerLibrary, ServerLibrarySettings, ServerLibrarySettingsPatch, UserMapping,
        },
    },
    error::RsResult,
    plugins::sources::{
        AsyncReadPinBox, FileStreamResult, Source, SourceRead, error::SourcesError,
        is_missing_file_error, path_provider::PathProvider,
    },
    server::get_server_file_path_array,
    tools::{
        auth::{ClaimsLocal, ClaimsLocalType, sign_local},
        log::{LogServiceType, log_error, log_info},
    },
};

use crate::tools::scheduler::encryption_upgrade::{EncryptionUpgradeTask, UPGRADE_START_DELAY};

use super::{
    ModelController,
    error::{Error, Result},
    library_crypt::FileKeys,
    shared_requests::{SHARED_REQUESTS, check_shareable},
    users::{ConnectedUser, UserRole},
};

pub use crate::domain::library::{
    LibraryEncryptionStatus, ServerLibraryForAdd, ServerLibraryForUpdate,
};

// region:    --- Library Role

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ServerLibraryInvitation {
    pub code: String,
    pub expires: Option<String>,
    pub library: String,
    pub roles: Vec<LibraryRole>,
    pub limits: LibraryLimits,
}

#[derive(Debug, Clone)]
pub struct LibraryEncryptionJob {
    pub id: String,
    pub library_id: String,
    pub source_password: Option<String>,
    pub target_password: Option<String>,
    pub phase: String,
    pub snapshot_complete: bool,
    pub total_items: u64,
    pub completed_items: u64,
    pub last_error: Option<String>,
    pub retry_count: u32,
}

impl LibraryEncryptionJob {
    pub fn is_active(&self) -> bool {
        self.phase == "running"
    }

    pub fn blocks_io(&self) -> bool {
        matches!(self.phase.as_str(), "running" | "failed")
    }
}

#[derive(Debug, Clone)]
pub struct LibraryEncryptionItem {
    pub id: String,
    pub job_id: String,
    pub kind: String,
    pub media_id: Option<String>,
    pub source: String,
    pub staged_source: Option<String>,
    pub state: String,
}

/// What a library newly protected by the server keeps: a new key.
fn new_library_secret() -> Result<String> {
    (FileKeys::generate(None).and_then(|keys| keys.stored()))
        .map_err(|error| Error::Other(format!("{error:#}")))
}

pub(super) fn map_library_for_user(
    library: ServerLibrary,
    user: &ConnectedUser,
) -> Option<ServerLibraryForRead> {
    let hidden = user.has_hidden_library(library.id.clone());
    match user {
        ConnectedUser::Server(user) => {
            let rights = user.libraries.iter().find(|x| x.id == library.id);
            if let Some(rights) = rights {
                let mut library_out = ServerLibraryForRead::with_roles(library, &rights.roles);
                library_out.hidden = hidden;
                if !rights.has_role(&LibraryRole::Admin) {
                    library_out.root = None;
                    library_out.settings = None;
                }
                Some(library_out)
            } else {
                None
            }
        }
        ConnectedUser::Anonymous | ConnectedUser::Guest(_) => None,
        ConnectedUser::ServerAdmin => Some(ServerLibraryForRead::from(library)),
        ConnectedUser::Share(claims) => {
            if claims.kind == ClaimsLocalType::Admin {
                Some(ServerLibraryForRead::from(library))
            } else {
                None
            }
        }
        ConnectedUser::UploadKey(key) => {
            let mut library_out = ServerLibraryForRead::with_roles(library, &[LibraryRole::Write]);
            if library_out.id == key.library {
                library_out.root = None;
                library_out.settings = None;
                Some(library_out)
            } else {
                None
            }
        }
    }
}

pub trait LibraryMessageExt {
    fn for_socket(&self, user: &ConnectedUser) -> Option<LibrarySocketMessage>;
}

impl LibraryMessageExt for LibraryMessage {
    fn for_socket(&self, user: &ConnectedUser) -> Option<LibrarySocketMessage> {
        if let Some(library) = map_library_for_user(self.library.clone(), user) {
            Some(LibrarySocketMessage {
                action: self.action.clone(),
                library,
            })
        } else {
            None
        }
    }
}

fn merged_progress_users(mappings: &[UserMapping], user_id: &str) -> HashSet<String> {
    let mut users = HashSet::from([user_id.to_string()]);
    let directly_connected = mappings
        .iter()
        .filter(|mapping| mapping.to == user_id || mapping.from == user_id);

    for connected in directly_connected {
        users.insert(connected.from.clone());
        users.insert(connected.to.clone());

        for mapping in mappings.iter().filter(|mapping| {
            mapping.to == connected.to
                || mapping.from == connected.from
                || mapping.to == connected.from
                || mapping.from == connected.to
        }) {
            users.insert(mapping.from.clone());
            users.insert(mapping.to.clone());
        }
    }

    users
}

impl ModelController {
    pub async fn get_library(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<Option<super::libraries::ServerLibraryForRead>> {
        requesting_user.check_library_role(&library_id, LibraryRole::Read)?;
        let lib = self.store.get_library(library_id).await?;
        if let Some(lib) = lib {
            let return_library = map_library_for_user(lib, &requesting_user);
            Ok(return_library.map(|library| self.with_sign_in(library)))
        } else {
            Ok(None)
        }
    }

    pub async fn get_internal_library(
        &self,
        library_id: &str,
    ) -> Result<Option<super::libraries::ServerLibrary>> {
        let lib = self.store.get_library(library_id).await?;
        Ok(lib)
    }

    pub async fn get_libraries(
        &self,
        requesting_user: &ConnectedUser,
    ) -> Result<Vec<super::libraries::ServerLibraryForRead>> {
        requesting_user.check_role(&UserRole::Read)?;
        let libraries = self
            .store
            .get_libraries()
            .await?
            .into_iter()
            .flat_map(|l| map_library_for_user(l, &requesting_user))
            .map(|library| self.with_sign_in(library));
        Ok(libraries.collect::<Vec<super::libraries::ServerLibraryForRead>>())
    }

    pub async fn get_library_mapped_users(&self, library_id: &str) -> Result<Vec<UserMapping>> {
        let library = self
            .get_library(library_id, &ConnectedUser::ServerAdmin)
            .await?
            .ok_or(SourcesError::UnableToFindLibrary(
                library_id.to_string(),
                "get_library_mapped_users".to_string(),
            ))?;

        return Ok(library
            .settings
            .and_then(|s| s.map_progress)
            .unwrap_or_default());
    }

    /// Get list of user id this user is currently mapped from
    /// Exemple if user A is mapped to B then passing user A will return B
    pub async fn get_library_progress_user_mappings(
        &self,
        library_id: &str,
        user_id: String,
    ) -> Result<Vec<String>> {
        let mut mappings = vec![];
        let library = self.get_internal_library(library_id).await?.ok_or(
            SourcesError::UnableToFindLibrary(
                library_id.to_string(),
                "get_library_progress_user_mappings".to_string(),
            ),
        )?;
        if let Some(mapping) = library.settings.map_progress {
            let filtered = mapping.into_iter().filter(|m| m.from == user_id);
            for mapping in filtered {
                mappings.push(mapping.to);
            }
        }
        return Ok(mappings);
    }

    /// Get list of user id this user is currently mapped to
    /// Exemple if user A is mapped to B then passing user B will return A
    pub async fn get_library_progress_user_mapped(
        &self,
        library_id: &str,
        user_id: String,
    ) -> Result<Vec<String>> {
        let mut mappings = vec![];
        let library = self.get_internal_library(library_id).await?.ok_or(
            SourcesError::UnableToFindLibrary(
                library_id.to_string(),
                "get_library_mapped_users".to_string(),
            ),
        )?;
        if let Some(mapping) = library.settings.map_progress {
            let filtered = mapping.into_iter().filter(|m| m.to == user_id);
            for mapping in filtered {
                mappings.push(mapping.from);
            }
        }
        return Ok(mappings);
    }

    /// Get users that are either side of a mapping with `user_id`, including
    /// `user_id` itself and users mapped to those directly connected users.
    pub async fn get_library_progress_merged_users(
        &self,
        library_id: &str,
        user_id: String,
    ) -> Result<HashSet<String>> {
        let library = self.get_internal_library(library_id).await?.ok_or(
            SourcesError::UnableToFindLibrary(
                library_id.to_string(),
                "get_library_mapped_users".to_string(),
            ),
        )?;
        Ok(merged_progress_users(
            library.settings.map_progress.as_deref().unwrap_or_default(),
            &user_id,
        ))
    }

    pub async fn get_library_mapped_user(
        &self,
        library_id: &str,
        mut user_id: String,
    ) -> Result<String> {
        let library = self.get_internal_library(library_id).await?.ok_or(
            SourcesError::UnableToFindLibrary(
                library_id.to_string(),
                "get_library_mapped_users".to_string(),
            ),
        )?;
        if let Some(mapping) = library.settings.map_progress {
            if let Some(mapping) = mapping.into_iter().find(|m| m.from == user_id) {
                user_id = mapping.to;
            }
        }
        return Ok(user_id);
    }
    /// If library_id is None, return user_id unchanged
    /// If library_id is Some, return mapped user if any, else user_id unchanged
    pub async fn get_optional_library_mapped_user(
        &self,
        library_id: Option<&str>,
        mut user_id: String,
    ) -> Result<String> {
        if let Some(library_id) = library_id {
            let library = self.get_internal_library(library_id).await?.ok_or(
                SourcesError::UnableToFindLibrary(
                    library_id.to_string(),
                    "get_library_mapped_users".to_string(),
                ),
            )?;
            if let Some(mapping) = library.settings.map_progress {
                if let Some(mapping) = mapping.into_iter().find(|m| m.from == user_id) {
                    user_id = mapping.to;
                }
            }
            return Ok(user_id);
        }
        Ok(user_id)
    }

    pub async fn update_library(
        &self,
        library_id: &str,
        update: ServerLibraryForUpdate,
        requesting_user: &ConnectedUser,
    ) -> Result<Option<super::libraries::ServerLibraryForRead>> {
        requesting_user.check_library_role(&library_id, LibraryRole::Admin)?;
        if let Some(settings) = &update.settings {
            settings.validate().map_err(Error::InvalidLibrarySettings)?;
        }
        let gate = self.library_encryption_gate(library_id).await;
        let _migration_guard = gate.read().await;
        self.ensure_library_encryption_writable(library_id).await?;

        // Two updates made at the same time are both in the database, but the one
        // that read first could write the cache and send its event last, leaving
        // both without the other change.
        let _update_guard = self.library_update_lock.lock().await;
        self.store.update_library(library_id, update).await?;
        let library = self.store.get_library(library_id).await?;
        if let Some(library) = library {
            self.cache_update_library(library.clone()).await;
            self.send_library(LibraryMessage {
                action: crate::domain::ElementAction::Updated,
                library: library.clone(),
            });
            // Its storage plugin or credential may have changed.
            self.refresh_library_sign_ins().await;

            Ok(map_library_for_user(library, &requesting_user)
                .map(|library| self.with_sign_in(library)))
        } else {
            Ok(None)
        }
    }

    /// Changes some settings of a library and keeps the others. Unlike a patch
    /// received from a client, this one may set the settings the server owns.
    pub async fn update_library_settings(
        &self,
        library_id: &str,
        settings: ServerLibrarySettingsPatch,
        requesting_user: &ConnectedUser,
    ) -> Result<super::libraries::ServerLibraryForRead> {
        self.update_library(
            library_id,
            ServerLibraryForUpdate {
                name: None,
                source: None,
                root: None,
                settings: Some(settings),
                credentials: None,
                plugin: None,
                password: None,
            },
            requesting_user,
        )
        .await?
        .ok_or(Error::LibraryNotFound(library_id.to_string()))
    }

    pub async fn get_library_encryption_status(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<LibraryEncryptionStatus> {
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let library = self
            .get_internal_library(library_id)
            .await?
            .ok_or(Error::LibraryNotFound(library_id.to_string()))?;
        let job = self.store.get_library_encryption_job(library_id).await?;
        Ok(match job {
            Some(job) => LibraryEncryptionStatus {
                phase: job.phase.clone(),
                processed_items: job.completed_items,
                total_items: job.total_items,
                last_error: job.last_error.clone(),
                password_protected: library.password.is_some(),
                target_password_protected: job.blocks_io().then_some(job.target_password.is_some()),
            },
            None => LibraryEncryptionStatus {
                phase: "idle".to_string(),
                processed_items: 0,
                total_items: 0,
                last_error: None,
                password_protected: library.password.is_some(),
                target_password_protected: None,
            },
        })
    }

    /// Protects the files of a library (`protect`), with a key the server makes and keeps,
    /// or stops to.
    pub async fn request_library_encryption_change(
        &self,
        library_id: &str,
        protect: bool,
        requesting_user: &ConnectedUser,
    ) -> Result<LibraryEncryptionStatus> {
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;

        let gate = self.library_encryption_gate(library_id).await;
        let _migration_guard = gate.write().await;
        if self.deleting_libraries.read().await.contains(library_id) {
            return Err(Error::LibraryDeletionInProgress(library_id.to_string()));
        }
        if let Some(existing) = self.store.get_library_encryption_job(library_id).await? {
            if existing.is_active() {
                return Err(Error::LibraryEncryptionInProgress(library_id.to_string()));
            }
            if existing.phase == "failed" {
                if existing.target_password.is_some() != protect {
                    return Err(Error::InvalidLibraryEncryptionRequest(
                        "A failed migration must be resumed with the same target".to_string(),
                    ));
                }
                self.store
                    .resume_library_encryption_job(&existing.id)
                    .await?;
                if let Err(error) = self.schedule_library_encryption_job(&existing).await {
                    let message = error.to_string();
                    self.store
                        .fail_library_encryption_job(&existing.id, message.clone())
                        .await?;
                    return Err(Error::Other(message));
                }
                return self
                    .get_library_encryption_status(library_id, requesting_user)
                    .await;
            }
        }

        let library = self
            .get_internal_library(library_id)
            .await?
            .ok_or(Error::LibraryNotFound(library_id.to_string()))?;
        if library.crypt.unwrap_or(false) {
            return Err(Error::InvalidLibraryEncryptionRequest(
                "Server password encryption cannot be changed while legacy client encryption is enabled"
                    .to_string(),
            ));
        }
        if library.source == "virtual" {
            return Err(Error::InvalidLibraryEncryptionRequest(
                "Virtual libraries do not contain files to encrypt".to_string(),
            ));
        }
        if library.password.is_some() == protect {
            return Err(Error::InvalidLibraryEncryptionRequest(
                "The requested encryption state is already active".to_string(),
            ));
        }
        let target_password = match protect {
            true => Some(new_library_secret()?),
            false => None,
        };

        let job = LibraryEncryptionJob {
            id: nanoid!(),
            library_id: library_id.to_string(),
            source_password: library.password.clone(),
            target_password,
            phase: "running".to_string(),
            snapshot_complete: false,
            total_items: 0,
            completed_items: 0,
            last_error: None,
            retry_count: 0,
        };
        self.store
            .create_library_encryption_job(job.clone())
            .await?;
        if let Err(error) = self.schedule_library_encryption_job(&job).await {
            let message = error.to_string();
            self.store
                .fail_library_encryption_job(&job.id, message.clone())
                .await?;
            return Err(Error::Other(message));
        }

        Ok(LibraryEncryptionStatus {
            phase: job.phase,
            processed_items: 0,
            total_items: 0,
            last_error: None,
            password_protected: library.password.is_some(),
            target_password_protected: Some(protect),
        })
    }

    /// The key of a library the server protects, for its admin to keep: it opens the files
    /// without the server.
    pub async fn library_recovery_key(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<String> {
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        self.library_file_keys(library_id)
            .await?
            .ok_or(Error::LibraryNotFound(library_id.to_string()))?
            .recovery_key()
    }

    async fn schedule_library_encryption_job(&self, job: &LibraryEncryptionJob) -> RsResult<()> {
        use crate::tools::scheduler::{
            RsSchedulerWhen, RsTaskType, encrypt_library::EncryptLibraryTask,
        };
        self.scheduler
            .add(
                RsTaskType::EncryptLibrary,
                RsSchedulerWhen::At(0),
                EncryptLibraryTask::new(job.id.clone(), job.library_id.clone()),
            )
            .await
    }

    pub async fn initialize_library_encryption_jobs(&self) -> RsResult<()> {
        for job in self.store.list_active_library_encryption_jobs().await? {
            self.schedule_library_encryption_job(&job).await?;
        }
        Ok(())
    }

    pub async fn add_library(
        &self,
        library_for_add: ServerLibraryForAdd,
        importData: Option<Vec<u8>>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<super::libraries::ServerLibraryForRead>> {
        requesting_user.check_role(&UserRole::Admin)?;
        // A keyring names its library: a new one gets it once it has its id. A restored
        // one has the keyring of its former id, which its clients read but don't write with.
        if library_for_add.keyring.is_some() && importData.is_none() {
            return Err(Error::InvalidLibraryEncryptionRequest(
                "The keyring of a new library is set once it is created".to_string(),
            )
            .into());
        }
        let library_id = nanoid!();
        // A new library gets a key of its own; the files of a restored one keep theirs.
        let password = match (library_for_add.password, &importData) {
            (Some(stored), Some(_)) => match FileKeys::with_master_key(&stored)? {
                Some(keys) => Some(keys.stored()?),
                None => Some(stored),
            },
            (Some(_), None) => Some(new_library_secret()?),
            (None, _) => None,
        };
        let source = if library_for_add.kind == LibraryType::Iptv {
            "virtual".to_string()
        } else {
            library_for_add.source
        };
        let library = ServerLibrary {
            id: library_id.clone(),
            name: library_for_add.name,
            source,
            root: library_for_add.root,
            kind: library_for_add.kind,
            crypt: library_for_add.crypt,
            settings: library_for_add.settings,
            plugin: library_for_add.plugin,
            credentials: library_for_add.credentials,
            password,
            keyring: library_for_add.keyring,

            ..Default::default()
        };
        // The files of a library an earlier server protected are converted from now on.
        let to_convert = (library.password.as_deref())
            .is_some_and(|stored| FileKeys::parse(stored).is_ok_and(|keys| keys.to_convert()));
        if to_convert {
            EncryptionUpgradeTask::schedule(self, UPGRADE_START_DELAY).await?;
        }
        self.store.add_library(library).await?;
        let user_id = requesting_user.user_id()?;
        self.store
            .add_library_rights(
                library_id.clone(),
                user_id,
                vec![LibraryRole::Admin],
                LibraryLimits::default(),
            )
            .await?;
        let library = self
            .store
            .get_library(&library_id)
            .await?
            .ok_or(crate::Error::Error(format!(
                "unable to load librarary from database after creation"
            )))?;

        if let Some(importData) = importData {
            let server_db_path =
                get_server_file_path_array(vec![&"dbs", &format!("db-{}.db", &library.id)])
                    .await
                    .map_err(|_| Error::CannotOpenDatabase)?;
            // Create and write to the file asynchronously
            let mut file = File::create(&server_db_path)
                .await
                .map_err(|_| crate::Error::Error(format!("Failed to create database file")))?;
            file.write_all(&importData)
                .await
                .map_err(|_| crate::Error::Error(format!("Failed to write database file")))?;
            file.flush()
                .await
                .map_err(|_| crate::Error::Error(format!("Failed to flush database file")))?;
        }

        log_info(
            LogServiceType::LibraryCreation,
            format!("Will do first init of library {}", library.name),
        );
        self.cache_update_library(library.clone()).await;

        let source = self.source_for_library(&library.id).await.map_err(|e| {
            Error::ServiceError(
                "Unable to get library source after init".to_string(),
                Some(e.to_string()),
            )
        })?;
        let inited = source.init().await;
        if let Err(err) = inited {
            return Err(Error::ServiceError(
                "Unable to init library source".to_string(),
                Some(err.to_string()),
            )
            .into());
        }

        self.store
            .add_library_to_store(&library_id)
            .await
            .map_err(|e| {
                Error::ServiceError(
                    "Unable to add library to store".to_string(),
                    Some(e.to_string()),
                )
            })?;
        self.send_library(LibraryMessage {
            action: crate::domain::ElementAction::Added,
            library: library.clone(),
        });
        self.refresh_library_sign_ins().await;
        Ok(Some(self.with_sign_in(ServerLibraryForRead::from(library))))
    }

    pub async fn remove_library(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<ServerLibraryForRead> {
        requesting_user.check_library_role(&library_id, LibraryRole::Admin)?;
        let gate = self.library_encryption_gate(library_id).await;
        let _migration_guard = gate.read().await;
        self.ensure_library_encryption_writable(library_id).await?;
        let library =
            self.store
                .get_library(&library_id)
                .await?
                .ok_or(SourcesError::UnableToFindLibrary(
                    library_id.to_string(),
                    "get_library_mapped_users".to_string(),
                ))?;

        self.cache_remove_library(&library.id).await;
        self.drop_embedding_index(library_id).await;
        self.store.remove_library(library_id.to_string()).await?;
        self.send_library(LibraryMessage {
            action: crate::domain::ElementAction::Deleted,
            library: library.clone(),
        });
        self.refresh_library_sign_ins().await;
        Ok(ServerLibraryForRead::from(library))
    }

    pub async fn request_remove_library(
        &self,
        library_id: &str,
        delete_media_content: bool,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        requesting_user.check_role(&UserRole::Admin)?;
        let gate = self.library_encryption_gate(library_id).await;
        let _migration_guard = gate.read().await;
        self.ensure_library_encryption_writable(library_id).await?;
        let library_id = library_id.to_string();

        {
            let mut deleting = self.deleting_libraries.write().await;
            if deleting.contains(&library_id) {
                return Err(Error::LibraryDeletionInProgress(library_id).into());
            }
            deleting.insert(library_id.clone());
        }

        let mc = self.clone();
        tokio::spawn(async move {
            let result = mc
                .remove_library_background(&library_id, delete_media_content)
                .await;
            if let Err(error) = result {
                log_error(
                    LogServiceType::LibraryCreation,
                    format!("Library deletion failed for {}: {:#}", library_id, error),
                );
                mc.send_library_status(LibraryStatusMessage {
                    message: format!("delete-failed: {}", error),
                    library: library_id.clone(),
                });
            }
            mc.deleting_libraries.write().await.remove(&library_id);
        });

        Ok(())
    }

    async fn remove_library_background(
        &self,
        library_id: &str,
        delete_media_content: bool,
    ) -> RsResult<()> {
        let library =
            self.store
                .get_library(library_id)
                .await?
                .ok_or(SourcesError::UnableToFindLibrary(
                    library_id.to_string(),
                    "remove_library_background".to_string(),
                ))?;

        self.send_library_status(LibraryStatusMessage {
            message: "delete-started".to_string(),
            library: library_id.to_string(),
        });

        if delete_media_content {
            self.remove_tracked_media_sources(library_id).await?;
            Self::remove_keyring_copy(&library).await?;
        }

        self.send_library_status(LibraryStatusMessage {
            message: "delete-cleaning-local-cache".to_string(),
            library: library_id.to_string(),
        });

        let local = self.library_source_for_library(library_id).await?;
        let local_root = local.get_full_path("");
        Self::remove_directory_if_exists(&local_root).await?;

        self.cache_remove_library(library_id).await;
        self.drop_embedding_index(library_id).await;
        self.store.remove_library(library_id.to_string()).await?;
        self.store.remove_library_from_store(library_id)?;

        self.send_library_status(LibraryStatusMessage {
            message: "delete-cleaning-database-files".to_string(),
            library: library_id.to_string(),
        });
        self.remove_library_database_files(library_id).await?;
        self.send_library(LibraryMessage {
            action: crate::domain::ElementAction::Deleted,
            library,
        });
        self.refresh_library_sign_ins().await;
        self.send_library_status(LibraryStatusMessage {
            message: "delete-completed".to_string(),
            library: library_id.to_string(),
        });

        Ok(())
    }

    async fn remove_tracked_media_sources(&self, library_id: &str) -> RsResult<()> {
        self.send_library_status(LibraryStatusMessage {
            message: "delete-removing-tracked-media".to_string(),
            library: library_id.to_string(),
        });
        let store = self.store.get_library_store(library_id)?;
        let sources = store.get_all_sources().await?;
        let source_provider = self.source_for_library(library_id).await?;
        let total = sources.len();
        for (index, source) in sources.iter().enumerate() {
            if index % 100 == 0 || index + 1 == total {
                self.send_library_status(LibraryStatusMessage {
                    message: format!("delete-media-progress:{}/{}", index + 1, total),
                    library: library_id.to_string(),
                });
            }
            match source_provider.remove(source).await {
                Ok(_) => {}
                Err(error) if is_missing_file_error(&error) => {}
                Err(error) => {
                    return Err(Error::ServiceError(
                        "Unable to delete tracked media file while removing library".to_string(),
                        Some(format!("source={} error={}", source, error)),
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    async fn remove_library_database_files(&self, library_id: &str) -> RsResult<()> {
        let db_path =
            get_server_file_path_array(vec!["dbs", &format!("db-{}.db", library_id)]).await?;
        let db_wal_path = PathBuf::from(format!("{}-wal", db_path.to_string_lossy()));
        let db_shm_path = PathBuf::from(format!("{}-shm", db_path.to_string_lossy()));

        Self::remove_file_if_exists(&db_path).await?;
        Self::remove_file_if_exists(&db_wal_path).await?;
        Self::remove_file_if_exists(&db_shm_path).await?;
        Ok(())
    }

    async fn remove_file_if_exists(path: &PathBuf) -> RsResult<()> {
        match remove_file(path).await {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    async fn remove_directory_if_exists(path: &PathBuf) -> RsResult<()> {
        match remove_dir_all(path).await {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub async fn clean_library(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> crate::error::Result<Vec<(String, u64)>> {
        requesting_user.check_library_role(&library_id, LibraryRole::Admin)?;
        let m = self.source_for_library(library_id).await?;
        let store = self.store.get_library_store(library_id)?;
        let sources = store.get_all_sources().await?;
        println!("sources count: {}", sources.len());
        let cleaned = m.clean(sources).await?;
        let local = self
            .library_source_for_library_unchecked(library_id)
            .await?;

        local.clean_temp()?;
        Ok(cleaned)
    }

    pub async fn add_library_invitation(
        &self,
        library_id: &str,
        roles: Vec<LibraryRole>,
        limits: LibraryLimits,
        requesting_user: &ConnectedUser,
    ) -> Result<super::libraries::ServerLibraryInvitation> {
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let invitation = ServerLibraryInvitation {
            code: nanoid!(),
            expires: None,
            library: library_id.to_string(),
            roles,
            limits,
        };
        self.store
            .add_library_invitation(invitation.clone())
            .await?;
        Ok(invitation)
    }

    pub async fn get_watermarks(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<Vec<String>> {
        requesting_user.check_library_role(&library_id, LibraryRole::Read)?;
        let local = self.library_source_for_library(library_id).await?;
        let path = local.get_full_path("");
        let mut files = read_dir(&path).await?;
        let mut watermars: Vec<String> = vec![];
        while let Ok(Some(entry)) = files.next_entry().await {
            let metadata = entry.metadata().await?;
            if metadata.is_file() {
                if let Some(filename) = entry.file_name().to_str() {
                    if filename.starts_with(".watermark.") && filename.ends_with(".png") {
                        watermars.push(filename.replace(".watermark.", "").replace(".png", ""));
                    }
                }
            }
        }

        Ok(watermars)
    }

    pub async fn get_watermark(
        &self,
        library_id: &str,
        watermark: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<SourceRead> {
        requesting_user.check_library_role(&library_id, LibraryRole::Read)?;

        let watermark = if watermark == "default" {
            "".to_owned()
        } else {
            format!(".{}", watermark)
        };
        let local = self.library_source_for_library(library_id).await?;
        let sourceread = local
            .get_file(&format!(".watermark{}.png", watermark), None)
            .await?;

        Ok(sourceread)
    }

    pub async fn get_request_share_token(
        &self,
        library_id: &str,
        request: &RsRequest,
        delay_in_seconds: u64,
        requesting_user: &ConnectedUser,
    ) -> Result<String> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let exp = ClaimsLocal::generate_seconds(delay_in_seconds);
        let claims = ClaimsLocal {
            cr: "service::share_request".to_string(),
            kind: crate::tools::auth::ClaimsLocalType::RequestUrl(request.url.to_string()),
            exp,
        };
        let token = sign_local(claims)
            .await
            .map_err(|_| Error::UnableToSignShareToken)?;
        Ok(token)
    }

    /// A share token for a request the user's client processed: the server keeps the
    /// request as it is (url, headers, cookies, manifest) for `delay_in_seconds`, and the
    /// token reads it in this library without running the plugins again
    /// ([`Self::shared_request`]). See `shared_requests`.
    pub async fn share_request(
        &self,
        library_id: &str,
        request: RsRequest,
        delay_in_seconds: u64,
        requesting_user: &ConnectedUser,
    ) -> Result<String> {
        // A share token never makes another.
        if matches!(requesting_user, ConnectedUser::Share(_)) {
            return Err(Error::ShareTokenInsufficient);
        }
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        check_shareable(&request)?;
        let id = SHARED_REQUESTS.insert(
            library_id,
            request,
            std::time::Duration::from_secs(delay_in_seconds),
        );
        let claims = ClaimsLocal {
            cr: "service::share_request".to_string(),
            kind: ClaimsLocalType::SharedRequest(library_id.to_string(), id),
            exp: ClaimsLocal::generate_seconds(delay_in_seconds),
        };
        sign_local(claims)
            .await
            .map_err(|_| Error::UnableToSignShareToken)
    }

    /// The request a share token of [`Self::share_request`] names, in this library.
    pub fn shared_request(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<RsRequest> {
        let ConnectedUser::Share(claims) = requesting_user else {
            return Err(Error::ShareTokenInsufficient);
        };
        let ClaimsLocalType::SharedRequest(library, id) = &claims.kind else {
            return Err(Error::ShareTokenInsufficient);
        };
        if library != library_id {
            return Err(Error::ShareTokenInsufficient);
        }
        SHARED_REQUESTS
            .get(library_id, id)
            .ok_or_else(|| Error::NotFound("This shared request has expired".to_string()))
    }
}

impl ModelController {
    pub async fn request_to_source(
        &self,
        library_id: &str,
        request: RsRequest,
        requesting_user: &ConnectedUser,
    ) -> RsResult<SourceRead> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        Ok(SourceRead::Request(request))
    }

    pub async fn request_to_reader(
        &self,
        library_id: &str,
        request: RsRequest,
        requesting_user: &ConnectedUser,
    ) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let source = self
            .request_to_source(library_id, request, requesting_user)
            .await?;

        let reader = source
            .into_reader(
                Some(library_id),
                None,
                None,
                Some((self.clone(), requesting_user)),
                None,
            )
            .await?;

        Ok(reader)
    }

    pub async fn url_to_source(
        &self,
        library_id: &str,
        url: String,
        requesting_user: &ConnectedUser,
    ) -> RsResult<SourceRead> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;

        let request = RsRequest {
            url,
            ..Default::default()
        };
        let source = SourceRead::Request(request);

        Ok(source)
    }

    pub async fn url_to_reader(
        &self,
        library_id: &str,
        url: String,
        requesting_user: &ConnectedUser,
    ) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
        let request = RsRequest {
            url,
            ..Default::default()
        };
        self.request_to_reader(library_id, request, requesting_user)
            .await
    }

    pub async fn url_to_bufer(
        &self,
        library_id: &str,
        url: String,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<u8>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let mut reader = self.url_to_reader(library_id, url, requesting_user).await?;
        // Create a buffer to hold the data
        let mut buffer = Vec::new();

        // Read the entire file into the buffer
        reader.stream.read_to_end(&mut buffer).await?;

        Ok(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_role() {
        assert_eq!(LibraryRole::Read < LibraryRole::Write, true);
        assert_eq!(LibraryRole::Write < LibraryRole::Admin, true);
        assert_eq!(LibraryRole::None < LibraryRole::Read, true);
        assert_eq!(LibraryRole::Admin > LibraryRole::Write, true);
        assert_eq!(LibraryRole::Write > LibraryRole::Read, true);
        assert_eq!(LibraryRole::Read > LibraryRole::None, true);

        assert_eq!(LibraryRole::Read > LibraryRole::Write, false);
    }

    #[test]
    fn merged_progress_users_includes_requester_without_mappings() {
        assert_eq!(
            merged_progress_users(&[], "user-a"),
            HashSet::from(["user-a".to_string()])
        );
    }

    #[test]
    fn merged_progress_users_keeps_existing_mapping_expansion() {
        let mappings = vec![
            UserMapping {
                from: "user-a".to_string(),
                to: "user-b".to_string(),
            },
            UserMapping {
                from: "user-c".to_string(),
                to: "user-b".to_string(),
            },
            UserMapping {
                from: "unrelated-a".to_string(),
                to: "unrelated-b".to_string(),
            },
        ];

        assert_eq!(
            merged_progress_users(&mappings, "user-a"),
            HashSet::from([
                "user-a".to_string(),
                "user-b".to_string(),
                "user-c".to_string(),
            ])
        );
    }

    #[test]
    fn library_reads_expose_only_password_protection_state() {
        let library = ServerLibrary {
            password: Some("do-not-serialize".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_value(ServerLibraryForRead::from(library)).unwrap();

        assert_eq!(json["passwordProtected"], true);
        assert!(json.get("password").is_none());
        assert!(json.get("password_protected").is_none());
    }

    #[test]
    fn ordinary_library_updates_reject_password_fields() {
        let result = serde_json::from_value::<ServerLibraryForUpdate>(serde_json::json!({
            "name": "Renamed",
            "password": "must-use-the-encryption-endpoint"
        }));

        assert!(result.is_err());
    }

    #[test]
    fn ordinary_library_updates_keep_ignoring_unrelated_fields() {
        let result = serde_json::from_value::<ServerLibraryForUpdate>(serde_json::json!({
            "id": "library-1",
            "name": "Renamed",
            "passwordProtected": true
        }));

        assert!(result.is_ok());
        assert_eq!(result.unwrap().name.as_deref(), Some("Renamed"));
    }

    #[test]
    fn library_updates_accept_a_library_as_it_was_read() {
        let library = ServerLibrary {
            id: "library-1".to_string(),
            settings: ServerLibrarySettings {
                embeddings: Some(true),
                embeddings_paused: Some(true),
                max_streams: Some(2),
                ..Default::default()
            },
            ..Default::default()
        };
        let read = serde_json::to_value(ServerLibraryForRead::from(library)).unwrap();

        let update = serde_json::from_value::<ServerLibraryForUpdate>(read).unwrap();
        let settings = update.settings.unwrap();
        assert_eq!(settings.embeddings, Some(Some(true)));
        assert_eq!(settings.max_streams, Some(Some(2)));
        assert_eq!(settings.embeddings_paused, None);
    }

    #[test]
    fn library_updates_refuse_unknown_settings() {
        let result = serde_json::from_value::<ServerLibraryForUpdate>(serde_json::json!({
            "settings": { "maxStream": 2 }
        }));

        assert!(result.is_err());
    }
}
