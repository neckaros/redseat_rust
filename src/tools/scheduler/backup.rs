use crate::domain::backup::BackupErrorExt;
use crate::domain::backup::BackupForUpdate;
use crate::domain::backup::BackupProcessStatusExt;
use crate::domain::backup::{
    Backup, BackupError, BackupFile, BackupFileProgress, BackupProcessStatus,
};
use crate::domain::deleted;
use crate::domain::movie::Movie;
use crate::domain::serie::{Serie, SerieStatus};
use crate::error::RsError;
use crate::model::backup_crypt::backup_key_id;
use crate::model::backups::{backup_media_version_key, backup_source_matches};
use crate::model::deleted::DeletedQuery;
use crate::model::episodes::{EpisodeForUpdate, EpisodeQuery};
use crate::model::library_crypt::FileKeys;
use crate::model::movies::MovieQuery;
use crate::model::series::SerieForUpdate;
use crate::model::store::sql::backups::BackupMediaState;
use crate::model::store::sql::library::medias::MediaBackup;
use crate::plugins::sources::path_provider::PathProvider;
use crate::server::get_server_file_path_array;
use crate::tools::clock::{Clock, now};
use crate::{
    domain::library,
    error::RsResult,
    model::{ModelController, series::SerieQuery, users::ConnectedUser},
    plugins::sources::Source,
    tools::{
        clock::UtcDate,
        log::{log_error, log_info},
    },
};
use axum::{Error, async_trait};
use chrono::DateTime;
use futures::FutureExt;
use human_bytes::human_bytes;
use nanoid::nanoid;
use rs_plugin_common_interfaces::ElementType;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, future::Future, panic::AssertUnwindSafe};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{RsSchedulerTask, RsSchedulerWhen, RsTaskType};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct BackupTask {
    pub specific_backup: Option<String>,
}

