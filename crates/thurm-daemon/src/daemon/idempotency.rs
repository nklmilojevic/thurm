//! Bounded, caller-scoped TTL idempotency cache for pane creation requests.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use thurm_proto::{PaneId, Principal, PrincipalKind};

use super::Client;

pub(super) const IDEMPOTENCY_MAX_ENTRIES: usize = 512;
pub(super) const IDEMPOTENCY_TTL: Duration = Duration::from_secs(120);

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
        node: Option<String>,
    },
    /// Fallback when a connection lacks a verified OS uid or Tailscale identity.
    Connection(u64),
}

impl IdempotencyScope {
    pub(super) fn from_client(client: &Client) -> (Self, Option<String>) {
        let principal = client.principal.lock().clone();
        let mobile_device = if client.mobile.load(Ordering::Relaxed) {
            client.push_device.lock().clone()
        } else {
            None
        };
        let scope = Self::from_principal(principal.as_ref(), client.id);
        (scope, mobile_device)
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
                    .map(str::to_owned);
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
                } else if !p.tags.is_empty() {
                    let mut tags = p.tags.clone();
                    tags.sort();
                    tags.dedup();
                    Self::TailscaleTagged { tags, node }
                } else {
                    Self::Connection(client_id)
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct IdempotencyCacheKey {
    pub(super) scope: IdempotencyScope,
    pub(super) mobile_device: Option<String>,
    pub(super) request_kind: &'static str,
    pub(super) key: String,
}

impl IdempotencyCacheKey {
    pub(super) fn for_client(client: &Client, request_kind: &'static str, key: String) -> Self {
        let (scope, mobile_device) = IdempotencyScope::from_client(client);
        Self {
            scope,
            mobile_device,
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

    fn wait(&self) -> Result<PaneId, String> {
        let mut guard = self.done.lock();
        while guard.is_none() {
            self.cv.wait(&mut guard);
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
    },
    Completed {
        pane: PaneId,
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

    fn evict_one_completed(&mut self) -> bool {
        let oldest = self
            .entries
            .iter()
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
    ttl: Duration,
}

enum AcquireOutcome {
    Cached(PaneId),
    Waiter(Arc<InFlightSlot>),
    Leader(Arc<InFlightSlot>),
}

struct InFlightGuard<'a> {
    cache: &'a IdempotencyCache,
    key: IdempotencyCacheKey,
    slot: Arc<InFlightSlot>,
    armed: bool,
}

impl<'a> InFlightGuard<'a> {
    fn complete(mut self, result: Result<PaneId, String>, now: Instant) -> Result<PaneId, String> {
        self.armed = false;
        match &result {
            Ok(pane) => {
                self.cache
                    .complete_success(&self.key, &self.slot, *pane, now);
            }
            Err(_) => {
                self.cache.clear_inflight(&self.key, &self.slot);
            }
        }
        self.slot.resolve(result.clone());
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
    pub(super) fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(CacheInner::new()),
            max_entries: max_entries.max(1),
            ttl,
        }
    }

    /// Executes `create` idempotently under `key`, without holding the cache mutex across
    /// `create`. Duplicate in-flight callers wait for the leader's outcome; errors are never
    /// cached so subsequent retries can succeed.
    pub(super) fn execute<F>(
        &self,
        key: IdempotencyCacheKey,
        create: F,
    ) -> Result<PaneId, String>
    where
        F: FnOnce() -> Result<PaneId, String>,
    {
        self.execute_at(key, Instant::now, create)
    }

    pub(super) fn execute_at<C, F>(
        &self,
        key: IdempotencyCacheKey,
        now_fn: C,
        create: F,
    ) -> Result<PaneId, String>
    where
        C: Fn() -> Instant,
        F: FnOnce() -> Result<PaneId, String>,
    {
        match self.acquire_at(&key, now_fn())? {
            AcquireOutcome::Cached(pane) => Ok(pane),
            AcquireOutcome::Waiter(slot) => slot.wait(),
            AcquireOutcome::Leader(slot) => {
                let guard = InFlightGuard {
                    cache: self,
                    key,
                    slot,
                    armed: true,
                };
                let result = create();
                guard.complete(result, now_fn())
            }
        }
    }

    fn acquire_at(
        &self,
        key: &IdempotencyCacheKey,
        now: Instant,
    ) -> Result<AcquireOutcome, String> {
        let mut inner = self.inner.lock();
        inner.sweep_expired(now);
        let hit_seq = inner.bump_seq();
        if let Some(entry) = inner.entries.get_mut(key) {
            return Ok(match entry {
                CacheEntry::Completed {
                    pane,
                    last_used_seq,
                    ..
                } => {
                    *last_used_seq = hit_seq;
                    AcquireOutcome::Cached(*pane)
                }
                CacheEntry::InFlight { slot } => AcquireOutcome::Waiter(Arc::clone(slot)),
            });
        }
        while inner.entries.len() >= self.max_entries {
            if !inner.evict_one_completed() {
                return Err("too many concurrent idempotent pane creations in flight".into());
            }
        }
        let slot = InFlightSlot::new();
        inner.entries.insert(
            key.clone(),
            CacheEntry::InFlight {
                slot: Arc::clone(&slot),
            },
        );
        Ok(AcquireOutcome::Leader(slot))
    }

    fn complete_success(
        &self,
        key: &IdempotencyCacheKey,
        slot: &Arc<InFlightSlot>,
        pane: PaneId,
        now: Instant,
    ) {
        let mut inner = self.inner.lock();
        inner.sweep_expired(now);
        let seq = inner.bump_seq();
        let should_store = matches!(
            inner.entries.get(key),
            Some(CacheEntry::InFlight { slot: current }) if Arc::ptr_eq(current, slot)
        );
        if should_store {
            if let Some(expires_at) = now.checked_add(self.ttl) {
                inner.entries.insert(
                    key.clone(),
                    CacheEntry::Completed {
                        pane,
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
            Some(CacheEntry::InFlight { slot: current }) if Arc::ptr_eq(current, slot)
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
    use std::sync::atomic::AtomicUsize;

    use super::*;

    fn key(scope: IdempotencyScope, k: &str) -> IdempotencyCacheKey {
        IdempotencyCacheKey {
            scope,
            mobile_device: None,
            request_kind: "create_pane",
            key: k.into(),
        }
    }

    #[test]
    fn ttl_expiry_and_lru_capacity_eviction() {
        let base = Instant::now();
        let cache = IdempotencyCache::new(2, Duration::from_secs(120));
        let calls = AtomicUsize::new(0);

        let k1 = key(IdempotencyScope::LocalUid(501), "k1");
        let k2 = key(IdempotencyScope::LocalUid(501), "k2");
        let k3 = key(IdempotencyScope::LocalUid(501), "k3");

        let p1 = cache
            .execute_at(
                k1.clone(),
                || base,
                || Ok(calls.fetch_add(1, Ordering::Relaxed) as u64 + 10),
            )
            .unwrap();
        assert_eq!(p1, 10);

        let p2 = cache
            .execute_at(
                k2.clone(),
                || base + Duration::from_secs(1),
                || Ok(calls.fetch_add(1, Ordering::Relaxed) as u64 + 10),
            )
            .unwrap();
        assert_eq!(p2, 11);

        // Touch k1 so k2 becomes the LRU entry.
        let p1_hit = cache
            .execute_at(
                k1.clone(),
                || base + Duration::from_secs(2),
                || panic!("must hit cache"),
            )
            .unwrap();
        assert_eq!(p1_hit, 10);

        // Inserting k3 evicts k2 (LRU) while keeping k1.
        let p3 = cache
            .execute_at(
                k3.clone(),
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
                    || base + Duration::from_secs(4),
                    || panic!("k1 should still be cached"),
                )
                .unwrap(),
            10
        );
        let p2_recreated = cache
            .execute_at(
                k2,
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
                || after_ttl,
                || Ok(calls.fetch_add(1, Ordering::Relaxed) as u64 + 10),
            )
            .unwrap();
        assert_eq!(p1_after, 14);
    }

    #[test]
    fn errors_and_panics_are_not_cached_and_unblock_waiters() {
        let cache = Arc::new(IdempotencyCache::new(8, Duration::from_secs(120)));
        let k = key(IdempotencyScope::LocalUid(501), "transient");

        // Error is not cached.
        let err = cache
            .execute(k.clone(), || Err("transient spawn error".into()))
            .unwrap_err();
        assert!(err.contains("transient"));
        assert_eq!(cache.len_at(Instant::now()), 0);

        // Retry succeeds and caches.
        let pane = cache.execute(k.clone(), || Ok(42)).unwrap();
        assert_eq!(pane, 42);
        assert_eq!(
            cache
                .execute(k.clone(), || panic!("should return cached pane"))
                .unwrap(),
            42
        );

        // Panic inside leader clears in-flight slot and unblocks waiter.
        let k_panic = key(IdempotencyScope::LocalUid(501), "panic-key");
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let c1 = cache.clone();
        let kp1 = k_panic.clone();
        let leader = std::thread::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = c1.execute(kp1, || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    panic!("simulated panic");
                });
            }));
        });
        entered_rx.recv().unwrap();

        let c2 = cache.clone();
        let kp2 = k_panic.clone();
        let waiter = std::thread::spawn(move || c2.execute(kp2, || Ok(999)));
        std::thread::sleep(Duration::from_millis(20));
        release_tx.send(()).unwrap();
        leader.join().unwrap();
        assert!(waiter.join().unwrap().is_err());

        // Subsequent retry after panic succeeds.
        assert_eq!(cache.execute(k_panic, || Ok(77)).unwrap(), 77);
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
