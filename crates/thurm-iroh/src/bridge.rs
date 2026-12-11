//! Bridges an async `iroh` bidirectional QUIC stream onto a blocking `UnixStream` via
//! `thurm_config::unix_socket_pair()`.

use std::io;
use std::os::unix::net::UnixStream;

use iroh::endpoint::{RecvStream, SendStream};
use tokio::io::AsyncWriteExt as _;

/// Bridges `(send, recv)` onto a fresh `unix_socket_pair` using two lightweight tasks on `rt`,
/// returning the blocking `UnixStream` end for synchronous callers (`thurm-client`, `thurmd`).
pub(crate) fn bridge_bidi_stream(
    rt: &tokio::runtime::Handle,
    mut send: SendStream,
    mut recv: RecvStream,
) -> io::Result<UnixStream> {
    let (sync_end, async_end) = thurm_config::unix_socket_pair()?;
    async_end.set_nonblocking(true)?;

    let tokio_sock = {
        let _guard = rt.enter();
        tokio::net::UnixStream::from_std(async_end)?
    };
    let (mut unix_r, mut unix_w) = tokio_sock.into_split();

    rt.spawn(async move {
        let _ = tokio::io::copy(&mut unix_r, &mut send).await;
        let _ = send.finish();
    });

    rt.spawn(async move {
        let _ = tokio::io::copy(&mut recv, &mut unix_w).await;
        let _ = unix_w.shutdown().await;
    });

    Ok(sync_end)
}
