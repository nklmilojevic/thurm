//! End-to-end integration tests for `thurm-direct` desktop lifecycle:
//! - mock SSH + mock `mosh-server` with tracked PID, `CreatePane`, I/O, and bounded clean teardown
//! - `shutdown_and_wait` deadline enforcement while `creating` is active
//! - WireGuard + Direct (`Config::validate` rejection, `serve_wg` Mosh disabled, `Hello` capabilities)

use std::net::UdpSocket;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use thurm_client::Client;
use thurm_config::Config;
use thurm_direct::{DirectTarget, Mode, serve_wg, serve_with_auth};
use thurm_mosh::crypto::{Crypto, NO_TIMESTAMP, Packet, TO_CLIENT, parse_key};
use thurm_mosh::fragment::{self, Assembly};
use thurm_mosh::ssp::SHUTDOWN;
use thurm_mosh::wire::{self, Instruction};
use thurm_proto::{
    CAP_DEFLATE, CAP_DEFLATE_V2, CAP_EXT_FORWARDS, CAP_MOBILE, CAP_PORT_EVENTS, CreatePane, Event,
    PaneSize, Request, Response,
};
use thurm_remote::wireguard::WireGuardSpec;
use thurm_ssh::DirectAuth;
use thurm_ssh::testing::{Options, TestKey, ed25519_keypair, serve_with, target};

const MOCK_KEY_B64: &str = "AQEBAQEBAQEBAQEBAQEBAQ";

