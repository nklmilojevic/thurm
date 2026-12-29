//! Fail-closed peer allowlist and active-connection revocation gate.

use std::collections::HashMap;
use std::sync::Arc;

use iroh::endpoint::{
    AfterHandshakeOutcome, Connection, EndpointHooks, VarInt, WeakConnectionHandle,
};
use parking_lot::RwLock;

use crate::types::{PeerId, PeerMeta};
use crate::{ALPN, CLOSE_REVOKED, CLOSE_SHUTDOWN, CLOSE_TOO_MANY_CONNS, CLOSE_UNAUTHORIZED};

/// Maximum number of active connection handles retained per peer to bound memory.
pub(crate) const MAX_TRACKED_CONNS_PER_PEER: usize = 64;

/// Thread-safe allowlist and active-connection tracker for an [`crate::IrohServerHandle`].
#[derive(Debug)]
pub(crate) struct PeerGate {
    allowed: RwLock<HashMap<PeerId, PeerMeta>>,
    active: RwLock<HashMap<PeerId, Vec<WeakConnectionHandle>>>,
    max_tracked_conns_per_peer: usize,
}

impl PeerGate {
    pub(crate) fn with_max_tracked_conns(
        initial_peers: Vec<PeerMeta>,
        max_tracked_conns_per_peer: usize,
    ) -> Self {
        let mut allowed = HashMap::with_capacity(initial_peers.len());
        for peer in initial_peers {
            allowed.insert(peer.id, peer);
        }
        Self {
            allowed: RwLock::new(allowed),
            active: RwLock::new(HashMap::new()),
            max_tracked_conns_per_peer: max_tracked_conns_per_peer.max(1),
        }
    }

    pub(crate) fn lookup(&self, id: &PeerId) -> Option<PeerMeta> {
        self.allowed.read().get(id).cloned()
    }

    /// Replaces the entire allowlist and immediately closes active connections belonging to any
    /// peer removed from the set.
    pub(crate) fn set_peers(&self, peers: Vec<PeerMeta>) {
        let mut next = HashMap::with_capacity(peers.len());
        for peer in peers {
            next.insert(peer.id, peer);
        }

        let to_close = {
            let mut allowed = self.allowed.write();
            *allowed = next;
            let mut active = self.active.write();
            let removed_ids: Vec<PeerId> = active
                .keys()
                .filter(|id| !allowed.contains_key(*id))
                .copied()
                .collect();
            let mut handles = Vec::new();
            for id in removed_ids {
                if let Some(list) = active.remove(&id) {
                    handles.extend(list);
                }
            }
            handles
        };

        close_handles(to_close, CLOSE_REVOKED, b"revoked");
    }

    /// Adds or updates one allowlisted peer.
    pub(crate) fn allow_peer(&self, peer: PeerMeta) {
        self.allowed.write().insert(peer.id, peer);
    }

    /// Revokes one peer by [`PeerId`], immediately closing all active connections for that peer.
    /// Returns the number of live connections closed.
    pub(crate) fn revoke_peer(&self, id: &PeerId) -> usize {
        let handles = {
            let mut allowed = self.allowed.write();
            allowed.remove(id);
            self.active.write().remove(id).unwrap_or_default()
        };
        close_handles(handles, CLOSE_REVOKED, b"revoked")
    }

    /// Revokes every peer whose `name` matches `name`, immediately closing their active
    /// connections. Returns the list of revoked [`PeerId`]s.
    pub(crate) fn revoke_named(&self, name: &str) -> Vec<PeerId> {
        let (revoked_ids, handles) = {
            let mut allowed = self.allowed.write();
            let ids: Vec<PeerId> = allowed
                .iter()
                .filter(|(_, meta)| meta.name.as_deref() == Some(name))
                .map(|(id, _)| *id)
                .collect();
            for id in &ids {
                allowed.remove(id);
            }
            let mut active = self.active.write();
            let mut handles = Vec::new();
            for id in &ids {
                if let Some(list) = active.remove(id) {
                    handles.extend(list);
                }
            }
            (ids, handles)
        };
        let _ = close_handles(handles, CLOSE_REVOKED, b"revoked");
        revoked_ids
    }

    /// Closes every currently tracked connection cleanly during server shutdown.
    pub(crate) fn close_all(&self) {
        let handles: Vec<WeakConnectionHandle> = {
            let mut active = self.active.write();
            active.drain().flat_map(|(_, list)| list).collect()
        };
        let _ = close_handles(handles, CLOSE_SHUTDOWN, b"shutdown");
    }

    /// Atomically checks allowlist membership and registers `handle` for revocation tracking.
    ///
    /// Lock order matches `set_peers` / `revoke_peer` / `revoke_named` (`allowed` before `active`),
    /// eliminating any race window between allowlist checks and connection registration.
    ///
    /// Never evicts a live connection handle from the revocation tracker: if the peer already has
    /// `max_tracked_conns_per_peer` live connections after pruning dead/closed handles, the new
    /// connection is rejected.
    fn authorize_and_track(
        &self,
        id: PeerId,
        handle: WeakConnectionHandle,
    ) -> AfterHandshakeOutcome {
        let allowed = self.allowed.read();
        if !allowed.contains_key(&id) {
            return AfterHandshakeOutcome::Reject {
                error_code: VarInt::from_u32(CLOSE_UNAUTHORIZED),
                reason: b"unauthorized".to_vec(),
            };
        }
        let mut active = self.active.write();
        let entry = active.entry(id).or_default();
        entry.retain(|h| h.upgrade().is_some_and(|c| c.close_reason().is_none()));
        if entry.len() >= self.max_tracked_conns_per_peer {
            return AfterHandshakeOutcome::Reject {
                error_code: VarInt::from_u32(CLOSE_TOO_MANY_CONNS),
                reason: b"too many connections".to_vec(),
            };
        }
        entry.push(handle);
        AfterHandshakeOutcome::Accept
    }
}

fn close_handles(handles: Vec<WeakConnectionHandle>, code: u32, reason: &[u8]) -> usize {
    let mut closed = 0usize;
    let var_code = VarInt::from_u32(code);
    for weak in handles {
        if let Some(conn) = weak.upgrade() {
            conn.close(var_code, reason);
            closed += 1;
        }
    }
    closed
}

/// [`EndpointHooks`] adapter enforcing [`PeerGate`] allowlist membership during `after_handshake`.
#[derive(Debug, Clone)]
pub(crate) struct GateHook(pub(crate) Arc<PeerGate>);

impl EndpointHooks for GateHook {
    async fn after_handshake(&self, conn: &Connection) -> AfterHandshakeOutcome {
        if conn.alpn() != ALPN {
            return AfterHandshakeOutcome::Reject {
                error_code: VarInt::from_u32(CLOSE_UNAUTHORIZED),
                reason: b"unexpected alpn".to_vec(),
            };
        }
        let peer_id = PeerId::from_inner(conn.remote_id());
        self.0.authorize_and_track(peer_id, conn.weak_handle())
    }
}
