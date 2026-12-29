//! Bounded, caller-scoped TTL idempotency cache for pane creation requests.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use thurm_proto::{AgentLaunchMode, CreatePane, PaneId, Principal, PrincipalKind};

use super::Client;

pub(super) const IDEMPOTENCY_MAX_ENTRIES: usize = 512;
pub(super) const IDEMPOTENCY_MAX_ENTRIES_PER_SCOPE: usize = 128;
pub(super) const IDEMPOTENCY_TTL: Duration = Duration::from_secs(120);
pub(super) const IDEMPOTENCY_INFLIGHT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Fail-closed caller identity bucket for idempotency keys.
///
/// Two distinct callers/principals must never map to the same scope so one peer can never
/// discover or replay another peer's created `PaneId`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum IdempotencyScope {
    LocalUid(u32),
    TailscaleUser {
        user_id: i64,
        node: Option<String>,
    },
    TailscaleServeLogin {
        login_name: String,
        node: Option<String>,
    },
    TailscaleTagged {
        tags: Vec<String>,
        node: String,
    },
    WireGuardPeer {
        pubkey: String,
    },
    IrohPeer {
        endpoint_id: String,
    },
    /// Fallback when a connection lacks a verified OS uid, Tailscale, WireGuard, or Iroh identity.
    Connection(u64),
}

impl IdempotencyScope {
    pub(super) fn from_client(client: &Client) -> Self {
        let principal = client.principal.lock().clone();
        Self::from_principal(principal.as_ref(), client.id)
    }

    pub(super) fn from_principal(principal: Option<&Principal>, client_id: u64) -> Self {
        let Some(p) = principal else {
            return Self::Connection(client_id);
        };
        match p.kind {
            PrincipalKind::Peer => match p.uid {
                Some(uid) => Self::LocalUid(uid),
                None => Self::Connection(client_id),
            },
            PrincipalKind::Tailscale => {
                let node = p
                    .node
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase);
                if let Some(user_id) = p.user_id.filter(|&id| id != 0) {
                    Self::TailscaleUser { user_id, node }
                } else if p.via.as_deref() == Some("serve")
                    && let Some(login) = p
                        .login_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    Self::TailscaleServeLogin {
                        login_name: login.to_ascii_lowercase(),
                        node,
                    }
                } else {
                    let mut tags: Vec<String> = p
                        .tags
                        .iter()
                        .map(|t| t.trim().to_ascii_lowercase())
                        .filter(|t| !t.is_empty())
                        .collect();
                    tags.sort();
                    tags.dedup();
                    match node {
                        Some(node) if !tags.is_empty() => Self::TailscaleTagged { tags, node },
                        _ => Self::Connection(client_id),
                    }
                }
            }
            PrincipalKind::WireGuard => match p
                .node
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(pubkey) => Self::WireGuardPeer {
                    pubkey: pubkey.to_owned(),
                },
                None => Self::Connection(client_id),
            },
            PrincipalKind::Iroh => match p
                .node
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(endpoint_id) => Self::IrohPeer {
                    endpoint_id: endpoint_id.to_owned(),
                },
                None => Self::Connection(client_id),
            },
        }
    }
}

/// Canonical semantic fingerprint of a [`CreatePane`] request (excluding `size` so viewport
/// rotation/resizing across retries still deduplicates, while differing command/cwd/env/etc.
/// are rejected).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CreatePaneFingerprint {
    command: Option<Vec<String>>,
    cwd: Option<String>,
    env: Vec<(String, String)>,
    agent_preset: Option<String>,
    inherit_cwd_from: Option<PaneId>,
    hold: bool,
    fork_from: Option<PaneId>,
}

impl CreatePaneFingerprint {
    pub(super) fn from_request(req: &CreatePane) -> Self {
        let mut env = req.env.clone();
        env.sort();
        Self {
            command: req.command.clone(),
            cwd: req.cwd.clone(),
            env,
            agent_preset: req.agent_preset.clone(),
            inherit_cwd_from: req.inherit_cwd_from,
            hold: req.hold,
            fork_from: req.fork_from,
        }
    }
}

