//! Bridges an async `iroh` bidirectional QUIC stream onto a blocking `UnixStream` via
//! `thurm_config::unix_socket_pair()`.

use std::io;
use std::os::unix::net::UnixStream;

use iroh::endpoint::{RecvStream, SendStream, VarInt};
use tokio::io::AsyncWriteExt as _;

/// Bridges `(send, recv)` onto a fresh `unix_socket_pair` using two lightweight tasks on `rt`,
/// returning the blocking `UnixStream` end for synchronous callers (`thurm-client`, `thurmd`).
pub(crate) fn bridge_bidi_stream(
    rt: &tokio::runtime::Handle,
    send: SendStream,
    mut recv: RecvStream,
) -> io::Result<UnixStream> {
    let (sync_end, async_end) = thurm_config::unix_socket_pair()?;
    async_end.set_nonblocking(true)?;

    let tokio_sock = {
        let _guard = rt.enter();
        tokio::net::UnixStream::from_std(async_end)?
    };
    let (unix_r, mut unix_w) = tokio_sock.into_split();

    rt.spawn(pump_local_to_quic(unix_r, send));

    rt.spawn(async move {
        match tokio::io::copy(&mut recv, &mut unix_w).await {
            Ok(_) => {
                let _ = unix_w.shutdown().await;
            }
            Err(_) => {
                let _ = recv.stop(VarInt::from_u32(crate::STREAM_ERR_LOCAL_IO));
                let _ = unix_w.shutdown().await;
            }
        }
    });

    Ok(sync_end)
}

async fn pump_local_to_quic<R>(mut local_r: R, mut send: SendStream)
where
    R: tokio::io::AsyncRead + Unpin,
{
    match tokio::io::copy(&mut local_r, &mut send).await {
        Ok(_) => {
            let _ = send.finish();
        }
        Err(_) => {
            let _ = send.reset(VarInt::from_u32(crate::STREAM_ERR_LOCAL_IO));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use iroh::endpoint::{ReadError, ReadToEndError, presets};
    use iroh::{Endpoint, RelayMode};
    use tokio::io::{AsyncRead, ReadBuf};

    use super::*;

    struct FailingReader {
        prefix: Option<&'static [u8]>,
    }

    impl AsyncRead for FailingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if let Some(bytes) = self.prefix.take() {
                buf.put_slice(bytes);
                return Poll::Ready(Ok(()));
            }
            Poll::Ready(Err(io::Error::other("simulated local socket error")))
        }
    }

    #[test]
    fn failed_local_copy_resets_quic_send_stream_instead_of_finishing() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let srv = Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .alpns(vec![crate::ALPN.to_vec()])
                .bind()
                .await
                .unwrap();
            let cli = Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .bind()
                .await
                .unwrap();

            let srv_addr = srv.addr();
            let accept_task = tokio::spawn(async move {
                let inc = srv.accept().await.unwrap();
                let conn = inc.await.unwrap();
                let (_, mut recv_err) = conn.accept_bi().await.unwrap();
                let err = recv_err.read_to_end(1024).await.unwrap_err();
                let (_, mut recv_ok) = conn.accept_bi().await.unwrap();
                let ok = recv_ok.read_to_end(1024).await.unwrap();
                (srv, err, ok)
            });

            let conn = cli.connect(srv_addr, crate::ALPN).await.unwrap();

            // Stream 1: local read fails after partial bytes -> must send RESET_STREAM, not FIN.
            let (send_err, _r1) = conn.open_bi().await.unwrap();
            pump_local_to_quic(
                FailingReader {
                    prefix: Some(b"partial"),
                },
                send_err,
            )
            .await;

            // Stream 2: local read reaches clean EOF -> must send clean FIN.
            let (send_ok, _r2) = conn.open_bi().await.unwrap();
            pump_local_to_quic(std::io::Cursor::new(b"complete".as_slice()), send_ok).await;

            let (srv, err, ok) = accept_task.await.unwrap();
            assert!(
                matches!(
                    err,
                    ReadToEndError::Read(ReadError::Reset(code))
                        if code == VarInt::from_u32(crate::STREAM_ERR_LOCAL_IO)
                ),
                "expected QUIC stream reset with STREAM_ERR_LOCAL_IO, got {err:?}"
            );
            assert_eq!(ok, b"complete");

            cli.close().await;
            srv.close().await;
        });
    }
}