#[async_trait]
impl RsSchedulerTask for BackupTask {
    async fn execute(&self, mc: ModelController) -> RsResult<()> {
        let connected_user = &ConnectedUser::ServerAdmin;
        let backups = mc.get_backups(&connected_user).await?;
        let backups = if let Some(specific_backup) = &self.specific_backup {
            backups
                .into_iter()
                .filter(|l| &l.id == specific_backup)
                .collect()
        } else {
            backups
        };

        if let Some(specific_backup) = &self.specific_backup {
            if backups.is_empty() {
                return Err(RsError::BackupProcessNotFound(specific_backup.clone()));
            }
        }

        // The backups with files sent before a change of protection that ended meanwhile.
        let mut again = Vec::new();
        for backup in backups {
            // Its files are to come from there.
            let restored =
                || (backup.library.as_deref()).is_some_and(|id| mc.restores.is_waiting(id));
            let waits = || {
                log_info(
                    crate::tools::log::LogServiceType::Scheduler,
                    format!("Backup {} waits for its library to be restored", backup.id),
                )
            };
            if restored() {
                waits();
                continue;
            }
            if !mc.try_start_backup(&backup).await {
                log_info(
                    crate::tools::log::LogServiceType::Scheduler,
                    format!("Backup {} is already in progress", backup.id),
                );
                continue;
            }
            // A restore that started meanwhile didn't see this backup, or refused to start.
            if restored() {
                waits();
                mc.set_backup_status(BackupProcessStatus::new_from_backup_done(&backup))
                    .await?;
                continue;
            }
            // As it is now: the backups before this one may have taken days.
            let backup = match mc.current_backup(&backup.id).await {
                Ok(backup) => backup,
                // Deleted meanwhile.
                Err(error) => {
                    log_error(
                        crate::tools::log::LogServiceType::Scheduler,
                        format!("Backup {} can't start: {error}", backup.id),
                    );
                    let status = BackupProcessStatus::new_from_backup_error(&backup);
                    mc.set_backup_status(status).await?;
                    continue;
                }
            };

            let secret = match &backup.library {
                Some(library_id) => library_secret(&mc, library_id).await,
                None => None,
            };
            let result = catch_backup_panic(&backup.id, async {
                if let Some(library_id) = &backup.library {
                    let mut backup_files_infos = mc
                        .get_backup_files_infos(&backup.id, &ConnectedUser::ServerAdmin)
                        .await?;
                    let library =
                        mc.get_internal_library(library_id)
                            .await?
                            .ok_or(RsError::Error(format!(
                                "Unable to find library {} for backup {}",
                                library_id, backup.id
                            )))?;

                    let mut medias = None;
                    if library.source != "virtual" {
                        let backed_up = mc.get_backup_media_states(&backup.id, library_id).await?;
                        let media_query = backup.filter.clone().unwrap_or_default();
                        let key = mc.backup_key(&backup).await?;
                        let pending = pending_backup_medias(
                            mc.get_medias_to_backup(
                                library_id,
                                media_query,
                                &ConnectedUser::ServerAdmin,
                            )
                            .await?,
                            &backed_up,
                            key.as_ref().map(backup_key_id).as_deref(),
                        );
                        let mut sending = SentMedias::of(&pending);
                        log_info(
                            crate::tools::log::LogServiceType::Scheduler,
                            format!(
                                "Backing up {} medias for size of {} from library {} ({} to encrypt again)",
                                sending.total,
                                human_bytes(sending.total_size as f64),
                                library_id,
                                pending.with_other_key.len(),
                            ),
                        );
                        let deleted = mc
                            .get_deleted(
                                library_id,
                                DeletedQuery {
                                    after: backup.last,
                                    kind: Some(ElementType::Media),
                                    ..Default::default()
                                },
                                &ConnectedUser::ServerAdmin,
                            )
                            .await?;
                        for delete in deleted {
                            if let Some(backup_file) =
                                backed_up.iter().find(|x| x.file == delete.id)
                            {
                                let deleted_count = mc
                                    .remove_backup_files_for_media(
                                        &backup.id,
                                        &backup_file.file,
                                        None,
                                        None,
                                        &ConnectedUser::ServerAdmin,
                                    )
                                    .await?;
                                log_info(
                                    crate::tools::log::LogServiceType::Scheduler,
                                    format!(
                                        "Deleted {} files from backup: {}",
                                        deleted_count, backup_file.file
                                    ),
                                );
                            }
                        }
                        sending
                            .send(&mc, &backup, library_id, pending.changed)
                            .await?;
                        medias = Some((sending, pending.with_other_key));

                        backup_files_infos = mc
                            .get_backup_files_infos(&backup.id, &ConnectedUser::ServerAdmin)
                            .await?;
                    }

                    let package = send_library_package(&mc, &backup.id, library_id).await?;
                    let bakcup_update = BackupForUpdate {
                        size: backup_files_infos.size,
                        last: Some(now().timestamp_millis()),
                        ..Default::default()
                    };
                    mc.update_backup(&backup.id, bakcup_update, &ConnectedUser::ServerAdmin)
                        .await?;
                    // Last, as it may be the whole backup: what is new is safe by then.
                    if let Some((mut sending, medias)) = medias.filter(|(_, m)| !m.is_empty()) {
                        sending.package = Some(package);
                        sending.send(&mc, &backup, library_id, medias).await?;
                        // The key these files were stored with may be newer than the package.
                        send_library_package(&mc, &backup.id, library_id).await?;
                    }
                } else {
                    let message = BackupProcessStatus::new_from_backup(&backup, 2, 0, 0, 0);
                    mc.set_backup_status(message).await?;

                    let database_snapshot = mc.create_database_snapshot(None).await?;
                    mc.upload_backup_path(
                        &backup.id,
                        "db",
                        database_snapshot.path().to_path_buf(),
                        format!("db-{}", now().format("%Y%m%d%H%M")),
                        None,
                    )
                    .await?;

                    let message = BackupProcessStatus::new_from_backup(&backup, 2, 1, 0, 0);
                    mc.set_backup_status(message).await?;

                    let server_db_path = get_server_file_path_array(vec!["config.json"])
                        .await
                        .map_err(|_| {
                            RsError::Error("Unable to get config.json path for backup".to_string())
                        })?;
                    mc.upload_backup_path(
                        &backup.id,
                        "config",
                        server_db_path,
                        format!("config-{}", now().format("%Y%m%d%H%M")),
                        None,
                    )
                    .await?;

                    let backup_files_infos = mc
                        .get_backup_files_infos(&backup.id, &ConnectedUser::ServerAdmin)
                        .await?;
                    mc.update_backup(
                        &backup.id,
                        BackupForUpdate {
                            size: backup_files_infos.size,
                            last: Some(now().timestamp_millis()),
                            ..Default::default()
                        },
                        &ConnectedUser::ServerAdmin,
                    )
                    .await?;
                }

                let removed = mc
                    .prune_backup_versions(&mc.current_backup(&backup.id).await?)
                    .await?;
                log_info(
                    crate::tools::log::LogServiceType::Scheduler,
                    format!(
                        "Backup {} removed {} obsolete file versions",
                        backup.id, removed
                    ),
                );
                let backup_files_infos = mc
                    .get_backup_files_infos(&backup.id, &ConnectedUser::ServerAdmin)
                    .await?;
                mc.update_backup(
                    &backup.id,
                    BackupForUpdate {
                        size: backup_files_infos.size,
                        ..Default::default()
                    },
                    &ConnectedUser::ServerAdmin,
                )
                .await?;

                Ok(())
            })
            .await;

            match result {
                Ok(()) => {
                    mc.set_backup_status(BackupProcessStatus::new_from_backup_done(&backup))
                        .await?;
                    if let Some(library_id) = &backup.library {
                        if protection_changed(&secret, &library_secret(&mc, library_id).await) {
                            again.push(backup.id.clone());
                        }
                    }
                }
                Err(error) => {
                    mc.set_backup_status(BackupProcessStatus::new_from_backup_error(&backup))
                        .await?;
                    return Err(error);
                }
            }
        }

        log_info(
            crate::tools::log::LogServiceType::Scheduler,
            "Backed up all configured targets".to_string(),
        );
        // Last: a task asked for again takes the place of the one that runs.
        for backup in again {
            let task = BackupTask {
                specific_backup: Some(backup),
            };
            (mc.scheduler)
                .add(RsTaskType::Backup, RsSchedulerWhen::At(0), task)
                .await?;
        }
        Ok(())
    }
}

