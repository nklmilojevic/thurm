//! One host-owned journal, shared by the authenticated clients of this daemon.
//!
//! Admission is shared for requests. An upgrade takes exclusive admission and
//! asks the actor to flush, deferring if a worker still owns a checkout or
//! provider, or an in-memory journal would be lost. Returning from an aborted
//! exec drops the guard. Shutdown closes admission permanently and waits for
//! the journal thread, including provider teardown. Disconnect only drops views.

mod catalog;
mod command;
mod drivers;
mod engine;
mod storage;

use command::run_command;
use engine::Engine;
use parking_lot::{Mutex, RwLock, RwLockWriteGuard};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};
use storage::Storage;
use thurm_config::AgentsConfig;

pub(crate) struct ManagedChat {
    roots: Vec<PathBuf>,
    persistent: bool,
    remote: bool,
    closed: AtomicBool,
    admission: RwLock<()>,
    initializing: Mutex<()>,
    discovery: Mutex<()>,
    policy: Arc<Policy>,
    engine: OnceLock<Engine>,
}

// A short revoke/restore between actor polls must still cancel existing
// turns. Retain only roots continuously trusted since the last poll.
#[derive(Default)]
struct Policy {
    blocked: AtomicBool,
    codex_full_access: AtomicBool,
    codex_revoked: AtomicBool,
    remote: AtomicBool,
    retained: Mutex<Option<Vec<PathBuf>>>,
}

fn roots(config: &AgentsConfig) -> Vec<PathBuf> {
    let mut roots = config.managed_roots.clone();
    roots.sort();
    roots.dedup();
    roots
}

impl ManagedChat {
    pub(crate) fn new(config: &AgentsConfig) -> Self {
        Self {
            roots: roots(config),
            persistent: config.managed_persist,
            remote: config.managed_remote,
            closed: AtomicBool::new(false),
            admission: RwLock::new(()),
            initializing: Mutex::new(()),
            discovery: Mutex::new(()),
            policy: Arc::new(Policy {
                remote: AtomicBool::new(config.managed_remote),
                codex_full_access: AtomicBool::new(config.managed_codex_full_access),
                ..Policy::default()
            }),
            engine: OnceLock::new(),
        }
    }

    // Fail closed on revocation. Granting access or changing the storage policy
    // takes a daemon restart so a live journal never silently changes its scope.
    pub(crate) fn enabled(&self, config: &AgentsConfig, local: bool) -> bool {
        !self.closed.load(Ordering::Acquire)
            && !self.roots.is_empty()
            && self.roots == roots(config)
            && self.persistent == config.managed_persist
            && (local || (self.remote && config.managed_remote))
    }

    // Called under the config publication lock. Never wait on storage or
    // provider I/O here. The actor checks revocations before granting Ready.
    pub(crate) fn apply_config(&self, config: &AgentsConfig) {
        self.policy
            .remote
            .store(self.remote && config.managed_remote, Ordering::Release);
        let current = roots(config);
        let changed = self.roots != current;
        self.policy.blocked.store(
            changed || self.persistent != config.managed_persist,
            Ordering::Release,
        );
        let mut retained = self.policy.retained.lock();
        if self
            .policy
            .codex_full_access
            .swap(config.managed_codex_full_access, Ordering::AcqRel)
            && !config.managed_codex_full_access
        {
            self.policy.codex_revoked.store(true, Ordering::Release);
        }
        if changed {
            retained
                .get_or_insert_with(|| self.roots.clone())
                .retain(|root| current.binary_search(root).is_ok());
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.admission.is_locked() || self.engine.get().is_some_and(Engine::active)
    }

    pub(crate) fn for_upgrade(&self) -> Option<RwLockWriteGuard<'_, ()>> {
        let guard = self.admission.try_write()?;
        if self.closed.load(Ordering::Acquire)
            || self.engine.get().is_some_and(|e| !e.can_upgrade())
        {
            return None;
        }
        Some(guard)
    }

    fn engine(&self, open: impl FnOnce() -> Result<Engine, String>) -> Result<&Engine, String> {
        let _guard = self.initializing.lock();
        if self.closed.load(Ordering::Acquire) || self.policy.blocked.load(Ordering::Acquire) {
            return Err("managed chat unavailable".into());
        }
        if let Some(engine) = self.engine.get() {
            return Ok(engine);
        }
        let engine = open()?;
        Ok(self.engine.get_or_init(|| engine))
    }

