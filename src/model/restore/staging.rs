//! A server restored: its database, its identity and its plugins, prepared in a folder beside
//! those in use. They take their place when the server starts ([`apply_staged_server`]), before
//! anything is opened.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use futures::TryStreamExt;
use rusqlite::params;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rusqlite::Connection;

use super::{Found, FoundKeys, RestorePhase, failed, log_restore, open_stored, read_files, reason};
use crate::{
    domain::backup::{BackupFileKind, RestoreFailure},
    error::{RsError, RsResult},
    model::{
        ModelController,
        backup_crypt::FoundFile,
        store::sql::{DATABASE_VERSION, migrate_database},
        users::{ServerUser, UserRole},
    },
    plugins::{get_plugin_fodler, sources::Source},
    server::ServerConfig,
    tools::{
        http_tools::download_latest_wasm,
        log::{LogServiceType, log_error},
    },
};

/// What is ready to take its place at the next start, and the same being prepared.
const READY: &str = "restored";
const PREPARED: &str = "restored.partial";
const DATABASE: &str = "database.db";
/// There when the server was stopped in the middle of a write.
const DATABASE_JOURNAL: &str = "database.db-journal";
const CONFIG: &str = "config.json";
/// What the server had is kept under this name, until another restore.
const KEPT: &str = "before-restore";
/// What direct HTTPS has for the former identity: asked again to the cloud for the new one.
const IDENTITY_FILES: [&str; 4] = [
    "direct_https.json",
    "direct_cert_chain.pem",
    "direct_cert_key.pem",
    "direct_pending_keys.json",
];

/// The place of a backup.
pub(super) struct Place<'a> {
    pub storage: &'a dyn Source,
    pub keys: &'a FoundKeys,
    pub paths: &'a [String],
}

/// A file of the backup, to open once it is known to be the newest.
struct Newest {
    path: String,
    added: i64,
}

impl ModelController {
    /// Prepares what the server starts again with, from the newest files of its backup. The
    /// server itself is left as it is. `config` is the one of this server.
    pub(super) async fn stage_server(
        &self,
        found: Place<'_>,
        folder: &Path,
        mut config: ServerConfig,
        copy: bool,
        admin: Option<ServerUser>,
    ) -> RsResult<()> {
        if !self.store.get_libraries().await?.is_empty() {
            return Err(failed(
                RestoreFailure::AlreadyThere,
                "This server has libraries: a server is only restored on a new one",
            ));
        }
        let (mut database, mut saved_config) = (None::<Newest>, None::<Newest>);
        {
            let files = read_files(self, found.storage, found.keys, found.paths);
            let mut files = std::pin::pin!(files);
            while let Some(file) = files.try_next().await? {
                self.change_restore(&None, |status| status.current += 1);
                let Some((path, Found::File(file))) = file else {
                    continue;
                };
                let newest = match file.infos.kind {
                    BackupFileKind::Database => &mut database,
                    BackupFileKind::Config => &mut saved_config,
                    _ => continue,
                };
                let added = file.infos.added;
                if newest.as_ref().is_none_or(|newest| newest.added < added) {
                    *newest = Some(Newest { path, added });
                }
            }
        }
        let database = database.ok_or_else(|| {
            failed(
                RestoreFailure::NothingFound,
                "The backup has no database of a server",
            )
        })?;

        self.restore_phase(&None, RestorePhase::Database, 0);
        let prepared = folder.join(PREPARED);
        remove_folder(&prepared)?;
        fs::create_dir_all(&prepared)?;
        let file = prepared.join(DATABASE);
        let mut plain = (self.open_found(&found, &database.path).await?).plain;
        let mut writer = tokio::fs::File::create(&file).await?;
        tokio::io::copy(&mut plain, &mut writer).await?;
        writer.shutdown().await?;
        writer.sync_all().await?;
        drop(writer);
        let plugins = prepare_database(&file, database.added, copy, admin).await?;

        if !copy {
            match saved_config {
                Some(saved) => {
                    let mut text = String::new();
                    (self.open_found(&found, &saved.path).await?)
                        .plain
                        .read_to_string(&mut text)
                        .await?;
                    let saved: ServerConfig = serde_json::from_str(&text)?;
                    // Who the server is, not how this machine is reached.
                    config.id = saved.id;
                    config.token = saved.token;
                    config.redseat_home = saved.redseat_home;
                    fs::write(prepared.join(CONFIG), serde_json::to_string(&config)?)?;
                }
                None => log_restore("no configuration, the server keeps its identity".to_string()),
            }
        }
        self.install_plugins(plugins).await?;

        let ready = folder.join(READY);
        remove_folder(&ready)?;
        fs::rename(&prepared, &ready)?;
        Ok(())
    }

    async fn open_found(&self, found: &Place<'_>, path: &str) -> RsResult<Box<FoundFile>> {
        if let Some(stored) = open_stored(self, found.storage, path, None).await? {
            if let Found::File(file) = found.keys.read(stored).await? {
                return Ok(file);
            }
        }
        Err(RsError::Error(
            "A file of the backup is no longer there".to_string(),
        ))
    }

