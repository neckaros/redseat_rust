use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

use nanoid::nanoid;
use rs_plugin_common_interfaces::CredentialType;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::{
    domain::{
        ElementAction,
        credential::Credential,
        library::{LibraryMessage, LibrarySignIn, ServerLibrary, ServerLibraryForRead},
        plugin::Plugin,
    },
    plugins::{
        credentials::{CredentialRefusal, fingerprint},
        sources::error::SourcesError,
    },
    tools::log::{LogServiceType, log_error},
};

use super::{
    ModelController,
    blockers::sign_in_key,
    error::Result,
    plugins::PluginQuery,
    users::{ConnectedUser, UserRole},
};

/// The libraries whose plugins have a refused credential (library id -> its plugins
/// to sign in again), what a library's `signIn` says. Kept in memory: libraries are
/// read often, credentials refused rarely.
#[derive(Debug, Clone, Default)]
pub struct LibrarySignIns {
    libraries: Arc<RwLock<HashMap<String, Vec<LibrarySignIn>>>>,
    /// Held by a credential change, a refusal stored and a refresh of these lists, from
    /// their reads to their writes: an older read never replaces a newer one, and a
    /// refusal is never stored over a credential changed meanwhile.
    pub(super) changes: Arc<tokio::sync::Mutex<()>>,
}

impl LibrarySignIns {
    /// The plugins of the library to sign in again.
    pub fn of(&self, library: &str) -> Vec<LibrarySignIn> {
        self.libraries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(library)
            .cloned()
            .unwrap_or_default()
    }

    /// Replaces them all: the libraries whose list changed.
    fn replace(&self, sign_ins: HashMap<String, Vec<LibrarySignIn>>) -> Vec<String> {
        let mut current = self.libraries.write().unwrap_or_else(|e| e.into_inner());
        let mut changed: Vec<String> = current
            .keys()
            .chain(sign_ins.keys())
            .filter(|library| current.get(*library) != sign_ins.get(*library))
            .cloned()
            .collect();
        changed.sort();
        changed.dedup();
        *current = sign_ins;
        changed
    }
}