/// Whether the protection of a library ended being turned on or off during a backup: the
/// files sent before are not read with the key it has now.
fn protection_changed(before: &Option<String>, now: &Option<String>) -> bool {
    let changing = |secret: &Option<String>| {
        (secret.as_deref())
            .is_some_and(|secret| FileKeys::parse(secret).is_ok_and(|keys| keys.change().is_some()))
    };
    !changing(now) && (changing(before) || before.is_some() != now.is_some())
}

async fn catch_backup_panic<F>(backup_id: &str, run: F) -> RsResult<()>
where
    F: Future<Output = RsResult<()>>,
{
    match AssertUnwindSafe(run).catch_unwind().await {
        Ok(result) => result,
        Err(_) => Err(RsError::Error(format!(
            "Backup {backup_id} stopped unexpectedly"
        ))),
    }
}

/// The medias a backup sends.
struct PendingMedias {
    /// New, or changed since they were sent.
    changed: Vec<MediaBackup>,
    /// The same as their file in the backup, which isn't encrypted with the key it has now: it
    /// is of the first version, or had another password or none.
    with_other_key: Vec<MediaBackup>,
}

fn pending_backup_medias(
    medias: Vec<MediaBackup>,
    backed_up: &[BackupMediaState],
    key: Option<&str>,
) -> PendingMedias {
    let latest_backups: HashMap<&str, &BackupMediaState> = backed_up
        .iter()
        .map(|file| (file.file.as_str(), file))
        .collect();

    let mut pending = PendingMedias {
        changed: Vec::new(),
        with_other_key: Vec::new(),
    };
    for media in medias {
        let source_hash = (media.source_hash.as_deref()).filter(|hash| !hash.is_empty());
        let same = source_hash.and_then(|source_hash| {
            (latest_backups.get(media.id.as_str()))
                .filter(|file| backup_source_matches(&file.source_hash, source_hash))
        });
        match same {
            None => pending.changed.push(media),
            Some(file) if file.key.as_deref() != key => pending.with_other_key.push(media),
            Some(_) => {}
        }
    }
    pending
}