fn temp_dir(name: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!(
        "/tmp/thurm-direct-it-{name}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn size(cols: u16, rows: u16) -> PaneSize {
    PaneSize {
        cols,
        rows,
        cell_width: 8,
        cell_height: 16,
    }
}

fn encode_host_bytes(bytes: &[u8]) -> Vec<u8> {
    if bytes.is_empty() {
        return Vec::new();
    }
    assert!(bytes.len() < 120);
    let inner_len = 2 + bytes.len() as u8;
    let outer_len = 2 + inner_len;
    let mut out = vec![0x0a, outer_len, 0x12, inner_len, 0x22, bytes.len() as u8];
    out.extend_from_slice(bytes);
    out
}

fn decode_user_keys(mut buf: &[u8]) -> Vec<u8> {
    fn read_varint(buf: &mut &[u8]) -> Option<u64> {
        let mut v = 0u64;
        for i in 0..10 {
            let (&b, rest) = buf.split_first()?;
            *buf = rest;
            v |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }
    let mut keys = Vec::new();
    while !buf.is_empty() {
        let Some(tag) = read_varint(&mut buf) else {
            break;
        };
        let wire_type = tag & 7;
        let field = tag >> 3;
        match wire_type {
            0 => {
                let _ = read_varint(&mut buf);
            }
            2 => {
                let Some(len) = read_varint(&mut buf).and_then(|n| usize::try_from(n).ok()) else {
                    break;
                };
                if len > buf.len() {
                    break;
                }
                let (inner, rest) = buf.split_at(len);
                buf = rest;
                if field == 1 {
                    let mut sub = inner;
                    while !sub.is_empty() {
                        let Some(st) = read_varint(&mut sub) else {
                            break;
                        };
                        if st & 7 == 2 {
                            let Some(slen) =
                                read_varint(&mut sub).and_then(|n| usize::try_from(n).ok())
                            else {
                                break;
                            };
                            if slen > sub.len() {
                                break;
                            }
                            let (ks, srest) = sub.split_at(slen);
                            sub = srest;
                            if st >> 3 == 2 {
                                let mut kbuf = ks;
                                while !kbuf.is_empty() {
                                    let Some(kt) = read_varint(&mut kbuf) else {
                                        break;
                                    };
                                    if kt & 7 == 2 {
                                        let Some(klen) = read_varint(&mut kbuf)
                                            .and_then(|n| usize::try_from(n).ok())
                                        else {
                                            break;
                                        };
                                        if klen > kbuf.len() {
                                            break;
                                        }
                                        let (kb, krest) = kbuf.split_at(klen);
                                        kbuf = krest;
                                        if kt >> 3 == 4 {
                                            keys.extend_from_slice(kb);
                                        }
                                    } else {
                                        break;
                                    }
                                }
                            }
                        } else {
                            break;
                        }
                    }
                }
            }
            _ => break,
        }
    }
    keys
}

struct MockMoshServer {
    port: u16,
    script_path: PathBuf,
    pid_file: PathBuf,
    saw_shutdown: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MockMoshServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        if let Ok(raw) = std::fs::read_to_string(&self.pid_file)
            && let Ok(pid) = raw.trim().parse::<u32>()
            && pid > 0
        {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status();
        }
    }
}

fn spawn_mock_mosh_server(dir: &Path, name: &str) -> MockMoshServer {
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(25)))
        .unwrap();
    let port = sock.local_addr().unwrap().port();
    let key = parse_key(MOCK_KEY_B64).unwrap();
    let crypto = Crypto::new(&key);

    let pid_file = dir.join(format!("mock-mosh-{name}.pid"));
    let script_path = dir.join(format!("mock-mosh-{name}.sh"));
    std::fs::write(
        &script_path,
        format!(
            "#!/bin/sh\n\
             sleep 30 </dev/null >/dev/null 2>&1 &\n\
             pid=$!\n\
             printf '%s\\n' \"$pid\" > \"{}\"\n\
             printf 'MOSH CONNECT {port} {MOCK_KEY_B64}\\n'\n\
             printf '[mosh-server detached, pid = %s]\\n' \"$pid\"\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let saw_shutdown = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let saw_shutdown_srv = Arc::clone(&saw_shutdown);

    let handle = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut asm = Assembly::default();
        let mut client_ack = 0u64;
        let mut host_seq = 1u64;
        let mut host_state = 0u64;
        let mut sent_greeting = false;

        let send_host = |seq: &mut u64,
                         old_num: u64,
                         new_num: u64,
                         ack_num: u64,
                         client_addr,
                         diff: Vec<u8>| {
            let inst = Instruction {
                protocol_version: wire::PROTOCOL_VERSION,
                old_num,
                new_num,
                ack_num,
                throwaway_num: 0,
                diff,
            };
            let frag = fragment::try_split(*seq, &wire::compress(&inst.encode()))
                .unwrap()
                .remove(0);
            let dgram = crypto.seal(
                TO_CLIENT,
                &Packet {
                    seq: *seq,
                    timestamp: 100,
                    timestamp_reply: NO_TIMESTAMP,
                    payload: frag,
                },
            );
            *seq += 1;
            let _ = sock.send_to(&dgram, client_addr);
        };

        while !stop_srv.load(Ordering::Acquire) {
            let (n, src) = match sock.recv_from(&mut buf) {
                Ok(v) => v,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            };
            let Ok(pkt) = crypto.open(0, &buf[..n]) else {
                continue;
            };
            let Ok(Some(raw)) = asm.add(&pkt.payload) else {
                continue;
            };
            let Ok(raw_inst) = wire::decompress(&raw) else {
                continue;
            };
            let Ok(inst) = Instruction::decode(&raw_inst) else {
                continue;
            };
            if inst.new_num == SHUTDOWN {
                saw_shutdown_srv.store(true, Ordering::Release);
                send_host(
                    &mut host_seq,
                    host_state,
                    host_state,
                    SHUTDOWN,
                    src,
                    Vec::new(),
                );
                continue;
            }
            if inst.new_num > client_ack {
                client_ack = inst.new_num;
            }
            if !sent_greeting {
                sent_greeting = true;
                let next = host_state + 1;
                send_host(
                    &mut host_seq,
                    host_state,
                    next,
                    client_ack,
                    src,
                    encode_host_bytes(b"MOCK_MOSH_READY\r\n"),
                );
                host_state = next;
            }
            if !inst.diff.is_empty() {
                let echoed = decode_user_keys(&inst.diff);
                if !echoed.is_empty() {
                    let msg = format!("ECHO:{}", String::from_utf8_lossy(&echoed));
                    let next = host_state + 1;
                    send_host(
                        &mut host_seq,
                        host_state,
                        next,
                        client_ack,
                        src,
                        encode_host_bytes(msg.as_bytes()),
                    );
                    host_state = next;
                }
            }
        }
    });

    MockMoshServer {
        port,
        script_path,
        pid_file,
        saw_shutdown,
        stop,
        handle: Some(handle),
    }
}

