//! Lazy-loaded Iroh 1.7 peer-to-peer QUIC transport for Thurm's browser client (`wasm32`).
//!
//! Kept in a separate crate and WASM artifact (`thurm_web_iroh`) so Tailscale-only browser users
//! pay zero bundle overhead. The wire protocol over the opened bidirectional QUIC stream is
//! identical to `thurm-web`'s 4-byte length-prefixed `thurm-proto` postcard frames.

/// ALPN protocol identifier matching `thurm_iroh::ALPN`.
pub const ALPN: &[u8] = b"thurm/1";

/// Validated remote Iroh connection target parsed from the browser UI or `#iroh=` hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedTarget {
    pub endpoint_id: String,
    pub relay_url: Option<String>,
}

/// Validates a 32-byte Ed25519 secret-key seed, rejecting wrong lengths and all-zero seeds.
pub fn validate_seed(seed: &[u8]) -> Result<[u8; 32], String> {
    let arr: [u8; 32] = seed
        .try_into()
        .map_err(|_| format!("iroh seed must be 32 bytes (got {})", seed.len()))?;
    if arr.iter().all(|&b| b == 0) {
        return Err("iroh seed must not be all zeros".to_owned());
    }
    Ok(arr)
}

/// Validates and normalizes an Iroh remote endpoint ID and optional `https://` relay URL.
pub fn validate_target(
    remote_endpoint_id: &str,
    relay_url: Option<&str>,
) -> Result<ValidatedTarget, String> {
    let endpoint_id = thurm_config::validate_iroh_endpoint_id(remote_endpoint_id)?;
    let relay_url = match relay_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(thurm_config::validate_iroh_relay_url(raw)?),
        None => None,
    };
    Ok(ValidatedTarget {
        endpoint_id,
        relay_url,
    })
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::str::FromStr as _;

    use futures_channel::{mpsc, oneshot};
    use futures_util::future::{FutureExt as _, Shared};
    use futures_util::StreamExt as _;
    use iroh::endpoint::{ConnectError, ConnectingError, ConnectionError, VarInt, WriteError, presets};
    use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, RelayUrl, SecretKey, TransportAddr};
    use js_sys::{Function, Object, Reflect, Uint8Array};
    use wasm_bindgen::prelude::*;
    use wasm_bindgen_futures::spawn_local;
    use zeroize::Zeroizing;

    use crate::{ALPN, validate_seed, validate_target};

    /// Application close codes shared with `thurm-iroh`.
    const CLOSE_UNAUTHORIZED: u32 = 0x403;
    const CLOSE_REVOKED: u32 = 0x410;
    const CLOSE_TOO_MANY_CONNS: u32 = 0x429;

    /// Maximum queued outgoing byte chunks before backpressure rejects writes.
    const MAX_OUTGOING_CHUNKS: usize = 64;
    /// Maximum single read chunk pulled from the QUIC receive stream.
    const READ_CHUNK_BYTES: usize = 64 * 1024;

    fn classify_connection_error(err: &ConnectionError) -> (&'static str, String) {
        if let ConnectionError::ApplicationClosed(close) = err {
            if close.error_code == VarInt::from_u32(CLOSE_UNAUTHORIZED) {
                return ("unauthorized", "unauthorized".to_owned());
            }
            if close.error_code == VarInt::from_u32(CLOSE_REVOKED) {
                return ("revoked", "revoked".to_owned());
            }
            if close.error_code == VarInt::from_u32(CLOSE_TOO_MANY_CONNS) {
                return ("too_many_connections", "too many connections".to_owned());
            }
        }
        ("closed", format!("{err}"))
    }

    fn classify_connect_error(err: &ConnectError) -> (&'static str, String) {
        match err {
            ConnectError::Connection { source, .. } => classify_connection_error(source),
            ConnectError::Connecting {
                source: ConnectingError::ConnectionError { source, .. },
                ..
            } => classify_connection_error(source),
            other => ("closed", format!("iroh connect failed: {other}")),
        }
    }

    fn classify_write_error(err: &WriteError, close_reason: Option<ConnectionError>) -> (&'static str, String) {
        if let WriteError::ConnectionLost(conn_err) = err {
            return classify_connection_error(conn_err);
        }
        if let Some(reason) = close_reason {
            return classify_connection_error(&reason);
        }
        ("closed", format!("iroh write failed: {err}"))
    }

    fn typed_js_error(kind: &str, message: &str) -> JsValue {
        let obj = Object::new();
        let _ = Reflect::set(&obj, &JsValue::from_str("kind"), &JsValue::from_str(kind));
        let _ = Reflect::set(
            &obj,
            &JsValue::from_str("message"),
            &JsValue::from_str(message),
        );
        obj.into()
    }

    /// Derives the canonical 64-character lowercase hex `EndpointId` for a 32-byte Ed25519 seed.
    #[wasm_bindgen]
    pub fn derive_endpoint_id(seed: &[u8]) -> Result<String, JsValue> {
        let arr = Zeroizing::new(validate_seed(seed).map_err(|e| typed_js_error("invalid", &e))?);
        let sk = SecretKey::from_bytes(&arr);
        Ok(sk.public().to_string())
    }

    /// Returns the TLS 1.3 key-exchange groups offered by this browser WASM build in preference order.
    #[wasm_bindgen]
    pub fn tls_key_exchange_groups() -> Vec<String> {
        iroh::tls::default_provider()
            .kx_groups
            .iter()
            .map(|group| format!("{:?}", group.name()))
            .collect()
    }

    struct InnerState {
        tx: Option<mpsc::Sender<Vec<u8>>>,
        endpoint: Option<Endpoint>,
        close_cb: Option<Function>,
        /// Resolves once `endpoint.close().await` completes (shared between `notify_close` and
        /// `IrohWebClient::shutdown` so the browser holds its identity lock until teardown ends).
        closed_done: Option<Shared<oneshot::Receiver<()>>>,
        closed: bool,
    }

    fn begin_endpoint_close(state: &Rc<RefCell<InnerState>>) -> Option<Shared<oneshot::Receiver<()>>> {
        let mut s = state.borrow_mut();
        s.closed = true;
        s.tx = None;
        if let Some(done) = s.closed_done.clone() {
            return Some(done);
        }
        let ep = s.endpoint.take()?;
        let (done_tx, done_rx) = oneshot::channel();
        let shared = done_rx.shared();
        s.closed_done = Some(shared.clone());
        drop(s);
        spawn_local(async move {
            ep.close().await;
            let _ = done_tx.send(());
        });
        Some(shared)
    }

    /// Active browser-to-`thurmd` Iroh QUIC session owning one bidirectional stream.
    #[wasm_bindgen]
    pub struct IrohWebClient {
        local_endpoint_id: String,
        state: Rc<RefCell<InnerState>>,
    }

    #[wasm_bindgen]
    impl IrohWebClient {
        /// Connects to `remote_endpoint_id` over Iroh QUIC (`ALPN = "thurm/1"`) and opens one
        /// bidirectional stream carrying `thurm-proto` length-prefixed frames.
        ///
        /// - `on_message(Uint8Array)` is called with each chunk read from the remote daemon.
        /// - `on_close(kind: string, detail: string)` is called once with a structured close kind
        ///   (`"unauthorized" | "revoked" | "too_many_connections" | "closed"`).
        #[wasm_bindgen]
        pub async fn connect(
            seed: Vec<u8>,
            remote_endpoint_id: String,
            relay_url: Option<String>,
            on_message: Function,
            on_close: Function,
        ) -> Result<IrohWebClient, JsValue> {
            let seed = Zeroizing::new(seed);
            let seed_arr = Zeroizing::new(
                validate_seed(&seed).map_err(|e| typed_js_error("invalid", &e))?,
            );
            drop(seed);
            let target = validate_target(&remote_endpoint_id, relay_url.as_deref())
                .map_err(|e| typed_js_error("invalid", &e))?;

            let remote_id = EndpointId::from_str(&target.endpoint_id)
                .map_err(|e| typed_js_error("invalid", &format!("invalid remote endpoint_id: {e}")))?;
            let parsed_relay = match target.relay_url.as_deref() {
                Some(raw) => Some(
                    RelayUrl::from_str(raw)
                        .map_err(|e| typed_js_error("invalid", &format!("invalid relay_url: {e}")))?,
                ),
                None => None,
            };

            let sk = SecretKey::from_bytes(&seed_arr);
            let local_endpoint_id = sk.public().to_string();

            let mut builder = Endpoint::builder(presets::N0).secret_key(sk);
            if let Some(ref relay) = parsed_relay {
                builder = builder.relay_mode(RelayMode::Custom(RelayMap::from(relay.clone())));
            }
            let endpoint = builder
                .bind()
                .await
                .map_err(|e| typed_js_error("closed", &format!("bind browser iroh endpoint: {e}")))?;

            let addr = match parsed_relay {
                Some(relay) => EndpointAddr::from_parts(remote_id, [TransportAddr::Relay(relay)]),
                None => EndpointAddr::from(remote_id),
            };

            let conn = match endpoint.connect(addr, ALPN).await {
                Ok(c) => c,
                Err(e) => {
                    let (kind, msg) = classify_connect_error(&e);
                    endpoint.close().await;
                    return Err(typed_js_error(kind, &msg));
                }
            };

            let (mut send_stream, mut recv_stream) = match conn.open_bi().await {
                Ok(streams) => streams,
                Err(e) => {
                    let (kind, msg) = classify_connection_error(&e);
                    endpoint.close().await;
                    return Err(typed_js_error(kind, &msg));
                }
            };

            let (tx, mut rx) = mpsc::channel::<Vec<u8>>(MAX_OUTGOING_CHUNKS);
            let state = Rc::new(RefCell::new(InnerState {
                tx: Some(tx),
                endpoint: Some(endpoint),
                close_cb: Some(on_close),
                closed_done: None,
                closed: false,
            }));

            let notify_close = {
                let state = Rc::clone(&state);
                move |kind: &str, reason: String| {
                    let cb = state.borrow_mut().close_cb.take();
                    let _ = begin_endpoint_close(&state);
                    if let Some(cb) = cb {
                        let _ = cb.call2(
                            &JsValue::NULL,
                            &JsValue::from_str(kind),
                            &JsValue::from_str(&reason),
                        );
                    }
                }
            };

            // Outgoing writer pump: inspects `WriteError::ConnectionLost` and `conn.close_reason()`
            // so daemon revocation (`0x410`) is never masked as a generic `"connection lost"`.
            let conn_writer = conn.clone();
            let notify_write_close = notify_close.clone();
            spawn_local(async move {
                while let Some(chunk) = rx.next().await {
                    if let Err(e) = send_stream.write_all(&chunk).await {
                        let (kind, msg) = classify_write_error(&e, conn_writer.close_reason());
                        notify_write_close(kind, msg);
                        return;
                    }
                }
                let _ = send_stream.finish();
            });

            // Incoming reader pump.
            let notify_read_close = notify_close;
            spawn_local(async move {
                let mut buf = vec![0u8; READ_CHUNK_BYTES];
                loop {
                    match recv_stream.read(&mut buf).await {
                        Ok(Some(0)) => continue,
                        Ok(Some(n)) => {
                            let view = Uint8Array::from(&buf[..n]);
                            if on_message.call1(&JsValue::NULL, &view.into()).is_err() {
                                notify_read_close("closed", "js on_message callback threw".to_owned());
                                return;
                            }
                        }
                        Ok(None) => {
                            let (kind, reason) = conn
                                .close_reason()
                                .map(|r| classify_connection_error(&r))
                                .unwrap_or(("closed", "iroh stream closed".to_owned()));
                            notify_read_close(kind, reason);
                            return;
                        }
                        Err(e) => {
                            let (kind, reason) = conn
                                .close_reason()
                                .map(|r| classify_connection_error(&r))
                                .unwrap_or(("closed", format!("iroh read error: {e}")));
                            notify_read_close(kind, reason);
                            return;
                        }
                    }
                }
            });

            Ok(IrohWebClient {
                local_endpoint_id,
                state,
            })
        }

        /// Canonical 64-character hex `EndpointId` of this browser client.
        #[wasm_bindgen]
        pub fn local_endpoint_id(&self) -> String {
            self.local_endpoint_id.clone()
        }

        /// Enqueues raw frame bytes to be sent over the QUIC bidirectional stream.
        #[wasm_bindgen]
        pub fn send(&self, data: &[u8]) -> Result<(), JsValue> {
            let mut s = self.state.borrow_mut();
            let Some(tx) = s.tx.as_mut() else {
                return Err(JsValue::from_str("iroh stream is closed"));
            };
            tx.try_send(data.to_vec())
                .map_err(|e| JsValue::from_str(&format!("iroh send queue full or closed: {e}")))
        }

        /// Initiates closing the QUIC stream and browser Iroh endpoint without firing `on_close`.
        #[wasm_bindgen]
        pub fn close(&self) {
            self.state.borrow_mut().close_cb = None;
            let _ = begin_endpoint_close(&self.state);
        }

        /// Closes the QUIC stream and awaits full `Endpoint::close()` completion so the browser
        /// can hold its exclusive identity lock until relay teardown finishes.
        #[wasm_bindgen]
        pub async fn shutdown(&self) {
            self.state.borrow_mut().close_cb = None;
            if let Some(done) = begin_endpoint_close(&self.state) {
                let _ = done.await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_seed_rejects_wrong_length_and_all_zero() {
        assert!(validate_seed(&[1u8; 31]).is_err());
        assert!(validate_seed(&[1u8; 33]).is_err());
        assert!(validate_seed(&[0u8; 32]).is_err());
        assert_eq!(validate_seed(&[7u8; 32]).unwrap(), [7u8; 32]);
    }

    #[test]
    fn validate_target_validates_id_and_enforces_https_relay() {
        let lower = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";

        let ok = validate_target(lower, Some("https://relay.example.com")).unwrap();
        assert_eq!(ok.endpoint_id, lower);
        assert_eq!(ok.relay_url.as_deref(), Some("https://relay.example.com"));

        assert!(validate_target("not-hex", None).is_err());
        assert!(validate_target(&lower.to_ascii_uppercase(), None).is_err());
        assert!(validate_target(lower, Some("http://relay.example.com")).is_err());
        assert!(validate_target(lower, Some("https://user:pass@relay.example.com")).is_err());
        assert!(validate_target(lower, Some("https://relay.example.com?token=x")).is_err());
    }
}