/// For each library, its plugins whose credential was refused: those enabled for it
/// (the plugin's credential), and the plugin storing its files (the library's).
fn library_sign_ins(
    plugins: &[Plugin],
    credentials: &[Credential],
    libraries: &[ServerLibrary],
) -> HashMap<String, Vec<LibrarySignIn>> {
    let refused_since = |credential: Option<&String>| {
        credentials
            .iter()
            .find(|found| Some(&found.id) == credential)
            .and_then(|found| found.refused)
    };
    let mut sign_ins: HashMap<String, Vec<LibrarySignIn>> = HashMap::new();
    let mut add = |library: &str, plugin: &str, name: &str, since: i64| {
        let list = sign_ins.entry(library.to_string()).or_default();
        if !list.iter().any(|sign_in| sign_in.plugin == plugin) {
            list.push(LibrarySignIn {
                plugin: plugin.to_string(),
                name: name.to_string(),
                since,
            });
        }
    };
    for plugin in plugins {
        if let Some(since) = refused_since(plugin.credential.as_ref()) {
            for library in &plugin.libraries {
                add(library, &plugin.id, &plugin.name, since);
            }
        }
    }
    for library in libraries {
        let (Some(plugin), Some(since)) = (
            library.plugin.as_ref(),
            refused_since(library.credentials.as_ref()),
        ) else {
            continue;
        };
        let name = plugins
            .iter()
            .find(|found| &found.id == plugin)
            .map_or(plugin.as_str(), |found| found.name.as_str());
        add(&library.id, plugin, name, since);
    }
    for plugins in sign_ins.values_mut() {
        plugins.sort_by(|a, b| a.plugin.cmp(&b.plugin));
    }
    sign_ins
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CredentialForAdd {
    pub name: String,
    pub source: String,
    #[serde(rename = "type")]
    pub kind: CredentialType,
    pub login: Option<String>,
    pub password: Option<String>,
    pub settings: Value,
    pub user_ref: Option<String>,
    pub refresh_token: Option<String>,
    pub expires: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CredentialForUpdate {
    pub name: Option<String>,
    pub source: Option<String>,
    pub login: Option<String>,
    pub password: Option<String>,
    pub settings: Option<Value>,
    pub user_ref: Option<String>,
    pub refresh_token: Option<String>,
    pub expires: Option<i64>,
}

impl ModelController {
    pub async fn get_credentials_available(
        &self,
        requesting_user: &ConnectedUser,
    ) -> Result<HashMap<String, CredentialType>> {
        requesting_user.check_role(&UserRole::Admin)?;
        let mut all_types: HashMap<String, CredentialType> = HashMap::new();
        let all_plugins = &self.plugin_manager.plugins;
        for plugin in all_plugins.read().await.iter() {
            if let Some(cred_type) = plugin.infos.credential_kind.clone() {
                all_types.insert(format!("plugin:{}", plugin.filename.clone()), cred_type);
            }
        }
        Ok(all_types)
    }

    pub async fn get_credentials(
        &self,
        requesting_user: &ConnectedUser,
    ) -> Result<Vec<Credential>> {
        requesting_user.check_role(&UserRole::Admin)?;
        let credentials = self.store.get_credentials().await?;
        Ok(credentials)
    }

    pub async fn get_credential(
        &self,
        credential_id: String,
        requesting_user: &ConnectedUser,
    ) -> Result<Option<Credential>> {
        requesting_user.check_role(&UserRole::Admin)?;
        let credential = self.store.get_credential(&credential_id).await?;
        Ok(credential)
    }

    pub async fn add_credential(
        &self,
        credential: CredentialForAdd,
        requesting_user: &ConnectedUser,
    ) -> Result<Credential> {
        requesting_user.check_role(&UserRole::Admin)?;
        let credential = Credential {
            id: nanoid!(),
            name: credential.name,
            source: credential.source,
            kind: credential.kind,
            login: credential.login,
            password: credential.password,
            settings: credential.settings,
            user_ref: credential.user_ref,
            refresh_token: credential.refresh_token,
            expires: credential.expires,
            refused: None,
            refused_reason: None,
        };
        self.store.add_crendential(credential.clone()).await?;
        self.clear_plugin_convert_capabilities_cache(None).await;
        Ok(credential)
    }

    pub async fn update_credential(
        &self,
        credential_id: &str,
        update: CredentialForUpdate,
        requesting_user: &ConnectedUser,
    ) -> Result<Credential> {
        requesting_user.check_role(&UserRole::Admin)?;
        {
            let _changes = self.library_sign_ins.changes.lock().await;
            // Changed, so signed in again: the store clears the refusal too. Cleared in
            // memory first, so a call already made with the new value and refused stays so.
            self.plugin_manager.credential_refusals.clear(credential_id);
            self.store.update_credentials(credential_id, update).await?;
            self.refresh_library_sign_ins_locked().await;
        }
        // Signed in again: the sign-ins of the plugins using it are done, open or not,
        // and those met with it (a library's or a backup's credential too): a 401 of a
        // call made with the old value opens nothing.
        let plugins: Vec<String> = match self.store.get_plugins(PluginQuery::default()).await {
            Ok(plugins) => plugins
                .into_iter()
                .filter(|plugin| plugin.credential.as_deref() == Some(credential_id))
                .map(|plugin| sign_in_key(&plugin.id))
                .collect(),
            Err(_) => vec![],
        };
        let solved = self.blockers.credential_changed(credential_id, &plugins);
        self.restart_solved(solved);
        self.clear_plugin_convert_capabilities_cache(None).await;
        let credential = self.store.get_credential(credential_id).await?.ok_or(
            SourcesError::UnableToFindCredentials(
                "nolib".to_string(),
                credential_id.to_string(),
                "update_credential".to_string(),
            ),
        )?;

        Ok(credential)
    }

    pub async fn remove_credential(
        &self,
        credential_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<Credential> {
        requesting_user.check_role(&UserRole::Admin)?;
        let credential = self.store.get_credential(&credential_id).await?.ok_or(
            SourcesError::UnableToFindCredentials(
                "nolib".to_string(),
                credential_id.to_string(),
                "update_credential".to_string(),
            ),
        )?;

        {
            let _changes = self.library_sign_ins.changes.lock().await;
            self.plugin_manager.credential_refusals.clear(credential_id);
            self.store
                .remove_credential(credential_id.to_string())
                .await?;
            if let Err(error) =
                crate::tools::gallery_dl::credentials::remove_cookies(credential_id).await
            {
                log_error(
                    LogServiceType::Plugin,
                    format!(
                        "Unable to delete the gallery-dl cookies of {credential_id}: {error:#}"
                    ),
                );
            }
            self.refresh_library_sign_ins_locked().await;
        }
        self.clear_plugin_convert_capabilities_cache(None).await;
        Ok(credential)
    }

    /// The credentials are signed in again without being changed (a site session
    /// signing in their plugins, `set_site_session`): their refusal is cleared in the
    /// store, and the libraries' sign-ins read again. Their refusal in memory is cleared
    /// before, with the blockers' lock (`Blockers::session_signed_in`); a refusal stored
    /// meanwhile is of a call that met it before, cleared here too.
    ///
    /// The caller holds `library_sign_ins.changes`: from the clear in memory to this one,
    /// so a refusal met after the clear is written after this, never erased by it.
    pub(super) async fn clear_credential_refusals_locked(&self, credentials: &[String]) {
        if credentials.is_empty() {
            return;
        }
        for credential in credentials {
            if let Err(error) = self.store.clear_credential_refused(credential).await {
                log_error(
                    LogServiceType::Plugin,
                    format!(
                        "Unable to clear the refusal of the credential {credential}: {error:#}"
                    ),
                );
            }
        }
        self.refresh_library_sign_ins_locked().await;
    }

    /// Loads the credentials refused before and stores those plugins refuse from now
    /// on (see `plugins::credentials`).
    pub(super) async fn start_credential_refusals(&self) -> Result<()> {
        let refusals = self.plugin_manager.credential_refusals.clone();
        for credential in self.store.get_credentials().await? {
            if credential.refused.is_some() {
                refusals.set_refused(&credential.id, fingerprint(&credential));
            }
        }
        let (sender, mut refused) = mpsc::unbounded_channel();
        refusals.listen(sender);
        let mc = self.clone();
        tokio::spawn(async move {
            while let Some(refusal) = refused.recv().await {
                mc.record_credential_refusal(refusal).await;
            }
        });
        self.refresh_library_sign_ins().await;
        Ok(())
    }

    /// Stores a refusal and tells the libraries' readers (`library` event).
    async fn record_credential_refusal(&self, refusal: CredentialRefusal) {
        let _changes = self.library_sign_ins.changes.lock().await;
        // Changed meanwhile (signed in again already): cleared in memory, or the refusal
        // was of an older value than the one stored.
        let current = self.store.get_credential(&refusal.credential).await;
        let still = matches!(&current, Ok(Some(credential)) if fingerprint(credential) == refusal.fingerprint)
            && (self.plugin_manager.credential_refusals)
                .is_refused(&refusal.credential, refusal.fingerprint);
        if !still {
            return;
        }
        if let Err(error) = self
            .store
            .set_credential_refused(&refusal.credential, refusal.since, refusal.reason)
            .await
        {
            log_error(
                LogServiceType::Plugin,
                format!(
                    "Unable to store that {} refused credential {}: {error:#}",
                    refusal.plugin, refusal.credential
                ),
            );
        }
        self.refresh_library_sign_ins_locked().await;
    }

    /// Reads again which libraries need a sign-in, and sends a `library` event for
    /// each one whose list changed.
    pub(super) async fn refresh_library_sign_ins(&self) {
        let _changes = self.library_sign_ins.changes.lock().await;
        self.refresh_library_sign_ins_locked().await;
    }

    /// [`Self::refresh_library_sign_ins`], its caller holding `changes`.
    async fn refresh_library_sign_ins_locked(&self) {
        let read = async {
            let plugins = self.store.get_plugins(PluginQuery::default()).await?;
            let credentials = self.store.get_credentials().await?;
            let libraries = self.store.get_libraries().await?;
            Result::Ok(library_sign_ins(&plugins, &credentials, &libraries))
        };
        let sign_ins = match read.await {
            Ok(sign_ins) => sign_ins,
            Err(error) => {
                log_error(
                    LogServiceType::Plugin,
                    format!("Unable to read the libraries needing a sign-in: {error:#}"),
                );
                return;
            }
        };
        for library in self.library_sign_ins.replace(sign_ins) {
            if let Ok(Some(library)) = self.store.get_library(&library).await {
                self.send_library(LibraryMessage {
                    action: ElementAction::Updated,
                    library,
                });
            }
        }
    }

    /// The library with the plugins to sign in again, and whether it is to restore.
    pub(super) fn with_sign_in(&self, mut library: ServerLibraryForRead) -> ServerLibraryForRead {
        library.sign_in = self.library_sign_ins.of(&library.id);
        library.to_restore = self.restores.is_waiting(&library.id);
        library
    }
}

#[cfg(test)]
mod tests {
    use crate::domain::library::LibraryRole;

    use super::*;

    fn credential(id: &str, refused: Option<i64>) -> Credential {
        Credential {
            id: id.into(),
            name: id.into(),
            source: "plugin:site.wasm".into(),
            kind: CredentialType::Token,
            login: None,
            password: Some("secret".into()),
            settings: Value::Null,
            user_ref: None,
            refresh_token: None,
            expires: None,
            refused,
            refused_reason: refused.map(|_| "session ended".into()),
        }
    }

    fn plugin(id: &str, credential: Option<&str>, libraries: &[&str]) -> Plugin {
        Plugin {
            id: id.into(),
            name: format!("{id} name"),
            credential: credential.map(String::from),
            libraries: libraries.iter().map(|l| l.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_library_needs_a_sign_in_for_each_of_its_plugins_with_a_refused_credential() {
        let credentials = [credential("refused", Some(5)), credential("fine", None)];
        let plugins = [
            plugin("b", Some("refused"), &["photos", "movies"]),
            plugin("a", Some("refused"), &["photos"]),
            plugin("c", Some("fine"), &["photos"]),
            plugin("d", None, &["photos"]),
        ];
        // A library storing its files with a plugin: its credential is the library's.
        let mut stored = ServerLibrary::default();
        stored.id = "cloud".into();
        stored.plugin = Some("c".into());
        stored.credentials = Some("refused".into());
        let mut photos = ServerLibrary::default();
        photos.id = "photos".into();
        photos.plugin = Some("a".into());
        photos.credentials = Some("refused".into());
        let sign_ins = library_sign_ins(&plugins, &credentials, &[stored, photos]);
        let ids = |library: &str| -> Vec<String> {
            sign_ins[library].iter().map(|s| s.plugin.clone()).collect()
        };
        // Listed once when it is both enabled for the library and storing its files.
        assert_eq!(ids("photos"), ["a", "b"]);
        assert_eq!(ids("movies"), ["b"]);
        assert_eq!(ids("cloud"), ["c"]);
        assert_eq!(sign_ins["cloud"][0].name, "c name");
        assert_eq!(sign_ins.len(), 3);
        assert_eq!(
            sign_ins["movies"][0],
            LibrarySignIn {
                plugin: "b".into(),
                name: "b name".into(),
                since: 5,
            }
        );
    }

    #[test]
    fn the_libraries_whose_sign_ins_changed_are_told() {
        let sign_ins = LibrarySignIns::default();
        let refused = library_sign_ins(
            &[plugin("a", Some("c"), &["photos", "movies"])],
            &[credential("c", Some(1))],
            &[],
        );
        assert_eq!(sign_ins.replace(refused.clone()), ["movies", "photos"]);
        assert_eq!(sign_ins.of("photos").len(), 1);
        assert!(sign_ins.replace(refused).is_empty());
        assert_eq!(sign_ins.replace(HashMap::new()), ["movies", "photos"]);
        assert!(sign_ins.of("photos").is_empty());
    }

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
}
