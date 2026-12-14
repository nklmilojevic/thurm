//! One host-owned journal, shared by the authenticated clients of this daemon.

mod drivers;
mod engine;
mod storage;

use engine::Engine;
use std::path::{Path, PathBuf};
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
    engine: OnceLock<Result<Engine, String>>,
}

impl ManagedChat {
    pub(crate) fn new(config: &AgentsConfig) -> Self {
        Self {
            roots: config.managed_roots.clone(),
            persistent: config.managed_persist,
            remote: config.managed_remote,
            closed: AtomicBool::new(false),
            engine: OnceLock::new(),
        }
    }

    // Fail closed on revocation. Granting access or changing the storage policy
    // takes a daemon restart so a live journal never silently changes its scope.
    pub(crate) fn enabled(&self, config: &AgentsConfig, local: bool) -> bool {
        !self.closed.load(Ordering::Acquire)
            && !self.roots.is_empty()
            && self.roots == config.managed_roots
            && self.persistent == config.managed_persist
            && (local || (self.remote && config.managed_remote))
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
        Ok(Engine::new_with_roots(storage, roots))
    }

    pub(crate) fn request(
        &self,
        state_dir: &Path,
        request: serde_json::Value,
        pane: Option<(u64, PathBuf)>,
        client: u64,
        local: bool,
    ) -> Result<String, String> {
        let engine = self
            .engine
            .get_or_init(|| self.initialize(state_dir))
            .as_ref()
            .map_err(Clone::clone)?;
        if self.closed.load(Ordering::Acquire) {
            return Err("managed chat is shutting down".into());
        }
        let reply = engine.request(request, pane, client, local)?;
        let payload = serde_json::to_string(&reply).map_err(|e| e.to_string())?;
        if payload.len() > thurm_proto::MANAGED_CHAT_MAX_BYTES {
            return Err("managed chat response too large, request a smaller page".into());
        }
        Ok(payload)
    }

    pub(crate) fn disconnect(&self, client: u64) {
        if let Some(Ok(engine)) = self.engine.get() {
            engine.disconnect(client);
        }
    }

    pub(crate) fn shutdown(&self) {
        if !self.closed.swap(true, Ordering::AcqRel)
            && let Ok(engine) = self
                .engine
                .get_or_init(|| Err("managed chat closed".into()))
        {
            engine.shutdown();
        }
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
