//! Credentials a plugin refused. A plugin answering 401 means its credential was
//! refused (403 does not: a private account or forbidden content). From then on, no
//! plugin call is made with that credential: it answers 401 at once, without running
//! the plugin, until the credential is changed (signed in again).
//!
//! Both rules live in [`LoadedPlugin::call_get_error_code`], the one place every plugin
//! call goes through (a wasm plugin or a gallery-dl site): a plugin resolved for a call with its credential
//! ([`PluginManager::for_call`]) carries a [`CredentialGate`]. The refusal itself is
//! stored and told to clients by the `ModelController`, which listens to
//! [`CredentialRefusals`].
//!
//! A refusal is of the credential's value (its [`fingerprint`]): a call that started
//! with the value an admin then changed can't refuse the new one, and a call made with
//! the new value is not stopped by the old refusal.

use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, OnceLock, RwLock},
};

use tokio::sync::mpsc::UnboundedSender;

use crate::{
    domain::{
        credential::Credential,
        plugin::{LoadedPlugin, PluginWithCredential},
    },
    model::blockers::BlockerGate,
};

use super::PluginManager;

/// The code a plugin answers when its credential was refused.
pub const CREDENTIAL_REFUSED: i32 = 401;

/// The value of a credential, as a plugin receives it: what a refusal is of.
pub fn fingerprint(credential: &Credential) -> u64 {
    let value = serde_json::json!([
        credential.kind,
        credential.login,
        credential.password,
        credential.settings,
        credential.user_ref,
        credential.refresh_token,
        credential.expires,
    ]);
    let mut hasher = DefaultHasher::new();
    value.to_string().hash(&mut hasher);
    hasher.finish()
}

/// A credential a plugin just refused.
#[derive(Debug, Clone, PartialEq)]
pub struct CredentialRefusal {
    pub credential: String,
    /// The [`fingerprint`] of the value refused.
    pub fingerprint: u64,
    /// The name of the plugin that refused it.
    pub plugin: String,
    /// When (ms since epoch).
    pub since: i64,
    /// The plugin's message.
    pub reason: String,
}

/// The credentials refused, kept in memory so a refusal stops the next call at once.
/// Loaded from the database at start; a credential changed is cleared.
#[derive(Debug, Default)]
pub struct CredentialRefusals {
    /// Credential id → the [`fingerprint`]s of its values refused (a call still running
    /// with an older value may be refused after a newer one was).
    refused: RwLock<HashMap<String, HashSet<u64>>>,
    /// Who stores a new refusal (the `ModelController`).
    listener: OnceLock<UnboundedSender<CredentialRefusal>>,
}

impl CredentialRefusals {
    /// Sends each new refusal to `listener`. Only the first listener is kept.
    pub fn listen(&self, listener: UnboundedSender<CredentialRefusal>) {
        let _ = self.listener.set(listener);
    }

    /// Whether this value of the credential was refused.
    pub fn is_refused(&self, credential: &str, fingerprint: u64) -> bool {
        self.refused
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(credential)
            .is_some_and(|refused| refused.contains(&fingerprint))
    }

    /// Marks this value of the credential refused, as stored (at start).
    pub fn set_refused(&self, credential: &str, fingerprint: u64) {
        self.refused
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .entry(credential.to_string())
            .or_default()
            .insert(fingerprint);
    }

    /// The credential was changed: plugins may use it again.
    pub fn clear(&self, credential: &str) {
        self.refused
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(credential);
    }

    /// A plugin answered 401 with this value of the credential: marks it refused and
    /// tells the listener, the first time only.
    pub fn refuse(&self, credential: &str, fingerprint: u64, plugin: &str, reason: String) {
        let since = crate::tools::get_time().as_millis() as i64;
        let new = {
            let mut refused = self.refused.write().unwrap_or_else(|e| e.into_inner());
            refused
                .entry(credential.to_string())
                .or_default()
                .insert(fingerprint)
        };
        if !new {
            return;
        }
        crate::tools::log::log_error(
            crate::tools::log::LogServiceType::Plugin,
            format!("Plugin {plugin} refused its credential {credential}: {reason}"),
        );
        if let Some(listener) = self.listener.get() {
            let _ = listener.send(CredentialRefusal {
                credential: credential.to_string(),
                fingerprint,
                plugin: plugin.to_string(),
                since,
                reason,
            });
        }
    }
}

/// The credential a plugin call is made with: see the module.
#[derive(Debug, Clone)]
pub struct CredentialGate {
    pub credential: String,
    /// The [`fingerprint`] of the value the call is made with.
    pub fingerprint: u64,
    pub refusals: Arc<CredentialRefusals>,
}