/// How far the medias of a backup are.
struct SentMedias {
    total: u64,
    total_size: u64,
    current: u64,
    done_size: u64,
    /// The key of the library in the package this run sent, once it did.
    package: Option<Option<String>>,
}

impl SentMedias {
    fn of(pending: &PendingMedias) -> Self {
        let medias = || pending.changed.iter().chain(&pending.with_other_key);
        Self {
            total: medias().count() as u64,
            total_size: medias().filter_map(|media| media.size).sum(),
            current: 0,
            done_size: 0,
            package: None,
        }
    }

    /// Sends medias. One that fails is noted in the errors of the backup, and the next ones
    /// are sent.
    async fn send(
        &mut self,
        mc: &ModelController,
        backup: &Backup,
        library_id: &str,
        medias: Vec<MediaBackup>,
    ) -> RsResult<()> {
        for backup_media in medias {
            // As it is now; a backup deleted meanwhile ends here.
            let backup = &mc.current_backup(&backup.id).await?;
            self.current += 1;
            let message = BackupProcessStatus::new_from_backup(
                backup,
                self.total,
                self.current,
                self.total_size,
                self.done_size,
            );
            mc.set_backup_status(message).await?;
            log_info(
                crate::tools::log::LogServiceType::Scheduler,
                format!(
                    "Backing up library {} file: {} ({})",
                    library_id,
                    backup_media.id,
                    human_bytes(backup_media.size.unwrap_or(0) as f64)
                ),
            );

            let sent = backup_file(&backup_media, backup, library_id, mc).await;
            // The former file goes now only when the package opens the new one: a run that
            // stops before the next package leaves a backup that can be restored.
            if sent.is_ok() && self.package == Some(library_secret(mc, library_id).await) {
                mc.prune_backup_file_versions(backup, &backup_media.id)
                    .await?;
            }
            if let Err(e) = sent {
                log_error(
                    crate::tools::log::LogServiceType::Scheduler,
                    format!(
                        "Backing up library {} file {} failed with error: {}",
                        library_id, backup_media.id, e
                    ),
                );
                let error = BackupError::new(
                    backup.id.clone(),
                    library_id.to_string(),
                    backup_media.id.clone(),
                    e,
                );
                mc.add_backup_error(error, &ConnectedUser::ServerAdmin)
                    .await?;
            }
            self.done_size += backup_media.size.unwrap_or(0);
            log_info(
                crate::tools::log::LogServiceType::Scheduler,
                format!(
                    "Remaining backup size: {}",
                    self.total_size - self.done_size
                ),
            );
        }
        Ok(())
    }
}

/// Sends the package that restores a library as it is now, with its key: after the medias,
/// whose files may have been stored with a key it got meanwhile. Not sent when it is the same
/// as the last one. Gives the key it has.
async fn send_library_package(
    mc: &ModelController,
    backup_id: &str,
    library_id: &str,
) -> RsResult<Option<String>> {
    let snapshot = mc.create_database_snapshot(Some(library_id)).await?;
    let library = (mc.get_internal_library(library_id).await?).ok_or_else(|| {
        RsError::Error(format!(
            "Unable to find library {library_id} for backup {backup_id}"
        ))
    })?;
    let secret = library.password.clone();
    mc.upload_backup_path(
        backup_id,
        "db",
        snapshot.path().to_path_buf(),
        format!("db-{}", now().format("%Y%m%d%H%M")),
        Some(library),
    )
    .await?;
    Ok(secret)
}

async fn backup_file(
    backup_media: &MediaBackup,
    backup: &Backup,
    library_id: &str,
    mc: &ModelController,
) -> RsResult<BackupFile> {
    let id = nanoid!();
    let secret = library_secret(mc, library_id).await;
    let mut backedup = mc
        .upload_backup_media(
            &backup.id,
            library_id,
            &backup_media.id,
            Some(id),
            &ConnectedUser::ServerAdmin,
        )
        .await?;
    // Sent as it is stored. When the protection of the library changed meanwhile, the next
    // backup sends it again; a change only ends while nobody holds the library.
    let gate = mc.library_encryption_gate(library_id).await;
    let _held = gate.read().await;
    if library_secret(mc, library_id).await != secret {
        backedup.sourcehash = backup_media_version_key(None, &backedup.id);
    }
    mc.add_backup_file(backedup.clone(), &ConnectedUser::ServerAdmin)
        .await?;

    Ok(backedup)
}

