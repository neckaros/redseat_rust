use nanoid::nanoid;

pub use rs_plugin_common_interfaces::domain::backup::{
    Backup, BackupError, BackupFile, BackupFileInfos, BackupFileKind, BackupFileProgress,
    BackupForAdd, BackupForUpdate, BackupMessage, BackupProcessStatus, BackupRestoreRequest,
    BackupStatus, BackupWithStatus, RestoreFailure, RestorePhase, RestoreStatus,
};

use crate::{error::RsError, tools::clock::now};

/// Backup errors recorded now, with a new id.
pub trait BackupErrorExt {
    fn new(backup: String, library: String, file: String, error: RsError) -> BackupError {
        BackupError {
            id: nanoid!(),
            backup,
            library,
            file,
            date: now().timestamp_millis(),
            error: error.to_string(),
        }
    }
}

impl BackupErrorExt for BackupError {}

/// Status of a backup in progress, dated now.
pub trait BackupProcessStatusExt {
    fn new_from_backup(
        backup: &Backup,
        total: u64,
        current: u64,
        total_size: u64,
        current_size: u64,
    ) -> BackupProcessStatus {
        BackupProcessStatus::new_from_backup_at(
            backup,
            now().timestamp_millis(),
            total,
            current,
            total_size,
            current_size,
        )
    }
}

impl BackupProcessStatusExt for BackupProcessStatus {}