/// Canonical semantic fingerprint of a `LaunchAgentPane` request (excluding `size` so viewport
/// rotation/resizing across retries still deduplicates, while differing preset/cwd/model/mode/
/// initial_prompt are rejected).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LaunchAgentFingerprint {
    pub(super) preset: String,
    pub(super) cwd: Option<String>,
    pub(super) inherit_cwd_from: Option<PaneId>,
    pub(super) model: Option<String>,
    pub(super) mode: AgentLaunchMode,
    pub(super) initial_prompt: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RequestFingerprint {
    CreatePane(CreatePaneFingerprint),
    LaunchAgentPane(LaunchAgentFingerprint),
}

impl RequestFingerprint {
    fn mismatch_error(&self) -> &'static str {
        match self {
            Self::CreatePane(_) => {
                "idempotency_key was already used with different CreatePane parameters"
            }
            Self::LaunchAgentPane(_) => {
                "idempotency_key was already used with different LaunchAgentPane parameters"
            }
        }
    }
}

impl From<CreatePaneFingerprint> for RequestFingerprint {
    fn from(fp: CreatePaneFingerprint) -> Self {
        Self::CreatePane(fp)
    }
}

impl From<LaunchAgentFingerprint> for RequestFingerprint {
    fn from(fp: LaunchAgentFingerprint) -> Self {
        Self::LaunchAgentPane(fp)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct IdempotencyCacheKey {
    pub(super) scope: IdempotencyScope,
    pub(super) request_kind: &'static str,
    pub(super) key: String,
}

impl IdempotencyCacheKey {
    pub(super) fn for_client(client: &Client, request_kind: &'static str, key: String) -> Self {
        Self {
            scope: IdempotencyScope::from_client(client),
            request_kind,
            key,
        }
    }
}

struct InFlightSlot {
    done: Mutex<Option<Result<PaneId, String>>>,
    cv: Condvar,
}

impl InFlightSlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: Mutex::new(None),
            cv: Condvar::new(),
        })
    }

    fn resolve(&self, result: Result<PaneId, String>) {
        let mut guard = self.done.lock();
        *guard = Some(result);
        self.cv.notify_all();
    }

    fn wait_timeout(&self, timeout: Duration) -> Result<PaneId, String> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.done.lock();
        while guard.is_none() {
            if self.cv.wait_until(&mut guard, deadline).timed_out() && guard.is_none() {
                return Err("timed out waiting for in-flight idempotent pane creation".into());
            }
        }
        guard
            .as_ref()
            .cloned()
            .expect("slot resolved before notify")
    }
}

enum CacheEntry {
    InFlight {
        slot: Arc<InFlightSlot>,
        fingerprint: RequestFingerprint,
    },
    Completed {
        pane: PaneId,
        fingerprint: RequestFingerprint,
        expires_at: Instant,
        last_used_seq: u64,
    },
}

struct CacheInner {
    entries: HashMap<IdempotencyCacheKey, CacheEntry>,
    next_seq: u64,
}

impl CacheInner {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            next_seq: 1,
        }
    }

    fn sweep_expired(&mut self, now: Instant) {
        self.entries.retain(|_, entry| match entry {
            CacheEntry::InFlight { .. } => true,
            CacheEntry::Completed { expires_at, .. } => *expires_at > now,
        });
    }

    fn bump_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        seq
    }

    fn scope_count(&self, scope: &IdempotencyScope) -> usize {
        self.entries
            .keys()
            .filter(|k| &k.scope == scope)
            .count()
    }

    fn evict_one_completed(&mut self, scope: Option<&IdempotencyScope>) -> bool {
        let oldest = self
            .entries
            .iter()
            .filter(|(k, _)| scope.is_none_or(|s| &k.scope == s))
            .filter_map(|(k, v)| match v {
                CacheEntry::Completed { last_used_seq, .. } => Some((*last_used_seq, k.clone())),
                CacheEntry::InFlight { .. } => None,
            })
            .min_by_key(|(seq, _)| *seq)
            .map(|(_, k)| k);
        if let Some(k) = oldest {
            self.entries.remove(&k);
            true
        } else {
            false
        }
    }
}