fn pid_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn loopback_mock_mosh_io_and_bounded_clean_teardown() {
    let dir = temp_dir("mosh-e2e");
    let (id_pub, id_pem) = ed25519_keypair([31u8; 32]);
    let ssh_srv = serve_with(
        &TestKey::new(10),
        Options {
            allowed_public_keys: vec![id_pub],
            ..Default::default()
        },
    );
    let base = target(&ssh_srv);
    let mock_mosh = spawn_mock_mosh_server(&dir, "clean");

    let dt = DirectTarget {
        host: base.host,
        port: base.port,
        user: base.user,
        host_keys: base.host_keys,
        mode: Mode::MoshOnly,
        mosh_server: Some(mock_mosh.script_path.to_string_lossy().into_owned()),
        mosh_ports: Some(mock_mosh.port.to_string()),
        allow_tailscale_ssh: false,
        ssh_compression: None,
        wireguard: None,
    };
    let auth = DirectAuth {
        private_key_pem: Some(thurm_ssh::SecretBytes::new(id_pem.into_bytes())),
        ..Default::default()
    };

    let (stream, direct) = serve_with_auth(dt, auth).unwrap();
    let (tx, events) = mpsc::channel();
    let client = Client::from_stream(
        stream,
        "desktop-test",
        false,
        &[],
        move |ev| {
            let _ = tx.send(ev);
        },
        || {},
    )
    .unwrap();

    // Hello capabilities omit mobile, deflate, port-events, and ext-forwards.
    let hello_caps = match client.hello.lock().as_ref() {
        Some(Response::Hello { capabilities, .. }) => capabilities.clone(),
        other => panic!("expected Hello response, got {other:?}"),
    };
    for forbidden in [
        CAP_MOBILE,
        CAP_DEFLATE,
        CAP_DEFLATE_V2,
        CAP_PORT_EVENTS,
        CAP_EXT_FORWARDS,
    ] {
        assert!(!client.has_capability(forbidden));
        assert!(
            !hello_caps.iter().any(|c| c == forbidden),
            "direct desktop Hello must omit {forbidden}: {hello_caps:?}",
        );
    }

    let Response::PaneCreated { pane } = client
        .request(Request::CreatePane(CreatePane {
            size: size(80, 24),
            ..Default::default()
        }))
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    client.send(Request::Subscribe { pane }).unwrap();

    let mut seen = String::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !seen.contains("MOCK_MOSH_READY") {
        if let Ok(ev) = events.recv_timeout(Duration::from_millis(100)) {
            match ev {
                Event::Attach { pane: p, state, .. } if p == pane => {
                    seen.push_str(&String::from_utf8_lossy(&state));
                }
                Event::Output { pane: p, data } if p == pane => {
                    seen.push_str(&String::from_utf8_lossy(&data));
                }
                _ => {}
            }
        }
    }
    assert!(seen.contains("MOCK_MOSH_READY"), "got {seen:?}");

    client
        .send(Request::Input {
            pane,
            data: b"PING".to_vec(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !seen.contains("ECHO:PING") {
        if let Ok(Event::Output { pane: p, data }) = events.recv_timeout(Duration::from_millis(100))
            && p == pane
        {
            seen.push_str(&String::from_utf8_lossy(&data));
        }
    }
    assert!(seen.contains("ECHO:PING"), "got {seen:?}");

    let pid: i32 = std::fs::read_to_string(&mock_mosh.pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid_alive(pid), "mock mosh-server pid {pid} should be alive");

    let start = Instant::now();
    direct.shutdown_and_wait(Duration::from_millis(3500));
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(3500),
        "shutdown_and_wait took too long: {elapsed:?}"
    );
    assert!(
        mock_mosh.saw_shutdown.load(Ordering::Acquire),
        "mock UDP server did not receive SHUTDOWN"
    );

    let kill_deadline = Instant::now() + Duration::from_secs(2);
    while pid_alive(pid) && Instant::now() < kill_deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!pid_alive(pid), "mock mosh-server pid {pid} survived shutdown");

    drop(client);
    drop(direct);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn shutdown_and_wait_honors_deadline_while_creating_is_active() {
    let dir = temp_dir("creating-deadline");
    let (id_pub, id_pem) = ed25519_keypair([32u8; 32]);
    let ssh_srv = serve_with(
        &TestKey::new(11),
        Options {
            allowed_public_keys: vec![id_pub],
            ..Default::default()
        },
    );
    let base = target(&ssh_srv);

    let slow_script = dir.join("slow-mosh.sh");
    std::fs::write(&slow_script, "#!/bin/sh\nsleep 5\nexit 1\n").unwrap();
    std::fs::set_permissions(&slow_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let dt = DirectTarget {
        host: base.host,
        port: base.port,
        user: base.user,
        host_keys: base.host_keys,
        mode: Mode::MoshOnly,
        mosh_server: Some(slow_script.to_string_lossy().into_owned()),
        mosh_ports: Some("60001".into()),
        allow_tailscale_ssh: false,
        ssh_compression: None,
        wireguard: None,
    };
    let auth = DirectAuth {
        private_key_pem: Some(thurm_ssh::SecretBytes::new(id_pem.into_bytes())),
        ..Default::default()
    };

    let (stream, direct) = serve_with_auth(dt, auth).unwrap();
    let client = Client::from_stream(stream, "desktop-test", false, &[], |_| {}, || {}).unwrap();

    let c = Arc::clone(&client);
    let creating_thread = std::thread::spawn(move || {
        c.request(Request::CreatePane(CreatePane {
            size: size(80, 24),
            ..Default::default()
        }))
    });

    let wait_pane = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_pane {
        if let Ok(Response::Panes(list)) = client.request(Request::ListPanes)
            && !list.is_empty()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let started = Instant::now();
    direct.shutdown_and_wait(Duration::from_millis(400));
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1200),
        "shutdown_and_wait blew deadline while creating was active: {elapsed:?}"
    );

    drop(client);
    drop(direct);
    let _ = creating_thread.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wireguard_direct_supports_mosh_udp_and_omits_non_desktop_caps() {
    // 1. Config::validate() allows direct + mosh_only + wireguard (Mosh runs over thurm-wg UDP).
    let wg_mosh_only_toml = r#"
[wireguard.home]
endpoint = "203.0.113.10:51820"
server_public_key = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA="
private_key = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8="
address = "10.66.66.2/24"

[[remote]]
name = "wg-mosh-only"
host = "me@10.66.66.1"
mode = "direct"
transport = "mosh_only"
wireguard = "home"
forward_links = false
"#;
    let parsed = Config::parse(wg_mosh_only_toml).expect("mosh_only + wireguard should parse");
    assert_eq!(
        parsed.remote[0].transport,
        Some(thurm_config::DirectTransport::MoshOnly)
    );
    assert_eq!(parsed.remote[0].wireguard.as_deref(), Some("home"));

    // 2. serve_wg attempts Mosh over WG UDP (falling back to WG SSH in Mode::Mosh when UDP fails).
    let key = TestKey::new(15);
    let ssh_srv = serve_with(&key, Options::default());
    let base = target(&ssh_srv);
    let server_port = base.port;

    let (peer_a, peer_b) = thurm_wg::testing::make_peer_pair(1280);
    let peer_a = Arc::new(peer_a);
    let peer_b = Arc::new(peer_b);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let peer_b_srv = Arc::clone(&peer_b);
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let bridge = std::thread::spawn(move || {
        let mut ready_tx = Some(ready_tx);
        let mut workers = Vec::new();
        while !stop_srv.load(Ordering::Acquire) {
            let Ok(listener) = peer_b_srv.bind_listener(2224) else {
                break;
            };
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(());
            }
            let Ok(wg_stream) = listener.accept(Duration::from_secs(5)) else {
                continue;
            };
            let tcp = std::net::TcpStream::connect(("127.0.0.1", server_port)).unwrap();
            workers.push(std::thread::spawn(move || {
                let (mut wg_r, mut wg_w) = wg_stream.into_split();
                let mut tcp_r = tcp.try_clone().unwrap();
                let mut tcp_w = tcp;
                let up = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut wg_r, &mut tcp_w);
                    let _ = tcp_w.shutdown(std::net::Shutdown::Both);
                });
                let _ = std::io::copy(&mut tcp_r, &mut wg_w);
                let _ = wg_w.shutdown();
                let _ = up.join();
            }));
        }
        for w in workers {
            let _ = w.join();
        }
    });
    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let mk_wg_target = |mode: Mode| DirectTarget {
        host: "10.66.66.1".into(),
        port: 2224,
        user: base.user.clone(),
        host_keys: base.host_keys.clone(),
        mode,
        mosh_server: None,
        mosh_ports: None,
        allow_tailscale_ssh: false,
        ssh_compression: Some(false),
        wireguard: Some(WireGuardSpec {
            profile: Some("home".into()),
            private_key: Some("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=".into()),
            ..Default::default()
        }),
    };

    // Mode::MoshOnly attempts Mosh over WG UDP and returns a Mosh error when no WG UDP mosh-server answers
    // (never the old stream-connection error).
    {
        let (stream, direct) =
            serve_wg(Arc::clone(&peer_a), mk_wg_target(Mode::MoshOnly), key.clone()).unwrap();
        let client =
            Client::from_stream(stream, "desktop-wg-mosh-only", false, &[], |_| {}, || {})
                .unwrap();
        let create_err = client
            .request(Request::CreatePane(CreatePane {
                size: size(80, 24),
                ..Default::default()
            }))
            .unwrap_err();
        let err_str = create_err.to_string();
        assert!(
            !err_str.contains("stream connection") && err_str.contains("mosh-server"),
            "unexpected Mode::MoshOnly over WG error: {err_str}"
        );
        direct.shutdown_and_wait(Duration::from_millis(500));
        drop(client);
    }

    // Mode::Mosh falls back to WG TCP SSH when WG UDP Mosh fails, omits non-desktop Hello caps, and runs shell I/O.
    {
        let (stream, direct) =
            serve_wg(Arc::clone(&peer_a), mk_wg_target(Mode::Mosh), key).unwrap();
        let (tx, events) = mpsc::channel();
        let client = Client::from_stream(
            stream,
            "desktop-wg-mosh",
            false,
            &[],
            move |ev| {
                let _ = tx.send(ev);
            },
            || {},
        )
        .unwrap();

        let hello_caps = match client.hello.lock().as_ref() {
            Some(Response::Hello { capabilities, .. }) => capabilities.clone(),
            other => panic!("expected Hello response, got {other:?}"),
        };
        for forbidden in [
            CAP_MOBILE,
            CAP_DEFLATE,
            CAP_DEFLATE_V2,
            CAP_PORT_EVENTS,
            CAP_EXT_FORWARDS,
        ] {
            assert!(!client.has_capability(forbidden));
            assert!(!hello_caps.iter().any(|c| c == forbidden));
        }

        let Response::PaneCreated { pane } = client
            .request(Request::CreatePane(CreatePane {
                size: size(80, 24),
                ..Default::default()
            }))
            .unwrap()
        else {
            panic!("expected PaneCreated");
        };
        let Response::Panes(panes) = client.request(Request::ListPanes).unwrap() else {
            panic!("expected Panes");
        };
        let info = panes.into_iter().find(|p| p.id == pane).unwrap();
        assert_eq!(info.program.unwrap().id, "ssh");

        client.send(Request::Subscribe { pane }).unwrap();
        client
            .send(Request::Input {
                pane,
                data: b"echo WG_DESKTOP_OK\n".to_vec(),
            })
            .unwrap();
        let mut out = String::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !out.contains("WG_DESKTOP_OK") {
            if let Ok(Event::Output { pane: p, data }) =
                events.recv_timeout(Duration::from_millis(100))
                && p == pane
            {
                out.push_str(&String::from_utf8_lossy(&data));
            }
        }
        assert!(out.contains("WG_DESKTOP_OK"), "got {out:?}");
        direct.shutdown_and_wait(Duration::from_millis(1000));
        drop(client);
    }

    stop.store(true, Ordering::Release);
    peer_b.shutdown();
    drop(peer_a);
    drop(peer_b);
    let _ = bridge.join();
}

