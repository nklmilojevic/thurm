//! Branded blocking stream for accepted Iroh peer connections.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use iroh::endpoint::WeakConnectionHandle;

use crate::types::PeerId;

/// Branded blocking stream backed by an internal `unix_socket_pair` bridged to an Iroh QUIC
/// bidirectional stream (either in-process or transferred from the isolated `thurmd --iroh-helper`
/// process over `SCM_RIGHTS`).
///
/// The brand prevents accidentally passing remote Iroh streams into local peer socket slots during
/// normal use (where peer-credential checks like `ext::peer_is_our_app` run). Callers using the
/// helper-handoff constructors (`from_helper_fd` / `into_fd_for_handoff`) remain responsible for
/// preserving that trust boundary across the private IPC channel.
pub struct IrohStream {
    stream: UnixStream,
    peer_id: PeerId,
    peer_name: Option<String>,
    conn: Option<WeakConnectionHandle>,
}

impl IrohStream {
    pub(crate) fn new(
        stream: UnixStream,
        peer_id: PeerId,
        peer_name: Option<String>,
        conn: WeakConnectionHandle,
    ) -> Self {
        Self {
            stream,
            peer_id,
            peer_name,
            conn: Some(conn),
        }
    }

    /// Wraps a `UnixStream` FD received via `SCM_RIGHTS` from the isolated Iroh helper process
    /// into a branded [`IrohStream`].
    ///
    /// **Trust boundary:** this constructor performs **no** authentication of either `stream` or
    /// `peer_id`. It must only be called with a socket and peer identity received over a private,
    /// trusted IPC channel from the daemon's own Iroh helper after the helper authenticated the
    /// remote QUIC peer.
    pub fn from_helper_fd(stream: UnixStream, peer_id: PeerId, peer_name: Option<String>) -> Self {
        Self {
            stream,
            peer_id,
            peer_name,
            conn: None,
        }
    }

    /// Consumes this stream inside the isolated helper process so its underlying OS file
    /// descriptor can be transferred to `thurmd` over `SCM_RIGHTS`.
    pub fn into_fd_for_handoff(self) -> (OwnedFd, PeerId, Option<String>) {
        (self.stream.into(), self.peer_id, self.peer_name)
    }

    /// Authenticated Ed25519 [`PeerId`] of the remote Iroh endpoint.
    pub fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    /// Optional configured or paired display name for the peer.
    pub fn peer_name(&self) -> Option<&str> {
        self.peer_name.as_deref()
    }

    /// Returns `true` if the underlying in-process QUIC connection has already been closed or
    /// dropped. Helper-backed streams signal closure via EOF on the transferred socket.
    pub fn is_connection_closed(&self) -> bool {
        self.conn
            .as_ref()
            .is_some_and(|c| c.upgrade().is_none_or(|c| c.close_reason().is_some()))
    }

    /// Returns the underlying QUIC connection's process-local stable identifier, or `None` if
    /// the connection has already been dropped or is owned by an isolated helper process.
    pub fn connection_id(&self) -> Option<usize> {
        self.conn
            .as_ref()
            .and_then(|c| c.upgrade())
            .map(|c| c.stable_id())
    }

    /// Clones the underlying blocking stream handle (for separate reader/writer threads).
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            stream: self.stream.try_clone()?,
            peer_id: self.peer_id,
            peer_name: self.peer_name.clone(),
            conn: self.conn.clone(),
        })
    }

    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(dur)
    }

    pub fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.stream.set_write_timeout(dur)
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.stream.shutdown(how)
    }
}

impl fmt::Debug for IrohStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IrohStream")
            .field("peer_id", &self.peer_id)
            .field("peer_name", &self.peer_name)
            .finish()
    }
}

impl Read for IrohStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Read for &IrohStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.stream).read(buf)
    }
}

impl Write for IrohStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl Write for &IrohStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&self.stream).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&self.stream).flush()
    }
}