/// The key of a library the server protects, and how far a change of its protection is.
async fn library_secret(mc: &ModelController, library_id: &str) -> Option<String> {
    (mc.cache_get_library(library_id).await).and_then(|library| library.password)
}

#[cfg(test)]
mod tests {
    use super::{catch_backup_panic, pending_backup_medias, protection_changed};
    use crate::model::library_crypt::FileKeys;
    use crate::model::store::sql::backups::BackupMediaState;
    use crate::model::store::sql::library::medias::MediaBackup;

    #[test]
    fn selects_only_missing_and_content_changed_media_for_backup() {
        let medias = vec![
            MediaBackup {
                id: "current".to_string(),
                name: "current".to_string(),
                size: None,
                source_hash: Some("same-hash".to_string()),
            },
            MediaBackup {
                id: "changed".to_string(),
                name: "changed".to_string(),
                size: None,
                source_hash: Some("new-hash".to_string()),
            },
            MediaBackup {
                id: "missing".to_string(),
                name: "missing".to_string(),
                size: None,
                source_hash: Some("missing-hash".to_string()),
            },
            MediaBackup {
                id: "unhashed".to_string(),
                name: "unhashed".to_string(),
                size: None,
                source_hash: None,
            },
        ];
        let backups = |key: Option<&str>| {
            [
                ("current", "version:same-hash:backup-id"),
                ("changed", "old-hash"),
            ]
            .map(|(file, source_hash)| BackupMediaState {
                file: file.to_string(),
                source_hash: source_hash.to_string(),
                key: key.map(str::to_string),
            })
        };
        let ids = |medias: Vec<MediaBackup>| -> Vec<String> {
            medias.into_iter().map(|media| media.id).collect()
        };
        for key in [None, Some("key")] {
            let pending = pending_backup_medias(medias.clone(), &backups(key), key);
            assert_eq!(ids(pending.changed), ["changed", "missing", "unhashed"]);
            assert!(pending.with_other_key.is_empty());
        }
        // Of the first version, or sent with another password.
        for key in [None, Some("former")] {
            let pending = pending_backup_medias(medias.clone(), &backups(key), Some("key"));
            assert_eq!(ids(pending.changed), ["changed", "missing", "unhashed"]);
            assert_eq!(ids(pending.with_other_key), ["current"]);
        }
    }

    #[test]
    fn a_backup_is_made_again_when_a_change_of_protection_ended_meanwhile() {
        let stored = |keys: &FileKeys| Some(keys.stored().unwrap());
        let on = FileKeys::turned_on().unwrap();
        let done = on.clone().done().unwrap();
        let off = done.clone().turned(false).unwrap();
        let (on, done, off) = (stored(&on), stored(&done), stored(&off));
        // The files of the first version are still read once they are converted.
        let first = FileKeys::generate(Some("password".to_string())).unwrap();
        let second = first.clone().done().unwrap();
        let (first, second) = (stored(&first), stored(&second));
        assert!(!protection_changed(&first, &second));
        for (before, now) in [(&on, &done), (&None, &done), (&off, &None)] {
            assert!(protection_changed(before, now));
        }
        // Both kinds of files are read with the key of a change that isn't done.
        for (before, now) in [(&None, &on), (&done, &off), (&done, &done), (&None, &None)] {
            assert!(!protection_changed(before, now));
        }
    }

    #[tokio::test]
    async fn converts_backup_panics_to_errors() {
        let result = catch_backup_panic("backup-1", async {
            panic!("provider panic");
            #[allow(unreachable_code)]
            Ok(())
        })
        .await;

        assert!(matches!(
            result,
            Err(crate::error::RsError::Error(message))
                if message == "Backup backup-1 stopped unexpectedly"
        ));
    }
}