impl CredentialGate {
    /// The answer of a call made with a refused credential, the plugin not run.
    pub fn refused_error(&self, plugin: &str) -> Option<(extism::Error, i32)> {
        self.refusals
            .is_refused(&self.credential, self.fingerprint)
            .then(|| {
                (
                    super::answered_at_once(format!(
                        "sign in again: {plugin}'s credential was refused"
                    )),
                    CREDENTIAL_REFUSED,
                )
            })
    }

    /// Records a 401 answer as a refusal of the credential, unless the call is stale
    /// (`blockers`, the call's gate: its plugin signed in or its credential changed since
    /// it started, `BlockerGate::unless_signed_in_since`). A session signing the plugin
    /// in clears its refusal without changing its value: without this, a 401 met before
    /// with that same value would refuse it again.
    pub fn after_call(
        &self,
        plugin: &str,
        error: &(extism::Error, i32),
        blockers: Option<&BlockerGate>,
    ) {
        if error.1 != CREDENTIAL_REFUSED {
            return;
        }
        let refuse = || {
            self.refusals.refuse(
                &self.credential,
                self.fingerprint,
                plugin,
                error.0.to_string(),
            )
        };
        match blockers {
            Some(gate) => gate.unless_signed_in_since(refuse),
            None => refuse(),
        }
    }
}

impl LoadedPlugin {
    /// This plugin, its calls made with `credential`: they are refused at once while
    /// the credential is, and a 401 answer refuses it.
    pub fn with_credential(
        &self,
        refusals: &Arc<CredentialRefusals>,
        credential: Option<&Credential>,
    ) -> LoadedPlugin {
        LoadedPlugin {
            credential: credential.map(|credential| CredentialGate {
                credential: credential.id.clone(),
                fingerprint: fingerprint(credential),
                refusals: refusals.clone(),
            }),
            ..self.clone()
        }
    }
}

impl PluginManager {
    /// `plugin` (a loaded plugin), to call with the credential of `with`. Every call
    /// made with a credential goes through here.
    pub fn for_call(&self, plugin: &LoadedPlugin, with: &PluginWithCredential) -> LoadedPlugin {
        let mut plugin =
            plugin.with_credential(&self.credential_refusals, with.credential.as_ref());
        plugin.blockers = Some(BlockerGate {
            blockers: self.blockers.clone(),
            plugin: Some(with.plugin.id.clone()),
            credential: with
                .credential
                .as_ref()
                .map(|credential| credential.id.clone()),
            // Set when each call starts (`BlockerGate::started`).
            seen: Default::default(),
        });
        plugin
    }

    /// The loaded plugin behind `with`, to call with its credential.
    pub async fn plugin_for_call(&self, with: &PluginWithCredential) -> Option<LoadedPlugin> {
        let plugin = self.plugin_by_filename(&with.plugin.path).await?;
        Some(self.for_call(&plugin, with))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        time::{Duration, Instant},
    };

    use extism::{CompiledPlugin, Manifest, Plugin as ExtismPlugin, PluginBuilder, Wasm};
    use rs_plugin_common_interfaces::{CredentialType, PluginInformation};
    use tokio::sync::mpsc;

    use super::*;
    use crate::plugins::instances::PluginInstances;

    // (module
    //   (import "extism:host/env" "alloc" (func $alloc (param i64) (result i64)))
    //   (import "extism:host/env" "store_u8" (func $store (param i64 i32)))
    //   (import "extism:host/env" "error_set" (func $error (param i64)))
    //   ;; Answers 401 with the message "x", as a plugin refusing its credential does.
    //   (func (export "refuse") (result i32) (local $m i64)
    //     (local.set $m (call $alloc (i64.const 1)))
    //     (call $store (local.get $m) (i32.const 120))
    //     (call $error (local.get $m))
    //     (i32.const 401))
    //   (func (export "spin") (loop (br 0))))
    const PLUGIN_WASM: &[u8] = &[
        // header
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
        // types: () -> i32, () -> (), (i64) -> i64, (i64, i32) -> (), (i64) -> ()
        0x01, 0x16, 0x05, 0x60, 0x00, 0x01, 0x7f, 0x60, 0x00, 0x00, 0x60, 0x01, 0x7e, 0x01, 0x7e,
        0x60, 0x02, 0x7e, 0x7f, 0x00, 0x60, 0x01, 0x7e, 0x00,
        // imports: alloc, store_u8, error_set
        0x02, 0x50, 0x03, 0x0f, b'e', b'x', b't', b'i', b's', b'm', b':', b'h', b'o', b's', b't',
        b'/', b'e', b'n', b'v', 0x05, b'a', b'l', b'l', b'o', b'c', 0x00, 0x02, 0x0f, b'e', b'x',
        b't', b'i', b's', b'm', b':', b'h', b'o', b's', b't', b'/', b'e', b'n', b'v', 0x08, b's',
        b't', b'o', b'r', b'e', b'_', b'u', b'8', 0x00, 0x03, 0x0f, b'e', b'x', b't', b'i', b's',
        b'm', b':', b'h', b'o', b's', b't', b'/', b'e', b'n', b'v', 0x09, b'e', b'r', b'r', b'o',
        b'r', b'_', b's', b'e', b't', 0x00, 0x04, // functions: refuse, spin
        0x03, 0x03, 0x02, 0x00, 0x01, // exports
        0x07, 0x11, 0x02, 0x06, b'r', b'e', b'f', b'u', b's', b'e', 0x00, 0x03, 0x04, b's', b'p',
        b'i', b'n', 0x00, 0x04, // code: refuse, then spin
        0x0a, 0x22, 0x02, 0x18, 0x01, 0x01, 0x7e, 0x42, 0x01, 0x10, 0x00, 0x21, 0x00, 0x20, 0x00,
        0x41, 0xf8, 0x00, 0x10, 0x01, 0x20, 0x00, 0x10, 0x02, 0x41, 0x91, 0x03, 0x0b, 0x07, 0x00,
        0x03, 0x40, 0x0c, 0x00, 0x0b, 0x0b,
    ];