    /// Gives the plugins of the restored server their files, which a backup doesn't have: the
    /// one of the same plugin here, or the last release of its repository. Those that have
    /// neither are to be added again by an admin.
    async fn install_plugins(&self, plugins: Vec<PluginRow>) -> RsResult<()> {
        let folder = get_plugin_fodler().await?;
        for plugin in plugins {
            let target = folder.join(&plugin.path);
            if target.exists() {
                continue;
            }
            let same: Option<PathBuf> = (self.plugin_manager.plugins.read().await.iter())
                .find(|loaded| loaded.infos.name == plugin.name && loaded.path.is_file())
                .map(|loaded| loaded.path.clone());
            let installed = match (&same, &plugin.repo) {
                (Some(same), _) => (tokio::fs::copy(same, &target).await)
                    .map(|_| ())
                    .map_err(RsError::from),
                (None, Some(repo)) => {
                    let folder = folder.to_string_lossy();
                    (download_latest_wasm(repo, &folder, Some(&plugin.path)).await).map(|_| ())
                }
                (None, None) => Err(RsError::Error("it has no repository".to_string())),
            };
            match installed {
                Ok(()) => log_restore(format!("plugin {} installed", plugin.name)),
                Err(error) => log_error(
                    LogServiceType::Plugin,
                    format!(
                        "Plugin {} is to be added again: {}",
                        plugin.name,
                        reason(&error)
                    ),
                ),
            }
        }
        Ok(())
    }
}

/// A plugin of the restored server that is a file.
struct PluginRow {
    name: String,
    path: String,
    repo: Option<String>,
}

/// Checks the database of a server, brings it to the version of this one and changes what
/// isn't the same here: its libraries are to restore, as the server knew them at `saved`.
async fn prepare_database(
    file: &Path,
    saved: i64,
    copy: bool,
    admin: Option<ServerUser>,
) -> RsResult<Vec<PluginRow>> {
    let database = (Connection::open(file).await).map_err(crate::model::error::Error::from)?;
    let version: usize = (database)
        .call(|conn| {
            let check: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
            let version = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            // An empty file is a database too.
            if check != "ok" || version == 0 {
                return Err(rusqlite::Error::InvalidQuery.into());
            }
            Ok(version)
        })
        .await
        .map_err(|error| RsError::Error(format!("The database saved is damaged: {error}")))?;
    if version > DATABASE_VERSION {
        return Err(failed(
            RestoreFailure::NewerServer,
            "The backup is of a newer version of the server: update this one first",
        ));
    }
    migrate_database(&database).await?;
    let plugins = database
        .call(move |conn| {
            let changes = conn.transaction()?;
            changes.execute("DELETE FROM Libraries_Restores", [])?;
            changes.execute(
                "INSERT INTO Libraries_Restores (library, saved) SELECT id, ? FROM Libraries",
                [saved],
            )?;
            // Never a server its admin can't open.
            if let Some(admin) = admin {
                changes.execute(
                    "INSERT INTO Users (id, name, role, preferences) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (id) DO UPDATE SET role = excluded.role",
                    params![admin.id, admin.name, UserRole::Admin, admin.preferences],
                )?;
            }
            if copy {
                changes.execute("UPDATE Backups SET schedule = NULL", [])?;
            }
            changes.commit()?;
            let mut query = conn.prepare("SELECT name, path, repo FROM plugins")?;
            let plugins = query.query_map([], |row| {
                Ok(PluginRow {
                    name: row.get(0)?,
                    path: row.get(1)?,
                    repo: row.get(2)?,
                })
            })?;
            Ok(plugins.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .map_err(crate::model::error::Error::from)?;
    (database.close().await).map_err(crate::model::error::Error::from)?;
    // The others are in the server, or sites of gallery-dl.
    Ok((plugins.into_iter())
        .filter(|plugin| {
            let name = Path::new(&plugin.path).file_name();
            plugin.path.ends_with(".wasm") && name.is_some_and(|name| *name == *plugin.path)
        })
        .collect())
}

fn remove_folder(folder: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(folder) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Gives a restored server its database and its identity, when some are ready. Called before
/// they are opened. Stopped midway, the next start goes on.
pub fn apply_staged_server(folder: &Path) -> std::io::Result<bool> {
    let ready = folder.join(READY);
    if !ready.is_dir() {
        return Ok(false);
    }
    let databases = folder.join("dbs");
    fs::create_dir_all(&databases)?;
    replace(&ready, &databases, DATABASE, &[DATABASE_JOURNAL])?;
    replace(&ready, folder, CONFIG, &IDENTITY_FILES)?;
    remove_folder(&ready)?;
    Ok(true)
}

/// Gives `name` in `folder` the file of this name that is ready, if there is one. The one it
/// had is put aside, and `with` that goes with it. All are back when it fails: a server never
/// starts without its database.
fn replace(ready: &Path, folder: &Path, name: &str, with: &[&str]) -> std::io::Result<()> {
    let file = ready.join(name);
    if !file.exists() {
        return Ok(());
    }
    let kept = |name: &str| folder.join(format!("{KEPT}-{name}"));
    let mut moved = Vec::new();
    let mut replaced = Ok(());
    for former in with.iter().copied().chain([name]) {
        match fs::rename(folder.join(former), kept(former)) {
            Ok(()) => moved.push(former),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                replaced = Err(error);
                break;
            }
        }
    }
    let replaced = replaced.and_then(|()| fs::rename(&file, folder.join(name)));
    if replaced.is_err() {
        for former in moved.into_iter().rev() {
            fs::rename(kept(former), folder.join(former))?;
        }
    }
    replaced
}