pub(super) struct IdempotencyCache {
    inner: Mutex<CacheInner>,
    max_entries: usize,
    max_entries_per_scope: usize,
    ttl: Duration,
    wait_timeout: Duration,
}

enum AcquireOutcome {
    Cached(PaneId),
    Waiter(Arc<InFlightSlot>),
    Leader(Arc<InFlightSlot>),
}

struct InFlightGuard<'a> {
    cache: &'a IdempotencyCache,
    key: IdempotencyCacheKey,
    fingerprint: RequestFingerprint,
    slot: Arc<InFlightSlot>,
    armed: bool,
}

impl<'a> InFlightGuard<'a> {
    fn complete(mut self, result: Result<PaneId, String>, now: Instant) -> Result<PaneId, String> {
        match &result {
            Ok(pane) => {
                self.cache.complete_success(
                    &self.key,
                    &self.slot,
                    &self.fingerprint,
                    *pane,
                    now,
                );
            }
            Err(_) => {
                self.cache.clear_inflight(&self.key, &self.slot);
            }
        }
        self.slot.resolve(result.clone());
        self.armed = false;
        result
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.cache.clear_inflight(&self.key, &self.slot);
            self.slot
                .resolve(Err("the daemon hit an internal error".into()));
        }
    }
}

impl IdempotencyCache {
    pub(super) fn new(max_entries: usize, max_entries_per_scope: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(CacheInner::new()),
            max_entries: max_entries.max(1),
            max_entries_per_scope: max_entries_per_scope.max(1),
            ttl,
            wait_timeout: IDEMPOTENCY_INFLIGHT_WAIT_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_wait_timeout(mut self, wait_timeout: Duration) -> Self {
        self.wait_timeout = wait_timeout;
        self
    }

    #[cfg(test)]
    pub(super) fn execute<F>(
        &self,
        key: IdempotencyCacheKey,
        fingerprint: impl Into<RequestFingerprint>,
        create: F,
    ) -> Result<PaneId, String>
    where
        F: FnOnce() -> Result<PaneId, String>,
    {
        self.execute_live(key, fingerprint, |_| true, create)
    }

    /// Executes `create` idempotently under `key` and `fingerprint`, without holding the cache
    /// mutex across `create`. Duplicate in-flight callers wait for the leader's outcome; errors
    /// are never cached so subsequent retries can succeed. If a cached `PaneId` fails `is_live`
    /// (for instance, the pane was already closed), the stale entry is evicted and `create` runs
    /// fresh.
    pub(super) fn execute_live<F, L>(
        &self,
        key: IdempotencyCacheKey,
        fingerprint: impl Into<RequestFingerprint>,
        is_live: L,
        create: F,
    ) -> Result<PaneId, String>
    where
        L: Fn(PaneId) -> bool,
        F: FnOnce() -> Result<PaneId, String>,
    {
        self.execute_live_at(key, fingerprint.into(), Instant::now, is_live, create)
    }

    #[cfg(test)]
    pub(super) fn execute_at<C, F>(
        &self,
        key: IdempotencyCacheKey,
        fingerprint: impl Into<RequestFingerprint>,
        now_fn: C,
        create: F,
    ) -> Result<PaneId, String>
    where
        C: Fn() -> Instant,
        F: FnOnce() -> Result<PaneId, String>,
    {
        self.execute_live_at(key, fingerprint.into(), now_fn, |_| true, create)
    }

    pub(super) fn execute_live_at<C, F, L>(
        &self,
        key: IdempotencyCacheKey,
        fingerprint: RequestFingerprint,
        now_fn: C,
        is_live: L,
        create: F,
    ) -> Result<PaneId, String>
    where
        C: Fn() -> Instant,
        L: Fn(PaneId) -> bool,
        F: FnOnce() -> Result<PaneId, String>,
    {
        loop {
            match self.acquire_at(&key, &fingerprint, now_fn())? {
                AcquireOutcome::Cached(pane) => {
                    if is_live(pane) {
                        return Ok(pane);
                    }
                    self.invalidate_if_pane(&key, pane);
                }
                AcquireOutcome::Waiter(slot) => return slot.wait_timeout(self.wait_timeout),
                AcquireOutcome::Leader(slot) => {
                    let guard = InFlightGuard {
                        cache: self,
                        key,
                        fingerprint,
                        slot,
                        armed: true,
                    };
                    let result = create();
                    return guard.complete(result, now_fn());
                }
            }
        }
    }

    /// Removes any completed cache entries pointing to `pane` so retries create a fresh pane
    /// instead of replaying an already-closed `PaneId`.
    pub(super) fn invalidate_pane(&self, pane: PaneId) {
        let mut inner = self.inner.lock();
        inner.entries.retain(|_, entry| {
            !matches!(entry, CacheEntry::Completed { pane: p, .. } if *p == pane)
        });
    }

    fn invalidate_if_pane(&self, key: &IdempotencyCacheKey, pane: PaneId) {
        let mut inner = self.inner.lock();
        let matches = matches!(
            inner.entries.get(key),
            Some(CacheEntry::Completed { pane: p, .. }) if *p == pane
        );
        if matches {
            inner.entries.remove(key);
        }
    }

    fn acquire_at(
        &self,
        key: &IdempotencyCacheKey,
        fingerprint: &RequestFingerprint,
        now: Instant,
    ) -> Result<AcquireOutcome, String> {
        let mut inner = self.inner.lock();
        inner.sweep_expired(now);
        let hit_seq = inner.bump_seq();
        if let Some(entry) = inner.entries.get_mut(key) {
            return match entry {
                CacheEntry::Completed {
                    pane,
                    fingerprint: existing_fp,
                    last_used_seq,
                    ..
                } => {
                    if existing_fp != fingerprint {
                        return Err(existing_fp.mismatch_error().into());
                    }
                    *last_used_seq = hit_seq;
                    Ok(AcquireOutcome::Cached(*pane))
                }
                CacheEntry::InFlight {
                    slot,
                    fingerprint: existing_fp,
                } => {
                    if existing_fp != fingerprint {
                        return Err(existing_fp.mismatch_error().into());
                    }
                    Ok(AcquireOutcome::Waiter(Arc::clone(slot)))
                }
            };
        }
        while inner.scope_count(&key.scope) >= self.max_entries_per_scope {
            if !inner.evict_one_completed(Some(&key.scope)) {
                return Err(
                    "too many concurrent idempotent pane creations in flight for this caller"
                        .into(),
                );
            }
        }
        while inner.entries.len() >= self.max_entries {
            if !inner.evict_one_completed(None) {
                return Err("too many concurrent idempotent pane creations in flight".into());
            }
        }
        let slot = InFlightSlot::new();
        inner.entries.insert(
            key.clone(),
            CacheEntry::InFlight {
                slot: Arc::clone(&slot),
                fingerprint: fingerprint.clone(),
            },
        );
        Ok(AcquireOutcome::Leader(slot))
    }

    fn complete_success(
        &self,
        key: &IdempotencyCacheKey,
        slot: &Arc<InFlightSlot>,
        fingerprint: &RequestFingerprint,
        pane: PaneId,
        now: Instant,
    ) {
        let mut inner = self.inner.lock();
        inner.sweep_expired(now);
        let seq = inner.bump_seq();
        let should_store = matches!(
            inner.entries.get(key),
            Some(CacheEntry::InFlight { slot: current, .. }) if Arc::ptr_eq(current, slot)
        );
        if should_store {
            if let Some(expires_at) = now.checked_add(self.ttl) {
                inner.entries.insert(
                    key.clone(),
                    CacheEntry::Completed {
                        pane,
                        fingerprint: fingerprint.clone(),
                        expires_at,
                        last_used_seq: seq,
                    },
                );
            } else {
                inner.entries.remove(key);
            }
        }
    }

    fn clear_inflight(&self, key: &IdempotencyCacheKey, slot: &Arc<InFlightSlot>) {
        let mut inner = self.inner.lock();
        let matches = matches!(
            inner.entries.get(key),
            Some(CacheEntry::InFlight { slot: current, .. }) if Arc::ptr_eq(current, slot)
        );
        if matches {
            inner.entries.remove(key);
        }
    }

    #[cfg(test)]
    pub(super) fn len_at(&self, now: Instant) -> usize {
        let mut inner = self.inner.lock();
        inner.sweep_expired(now);
        inner.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use thurm_proto::PaneSize;

    use super::*;

    fn key(scope: IdempotencyScope, k: &str) -> IdempotencyCacheKey {
        IdempotencyCacheKey {
            scope,
            request_kind: "create_pane",
            key: k.into(),
        }
    }

    fn fp(cmd: Option<&str>) -> CreatePaneFingerprint {
        CreatePaneFingerprint::from_request(&CreatePane {
            command: cmd.map(|c| vec![c.into()]),
            ..Default::default()
        })
    }

    #[test]
    fn ttl_expiry_and_lru_capacity_eviction() {
        let base = Instant::now();
        let cache = IdempotencyCache::new(2, 2, Duration::from_secs(120));
        let calls = AtomicUsize::new(0);

        let k1 = key(IdempotencyScope::LocalUid(501), "k1");
        let k2 = key(IdempotencyScope::LocalUid(501), "k2");
        let k3 = key(IdempotencyScope::LocalUid(501), "k3");

        let p1 = cache
            .execute_at(
                k1.clone(),
                fp(None),
                || base,
                || Ok(calls.fetch_add(1, Ordering::Relaxed) as u64 + 10),
            )
            .unwrap();
        assert_eq!(p1, 10);

        let p2 = cache
            .execute_at(
                k2.clone(),
                fp(None),
                || base + Duration::from_secs(1),
                || Ok(calls.fetch_add(1, Ordering::Relaxed) as u64 + 10),
            )
            .unwrap();
        assert_eq!(p2, 11);

        // Touch k1 so k2 becomes the LRU entry.
        let p1_hit = cache
            .execute_at(
                k1.clone(),
                fp(None),
                || base + Duration::from_secs(2),
                || panic!("must hit cache"),
            )
            .unwrap();
        assert_eq!(p1_hit, 10);

        // Inserting k3 evicts k2 (LRU) while keeping k1.
        let p3 = cache
            .execute_at(
                k3.clone(),
                fp(None),
                || base + Duration::from_secs(3),
                || Ok(calls.fetch_add(1, Ordering::Relaxed) as u64 + 10),
            )
            .unwrap();
        assert_eq!(p3, 12);
        assert_eq!(cache.len_at(base + Duration::from_secs(3)), 2);

        // k1 is still cached; k2 was evicted and runs again.
        assert_eq!(
            cache
                .execute_at(
                    k1.clone(),
                    fp(None),
                    || base + Duration::from_secs(4),
                    || panic!("k1 should still be cached"),
                )
                .unwrap(),
            10
        );
        let p2_recreated = cache
            .execute_at(
                k2,
                fp(None),
                || base + Duration::from_secs(5),
                || Ok(calls.fetch_add(1, Ordering::Relaxed) as u64 + 10),
            )
            .unwrap();
        assert_eq!(p2_recreated, 13);

        // After TTL (120s) expires, k1 and k3 are swept and re-execute.
        let after_ttl = base + Duration::from_secs(126);
        assert_eq!(cache.len_at(after_ttl), 0);
        let p1_after = cache
            .execute_at(
                k1,
                fp(None),
                || after_ttl,
                || Ok(calls.fetch_add(1, Ordering::Relaxed) as u64 + 10),
            )
            .unwrap();
        assert_eq!(p1_after, 14);
    }

    #[test]
    fn per_scope_cap_prevents_noisy_peer_from_evicting_others() {
        let base = Instant::now();
        let cache = IdempotencyCache::new(8, 2, Duration::from_secs(120));

        let b1 = key(IdempotencyScope::LocalUid(999), "b1");
        assert_eq!(
            cache.execute_at(b1.clone(), fp(None), || base, || Ok(100)).unwrap(),
            100
        );

        // Caller A creates 3 keys (> per-scope cap 2); its own oldest is evicted, while B's stays.
        for i in 1..=3u64 {
            let ka = key(IdempotencyScope::LocalUid(501), &format!("a{i}"));
            let p = cache
                .execute_at(
                    ka,
                    fp(None),
                    || base + Duration::from_secs(i),
                    || Ok(i),
                )
                .unwrap();
            assert_eq!(p, i);
        }

        // B's entry is still cached; A's "a1" was evicted.
        assert_eq!(
            cache
                .execute_at(
                    b1,
                    fp(None),
                    || base + Duration::from_secs(4),
                    || panic!("caller B entry must not be evicted by caller A"),
                )
                .unwrap(),
            100
        );
        let a1_recreated = cache
            .execute_at(
                key(IdempotencyScope::LocalUid(501), "a1"),
                fp(None),
                || base + Duration::from_secs(5),
                || Ok(55),
            )
            .unwrap();
        assert_eq!(a1_recreated, 55);
    }

    #[test]
    fn fingerprint_allows_size_change_and_rejects_mismatched_params() {
        let cache = Arc::new(IdempotencyCache::new(8, 4, Duration::from_secs(120)));
        let k = key(IdempotencyScope::LocalUid(501), "fp-key");

        let req_portrait = CreatePane {
            command: Some(vec!["bash".into()]),
            cwd: Some("/tmp".into()),
            env: vec![("A".into(), "1".into()), ("B".into(), "2".into())],
            size: PaneSize {
                cols: 40,
                rows: 80,
                ..Default::default()
            },
            hold: true,
            ..Default::default()
        };
        let req_landscape_reordered_env = CreatePane {
            env: vec![("B".into(), "2".into()), ("A".into(), "1".into())],
            size: PaneSize {
                cols: 120,
                rows: 30,
                ..Default::default()
            },
            ..req_portrait.clone()
        };

        let p1 = cache
            .execute(
                k.clone(),
                CreatePaneFingerprint::from_request(&req_portrait),
                || Ok(11),
            )
            .unwrap();
        assert_eq!(p1, 11);

        // Viewport size & env order change still hit the cached PaneId.
        let p2 = cache
            .execute(
                k.clone(),
                CreatePaneFingerprint::from_request(&req_landscape_reordered_env),
                || panic!("should hit cache"),
            )
            .unwrap();
        assert_eq!(p2, 11);

        // Mismatched semantic parameters (sequential) must error and preserve original entry.
        let err = cache
            .execute(k.clone(), fp(Some("zsh")), || panic!("must not execute"))
            .unwrap_err();
        assert!(err.contains("different CreatePane parameters"), "{err}");
        assert_eq!(
            cache
                .execute(
                    k,
                    CreatePaneFingerprint::from_request(&req_portrait),
                    || panic!("original entry must remain intact"),
                )
                .unwrap(),
            11
        );

        // Concurrent mismatched parameters while leader is in-flight must error immediately.
        let k_conc = key(IdempotencyScope::LocalUid(501), "fp-conc");
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let c1 = cache.clone();
        let kc1 = k_conc.clone();
        let leader = std::thread::spawn(move || {
            c1.execute(kc1, fp(Some("bash")), || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(77)
            })
        });
        entered_rx.recv().unwrap();

        let err_conc = cache
            .execute(k_conc.clone(), fp(Some("zsh")), || panic!("must not execute"))
            .unwrap_err();
        assert!(
            err_conc.contains("different CreatePane parameters"),
            "{err_conc}"
        );

        release_tx.send(()).unwrap();
        assert_eq!(leader.join().unwrap().unwrap(), 77);
    }

    #[test]
    fn errors_and_panics_are_not_cached_and_unblock_waiters() {
        let cache = Arc::new(IdempotencyCache::new(8, 8, Duration::from_secs(120)));
        let k = key(IdempotencyScope::LocalUid(501), "transient");

        // Error is not cached.
        let err = cache
            .execute(k.clone(), fp(None), || Err("transient spawn error".into()))
            .unwrap_err();
        assert!(err.contains("transient"));
        assert_eq!(cache.len_at(Instant::now()), 0);

        // Retry succeeds and caches.
        let pane = cache.execute(k.clone(), fp(None), || Ok(42)).unwrap();
        assert_eq!(pane, 42);
        assert_eq!(
            cache
                .execute(k.clone(), fp(None), || panic!("should return cached pane"))
                .unwrap(),
            42
        );

        // Panic inside leader clears in-flight slot and unblocks waiter deterministically.
        let k_panic = key(IdempotencyScope::LocalUid(501), "panic-key");
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let c1 = cache.clone();
        let kp1 = k_panic.clone();
        let leader = std::thread::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = c1.execute(kp1, fp(None), || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    panic!("simulated panic");
                });
            }));
        });
        entered_rx.recv().unwrap();

        // Synchronously acquire the InFlight waiter slot before releasing leader.
        let AcquireOutcome::Waiter(slot) = cache
            .acquire_at(&k_panic, &fp(None).into(), Instant::now())
            .expect("waiter outcome")
        else {
            panic!("expected Waiter");
        };
        let timeout = cache.wait_timeout;
        let waiter = std::thread::spawn(move || slot.wait_timeout(timeout));
        release_tx.send(()).unwrap();
        leader.join().unwrap();
        assert!(waiter.join().unwrap().is_err());

        // Subsequent retry after panic succeeds.
        assert_eq!(cache.execute(k_panic, fp(None), || Ok(77)).unwrap(), 77);
    }

    #[test]
    fn waiter_times_out_if_inflight_leader_stalls() {
        let cache = Arc::new(
            IdempotencyCache::new(8, 8, Duration::from_secs(120))
                .with_wait_timeout(Duration::from_millis(30)),
        );
        let k = key(IdempotencyScope::LocalUid(501), "stalled");
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let c1 = cache.clone();
        let k1 = k.clone();
        let leader = std::thread::spawn(move || {
            c1.execute(k1, fp(None), || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(55)
            })
        });
        entered_rx.recv().unwrap();

        let err = cache
            .execute(k, fp(None), || panic!("should be waiter"))
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");

        release_tx.send(()).unwrap();
        assert_eq!(leader.join().unwrap().unwrap(), 55);
    }

    #[test]
    fn invalidate_pane_and_liveness_check_prevent_stale_closed_pane_replay() {
        let cache = IdempotencyCache::new(8, 8, Duration::from_secs(120));
        let k1 = key(IdempotencyScope::LocalUid(501), "k1");
        let k2 = key(IdempotencyScope::LocalUid(501), "k2");

        assert_eq!(cache.execute(k1.clone(), fp(None), || Ok(11)).unwrap(), 11);
        assert_eq!(cache.execute(k2.clone(), fp(None), || Ok(22)).unwrap(), 22);

        // Explicit invalidation on close removes k1 while preserving k2.
        cache.invalidate_pane(11);
        assert_eq!(cache.execute(k1, fp(None), || Ok(12)).unwrap(), 12);
        assert_eq!(
            cache
                .execute(k2.clone(), fp(None), || panic!("k2 must stay cached"))
                .unwrap(),
            22
        );

        // Defense-in-depth liveness check evicts stale entry if pane disappeared directly.
        let recreated = cache
            .execute_live(k2.clone(), fp(None), |id| id != 22, || Ok(23))
            .unwrap();
        assert_eq!(recreated, 23);
        assert_eq!(
            cache
                .execute_live(
                    k2,
                    fp(None),
                    |id| id == 23,
                    || panic!("new live pane must cache")
                )
                .unwrap(),
            23
        );
    }

    #[test]
    fn scopes_isolate_principals_and_fail_closed_on_missing_identity() {
        let p_none_a = IdempotencyScope::from_principal(None, 1);
        let p_none_b = IdempotencyScope::from_principal(None, 2);
        assert_ne!(p_none_a, p_none_b);

        let ts_empty_a = IdempotencyScope::from_principal(
            Some(&Principal {
                kind: PrincipalKind::Tailscale,
                display: "same-display".into(),
                ..Default::default()
            }),
            10,
        );
        let ts_empty_b = IdempotencyScope::from_principal(
            Some(&Principal {
                kind: PrincipalKind::Tailscale,
                display: "same-display".into(),
                ..Default::default()
            }),
            11,
        );
        assert_ne!(ts_empty_a, ts_empty_b);

        // Tagged Tailscale callers without a non-empty node fail closed per connection.
        let tagged_no_node_a = IdempotencyScope::from_principal(
            Some(&Principal {
                kind: PrincipalKind::Tailscale,
                tags: vec!["tag:ci".into()],
                node: None,
                ..Default::default()
            }),
            20,
        );
        let tagged_no_node_b = IdempotencyScope::from_principal(
            Some(&Principal {
                kind: PrincipalKind::Tailscale,
                tags: vec!["tag:ci".into()],
                node: Some("   ".into()),
                ..Default::default()
            }),
            21,
        );
        assert_eq!(tagged_no_node_a, IdempotencyScope::Connection(20));
        assert_eq!(tagged_no_node_b, IdempotencyScope::Connection(21));
        assert_ne!(tagged_no_node_a, tagged_no_node_b);

        // Tagged Tailscale callers with only empty/whitespace tags fail closed per connection.
        let tagged_empty_tags_a = IdempotencyScope::from_principal(
            Some(&Principal {
                kind: PrincipalKind::Tailscale,
                tags: vec!["".into(), "  ".into()],
                node: Some("runner".into()),
                ..Default::default()
            }),
            30,
        );
        let tagged_empty_tags_b = IdempotencyScope::from_principal(
            Some(&Principal {
                kind: PrincipalKind::Tailscale,
                tags: vec!["".into()],
                node: Some("runner".into()),
                ..Default::default()
            }),
            31,
        );
        assert_eq!(tagged_empty_tags_a, IdempotencyScope::Connection(30));
        assert_eq!(tagged_empty_tags_b, IdempotencyScope::Connection(31));
        assert_ne!(tagged_empty_tags_a, tagged_empty_tags_b);

        // Tagged Tailscale callers with both normalized non-empty tags and node share scope.
        let tagged_valid_a = IdempotencyScope::from_principal(
            Some(&Principal {
                kind: PrincipalKind::Tailscale,
                tags: vec![" tag:CI ".into(), "tag:ci".into()],
                node: Some(" Runner-1 ".into()),
                ..Default::default()
            }),
            40,
        );
        let tagged_valid_b = IdempotencyScope::from_principal(
            Some(&Principal {
                kind: PrincipalKind::Tailscale,
                tags: vec!["tag:ci".into()],
                node: Some("runner-1".into()),
                ..Default::default()
            }),
            41,
        );
        assert_eq!(tagged_valid_a, tagged_valid_b);
        assert!(matches!(
            tagged_valid_a,
            IdempotencyScope::TailscaleTagged { .. }
        ));

        let ts_user_1 = IdempotencyScope::from_principal(
            Some(&Principal {
                kind: PrincipalKind::Tailscale,
                user_id: Some(100),
                node: Some("iphone".into()),
                ..Default::default()
            }),
            1,
        );
        let ts_user_2 = IdempotencyScope::from_principal(
            Some(&Principal {
                kind: PrincipalKind::Tailscale,
                user_id: Some(200),
                node: Some("iphone".into()),
                ..Default::default()
            }),
            2,
        );
        assert_ne!(ts_user_1, ts_user_2);
    }
}