    fn initialize(&self, state_dir: &Path) -> Result<Engine, String> {
        let roots = self
            .roots
            .iter()
            .map(|path| {
                if !path.is_absolute() {
                    return Err("managed chat roots must be absolute".to_owned());
                }
                let root = path
                    .canonicalize()
                    .map_err(|_| "managed chat root unavailable")?;
                if root.parent().is_none() || root != *path || !root.is_dir() {
                    return Err("use a canonical project directory for managed chat".into());
                }
                Ok(root)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let storage = if self.persistent {
            Storage::open(state_dir)?
        } else {
            Storage::memory()
        };
        Engine::open_at(
            storage,
            roots,
            self.policy.clone(),
            state_dir.join("managed-chat.paused"),
        )
    }

    #[cfg(test)]
    pub(crate) fn request(
        &self,
        state_dir: &Path,
        request: serde_json::Value,
        pane: Option<(u64, PathBuf)>,
        client: u64,
        local: bool,
    ) -> Result<String, String> {
        self.request_with(state_dir, request, pane, client, local, |_, _| Ok(()))
    }

    pub(crate) fn request_with(
        &self,
        state_dir: &Path,
        request: serde_json::Value,
        pane: Option<(u64, PathBuf)>,
        client: u64,
        local: bool,
        finish: impl FnOnce(&str, &mut serde_json::Value) -> Result<(), String>,
    ) -> Result<String, String> {
        let _guard = self.admission.try_read().ok_or("managed chat upgrading")?;
        let engine = self.engine(|| self.initialize(state_dir))?;
        // A local operator can stop admitting new work without restarting
        // the daemon and losing an in-memory journal or interrupting turns.
        if matches!(
            request["op"].as_str(),
            Some("start" | "submit" | "commit" | "delegate")
        ) && request["receipt_only"] != true
        {
            match state_dir.join("managed-chat.paused").symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ if request["op"] == "delegate" => {
                    return Err("Delegation rejected: New turns are paused by the host".into());
                }
                _ => return Err("New turns are paused by the host".into()),
            }
        }
        let op = request["op"].as_str().unwrap_or_default().to_owned();
        let mut reply = if op == "catalog" {
            // The actor resolves the scope. Only this request worker waits on
            // the provider, and simultaneous clients cannot pile up processes.
            let _slot = self.discovery.try_lock().ok_or("catalog busy")?;
            let scope = engine.request(request, pane, client, local)?;
            let check_policy = || {
                if self.closed.load(Ordering::Acquire)
                    || self.policy.blocked.load(Ordering::Acquire)
                    || (!local && !self.policy.remote.load(Ordering::Acquire))
                {
                    return Err("managed chat policy changed");
                }
                Ok(())
            };
            check_policy()?;
            let reply = catalog::lookup(&scope, &self.roots)?;
            check_policy()?;
            reply
        } else {
            engine.request(request, pane, client, local)?
        };
        // Keep upgrade admission through terminal creation, outside the journal actor.
        finish(&op, &mut reply)?;
        let payload = serde_json::to_string(&reply).map_err(|e| e.to_string())?;
        if payload.len() > thurm_proto::MANAGED_CHAT_MAX_BYTES {
            return Err("managed chat response too large, request a smaller page".into());
        }
        Ok(payload)
    }

    pub(crate) fn disconnect(&self, client: u64) {
        if let Some(engine) = self.engine.get() {
            engine.disconnect(client);
        }
    }

    pub(crate) fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        let _guard = self.initializing.lock();
        if let Some(engine) = self.engine.get() {
            engine.shutdown();
        }
        // Discovery owns its own process group outside the actor.
        drop(self.discovery.lock());
    }
}

#[test]
fn real_drivers_reject_unknown_provider_before_launch() {
    let providers = drivers::providers();
    assert!(providers.iter().any(|p| p["id"] == "codex"));
    let (_tx, rx) = std::sync::mpsc::channel();
    let input = serde_json::json!({"provider":"unknown", "cwd":"/", "text":"hello"});
    assert!(drivers::run(input, rx, |_| panic!("unexpected provider event")).is_err());
}