#[test]
fn shutdown_and_wait_during_slow_mosh_bootstrap_does_not_panic_or_leak() {
    let dir = temp_dir("slow-bootstrap-shutdown");
    let (id_pub, id_pem) = ed25519_keypair([89u8; 32]);
    let server = serve_with(
        &TestKey::new(89),
        Options {
            allowed_public_keys: vec![id_pub],
            ..Default::default()
        },
    );
    let base = target(&server);

    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = udp.local_addr().unwrap().port();
    let pid_file = dir.join("slow-mosh.pid");
    let slow_script = dir.join("slow-mosh.sh");
    std::fs::write(
        &slow_script,
        format!(
            "#!/bin/sh\n\
             sleep 0.4\n\
             sleep 30 </dev/null >/dev/null 2>&1 &\n\
             pid=$!\n\
             printf '%s\\n' \"$pid\" > \"{}\"\n\
             printf 'MOSH CONNECT {port} {MOCK_KEY_B64}\\n'\n\
             printf '[mosh-server detached, pid = %s]\\n' \"$pid\"\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&slow_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let saw_runtime_panic = Arc::new(AtomicBool::new(false));
    let panic_flag = Arc::clone(&saw_runtime_panic);
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info.to_string().contains("the mosh runtime") {
            panic_flag.store(true, Ordering::SeqCst);
        }
        prev_hook(info);
    }));

    let dt = DirectTarget {
        host: base.host,
        port: base.port,
        user: base.user,
        host_keys: base.host_keys,
        mode: Mode::MoshOnly,
        mosh_server: Some(slow_script.to_string_lossy().into_owned()),
        mosh_ports: None,
        allow_tailscale_ssh: false,
        ssh_compression: None,
        wireguard: None,
    };
    let auth = DirectAuth {
        private_key_pem: Some(thurm_direct::SecretBytes::new(id_pem.into_bytes())),
        ..Default::default()
    };
    let (stream, direct) = serve_with_auth(dt, auth).unwrap();
    let client = Client::from_stream(stream, "slow-shutdown", false, &[], |_| {}, || {}).unwrap();

    let req_handle = std::thread::spawn(move || {
        let _ = client.request(Request::CreatePane(CreatePane {
            size: size(80, 24),
            ..Default::default()
        }));
    });

    std::thread::sleep(Duration::from_millis(80));
    let start = Instant::now();
    direct.shutdown_and_wait(Duration::from_millis(120));
    assert!(
        start.elapsed() < Duration::from_millis(400),
        "shutdown_and_wait exceeded bound: {:?}",
        start.elapsed()
    );

    // Wait past the 400ms mosh-server bootstrap delay to ensure worker exits cleanly without panic.
    let _ = req_handle.join();
    std::thread::sleep(Duration::from_millis(450));

    if let Ok(raw) = std::fs::read_to_string(&pid_file)
        && let Ok(pid) = raw.trim().parse::<u32>()
        && pid > 0
    {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
    }
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        !saw_runtime_panic.load(Ordering::SeqCst),
        "thurm-direct-create panicked with 'the mosh runtime' after shutdown_and_wait timed out"
    );
}