    fn site_plugin() -> LoadedPlugin {
        let manifest =
            Manifest::new([Wasm::data(PLUGIN_WASM)]).with_timeout(Duration::from_secs(2));
        let compiled = CompiledPlugin::new(PluginBuilder::new(manifest)).unwrap();
        let plugin = ExtismPlugin::new_from_compiled(&compiled).unwrap();
        let mut infos = PluginInformation::default();
        infos.name = "site".to_string();
        LoadedPlugin {
            filename: "site.wasm".to_string(),
            path: PathBuf::from("site.wasm"),
            infos,
            runtime: crate::domain::plugin::PluginRuntime::Wasm(Arc::new(PluginInstances::new(
                compiled, plugin, 1,
            ))),
            credential: None,
            blockers: None,
        }
    }

    fn credential(id: &str) -> Credential {
        Credential {
            id: id.into(),
            name: id.into(),
            source: "plugin:site.wasm".into(),
            kind: CredentialType::Token,
            login: None,
            password: Some("cookie".into()),
            settings: serde_json::Value::Null,
            user_ref: None,
            refresh_token: None,
            expires: None,
            refused: None,
            refused_reason: None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_401_opens_the_plugin_s_sign_in_and_its_calls_answer_at_once() {
        use crate::model::blockers::{BlockerGate, Blockers};
        let blockers = Blockers::default();
        let gate = BlockerGate {
            blockers: blockers.clone(),
            plugin: Some("p1".into()),
            credential: None,
            seen: Default::default(),
        };
        let plugin = LoadedPlugin {
            blockers: Some(gate),
            ..site_plugin()
        };
        let failed = plugin
            .call_get_error_code::<(), ()>("refuse", ())
            .await
            .unwrap_err();
        assert_eq!(failed.1, 401);
        // The plugin ran: its 401 tells of the call's input.
        assert!(crate::plugins::plugin_ran(&failed));
        assert!(blockers.sign_in_blocking("p1").is_some());
        // Its sign-in open and no credential: answered at once, the spin never run.
        let started = Instant::now();
        let failed = plugin
            .call_get_error_code::<(), ()>("spin", ())
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(failed.1, 401);
        assert_eq!(failed.0.to_string(), "sign in: site has no credential");
        assert!(!crate::plugins::plugin_ran(&failed));

        // A credential refused answers at once too.
        let refusals = Arc::new(CredentialRefusals::default());
        let with = site_plugin().with_credential(&refusals, Some(&credential("c")));
        refusals.set_refused("c", fingerprint(&credential("c")));
        let failed = with
            .call_get_error_code::<(), ()>("refuse", ())
            .await
            .unwrap_err();
        assert_eq!(failed.1, 401);
        assert!(!crate::plugins::plugin_ran(&failed));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_queued_while_its_credential_is_refused_says_the_plugin_did_not_run() {
        let refusals = Arc::new(CredentialRefusals::default());
        let plugin = site_plugin().with_credential(&refusals, Some(&credential("c")));
        // The only instance is busy (the spin ends at the plugin's 2 s time limit).
        let busy = {
            let plugin = plugin.clone();
            tokio::spawn(async move { plugin.call_get_error_code::<(), ()>("spin", ()).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        // A call for another input starts, its credential not refused yet: it waits for
        // the instance, and the credential is refused meanwhile.
        let queued = {
            let plugin = plugin.clone();
            tokio::spawn(async move { plugin.call_get_error_code::<(), ()>("refuse", ()).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        refusals.set_refused("c", fingerprint(&credential("c")));
        assert!(busy.await.unwrap().is_err());
        // Its 401 is the gate's, once it had the instance: the plugin never ran.
        let failed = queued.await.unwrap().unwrap_err();
        assert_eq!(failed.1, 401);
        assert_eq!(
            failed.0.to_string(),
            "sign in again: site's credential was refused"
        );
        assert!(!crate::plugins::plugin_ran(&failed));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_401_refuses_the_credential_and_it_is_never_sent_again() {
        let refusals = Arc::new(CredentialRefusals::default());
        let (sender, mut refused) = mpsc::unbounded_channel();
        refusals.listen(sender);
        let plugin = site_plugin().with_credential(&refusals, Some(&credential("c")));

        // The plugin runs and refuses it.
        let (error, code) = plugin
            .call_get_error_code::<(), ()>("refuse", ())
            .await
            .unwrap_err();
        assert_eq!(code, 401);
        assert_eq!(error.to_string(), "x");
        assert!(refusals.is_refused("c", fingerprint(&credential("c"))));
        let refusal = refused.try_recv().unwrap();
        assert_eq!(refusal.credential, "c");
        assert_eq!(refusal.plugin, "site");
        assert_eq!(refusal.reason, "x");
        assert!(refusal.since > 0);

        // From then on it answers 401 at once, without running: the spin would time out.
        let started = Instant::now();
        let (error, code) = plugin
            .call_get_error_code::<(), ()>("spin", ())
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(code, 401);
        assert_eq!(
            error.to_string(),
            "sign in again: site's credential was refused"
        );
        // Told once.
        assert!(refused.try_recv().is_err());

        // Another credential, or none, is not refused.
        let other = site_plugin().with_credential(&refusals, Some(&credential("other")));
        assert!(
            other
                .credential
                .as_ref()
                .unwrap()
                .refused_error("site")
                .is_none()
        );
        assert!(
            site_plugin()
                .with_credential(&refusals, None)
                .credential
                .is_none()
        );

        // Signed in again: plugins may use it.
        refusals.clear("c");
        let (_, code) = plugin
            .call_get_error_code::<(), ()>("refuse", ())
            .await
            .unwrap_err();
        assert_eq!(code, 401);
        assert_eq!(refused.try_recv().unwrap().credential, "c");
    }

    #[tokio::test]
    async fn other_failures_do_not_refuse_the_credential() {
        let refusals = Arc::new(CredentialRefusals::default());
        let gate = CredentialGate {
            credential: "c".into(),
            fingerprint: 1,
            refusals: refusals.clone(),
        };
        for code in [403, 404, 429, 500] {
            gate.after_call("site", &(extism::Error::msg("no"), code), None);
        }
        assert!(!refusals.is_refused("c", 1));
        gate.after_call("site", &(extism::Error::msg("session ended"), 401), None);
        assert!(refusals.is_refused("c", 1));
    }

    #[test]
    fn a_refusal_is_of_the_value_the_call_was_made_with() {
        let refusals = Arc::new(CredentialRefusals::default());
        let (sender, mut refused) = mpsc::unbounded_channel();
        refusals.listen(sender);
        let old = credential("c");
        let mut new = credential("c");
        new.password = Some("new cookie".into());
        assert_ne!(fingerprint(&old), fingerprint(&new));

        // A call made with the new value is not stopped by a refusal of the old one.
        refusals.refuse("c", fingerprint(&old), "site", "session ended".into());
        assert!(refusals.is_refused("c", fingerprint(&old)));
        assert!(!refusals.is_refused("c", fingerprint(&new)));
        assert_eq!(refused.try_recv().unwrap().fingerprint, fingerprint(&old));

        // The same value refused again is told once; the new one refused is told.
        refusals.refuse("c", fingerprint(&old), "site", "again".into());
        assert!(refused.try_recv().is_err());
        refusals.refuse("c", fingerprint(&new), "site", "ended too".into());
        assert_eq!(refused.try_recv().unwrap().fingerprint, fingerprint(&new));

        // An old call refused after the new value was keeps the new value refused.
        refusals.refuse("c", fingerprint(&old), "site", "late".into());
        assert!(refusals.is_refused("c", fingerprint(&new)));
        assert!(refusals.is_refused("c", fingerprint(&old)));

        // Changed: every value of it may be used again.
        refusals.clear("c");
        assert!(!refusals.is_refused("c", fingerprint(&new)));
        assert!(!refusals.is_refused("c", fingerprint(&old)));
    }
}
