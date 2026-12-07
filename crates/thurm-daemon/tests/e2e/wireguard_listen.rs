use std::io::Write as _;
use std::net::{Shutdown, TcpListener, UdpSocket};
use std::os::unix::fs::PermissionsExt as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use thurm_proto::stream::{StreamFrame, read_frame, write_data, write_frame};
use thurm_wg::config::{WgConfig, WgEndpoint, WgPeerConfig};
use thurm_wg::{SecretKey, WgTcpStream, WgTunnel};

use super::*;

fn free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn secret_b64(sk: &SecretKey) -> String {
    BASE64.encode(sk.as_bytes())
}

fn send_wg(s: &mut WgTcpStream, id: u64, request: Request) -> Result<Response, String> {
    s.write_all(&codec::encode(&Envelope { id, request }).unwrap())
        .unwrap();
    loop {
        let frame = codec::read_frame(s).unwrap().expect("wg connection closed");
        if let ServerMessage::Response { id: got, result } = codec::decode(&frame).unwrap()
            && got == id
        {
            return result;
        }
    }
}

fn wg_hello(s: &mut WgTcpStream) {
    let r = send_wg(
        s,
        1,
        Request::Hello {
            client: "e2e-wg-client".into(),
            version: PROTOCOL_VERSION,
            ui: false,
            capabilities: vec![CAP_STREAMS.into()],
        },
    );
    assert!(matches!(r, Ok(Response::Hello { .. })), "{r:?}");
}

fn connect_tunnel(
    cli_sk: SecretKey,
    cli_ip: &str,
    srv_pk: thurm_wg::PublicKey,
    udp_port: u16,
) -> WgTunnel {
    WgTunnel::connect(WgConfig {
        private_key: cli_sk,
        addresses: vec![cli_ip.parse().unwrap()],
        dns: vec![],
        mtu: 1280,
        peer: WgPeerConfig {
            public_key: srv_pk,
            preshared_key: None,
            endpoint: WgEndpoint::Ip(format!("127.0.0.1:{udp_port}").parse().unwrap()),
            allowed_ips: vec!["10.92.0.0/24".parse().unwrap()],
            persistent_keepalive: None,
        },
    })
    .unwrap()
}

fn echo_server() -> (u16, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        if let Ok((mut conn, _)) = listener.accept() {
            let mut rd = conn.try_clone().unwrap();
            let _ = std::io::copy(&mut rd, &mut conn);
            let _ = conn.shutdown(Shutdown::Write);
        }
    });
    (port, handle)
}

fn write_listen_config(
    env: &Env,
    enabled: bool,
    udp_port: u16,
    tcp_port: u16,
    peer_pk_b64: &str,
) {
    let toml = format!(
        r#"
[terminal]
shell = ["/bin/sh"]

[session]
snapshot_interval_secs = 1

[wireguard.listen]
enabled = {enabled}
listen = "127.0.0.1:{udp_port}"
port = {tcp_port}
private_key_file = "~/keys/server.key"
address = "10.92.0.1/24"

[[wireguard.listen.peers]]
name = "iphone-test"
public_key = "{peer_pk_b64}"
allowed_ips = ["10.92.0.2/32"]
"#
    );
    std::fs::write(env.dir.join("config/config.toml"), toml).unwrap();
}

#[test]
fn wireguard_listen_authorized_unauthorized_streams_and_reload() {
    let env = Env::new("wg-listen");
    let keys_dir = env.dir.join("keys");
    std::fs::create_dir_all(&keys_dir).unwrap();
    let srv_sk = SecretKey::generate();
    let srv_pk = srv_sk.public_key();
    let cli_sk = SecretKey::generate();
    let cli_pk_b64 = cli_sk.public_key().to_base64();
    let rogue_sk = SecretKey::generate();

    let key_file = keys_dir.join("server.key");
    std::fs::write(&key_file, format!("{}\n", secret_b64(&srv_sk))).unwrap();
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();

    let udp_port = free_udp_port();
    write_listen_config(&env, true, udp_port, 7297, &cli_pk_b64);

    // Start thurmd with HOME=env.dir to verify ~/... private_key_file expansion.
    let _daemon = env.start_with(&[("HOME", &env.dir)]);

    // 1. Authorized peer connects, Whoami returns PrincipalKind::WireGuard, CreatePane + I/O + StreamOpen succeed.
    let tunnel = connect_tunnel(cli_sk.clone(), "10.92.0.2/24", srv_pk, udp_port);
    let mut rpc = tunnel
        .dial_tcp("10.92.0.1:7297".parse().unwrap(), Duration::from_secs(5))
        .expect("authorized WG peer should connect");
    rpc.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    rpc.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    wg_hello(&mut rpc);

    let whoami = match send_wg(&mut rpc, 2, Request::Whoami) {
        Ok(Response::Whoami(p)) => p,
        other => panic!("unexpected Whoami: {other:?}"),
    };
    assert_eq!(whoami.kind, PrincipalKind::WireGuard);
    assert_eq!(whoami.display, "iphone-test");
    assert_eq!(whoami.node.as_deref(), Some(cli_pk_b64.as_str()));
    assert_eq!(whoami.via.as_deref(), Some("wireguard"));
    assert_eq!(whoami.uid, None);

    // Privileged Request::ReloadConfig must be rejected over WireGuard.
    assert!(
        send_wg(&mut rpc, 3, Request::ReloadConfig).is_err(),
        "ReloadConfig must be denied over WireGuard"
    );

    // CreatePane + Input + Capture work over WireGuard.
    let pane = match send_wg(
        &mut rpc,
        4,
        Request::CreatePane(CreatePane {
            command: Some(vec!["/bin/sh".into()]),
            size: PaneSize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            ..Default::default()
        }),
    ) {
        Ok(Response::PaneCreated { pane }) => pane,
        other => panic!("CreatePane failed: {other:?}"),
    };
    assert!(matches!(
        send_wg(
            &mut rpc,
            5,
            Request::Input {
                pane,
                data: b"echo WG_E2E_MARKER\r".to_vec(),
            }
        ),
        Ok(Response::Ok)
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut captured = String::new();
    while Instant::now() < deadline {
        if let Ok(Response::Text(txt)) = send_wg(
            &mut rpc,
            6,
            Request::Capture {
                pane,
                opts: CaptureOpts {
                    lines: Some(40),
                    scrollback: false,
                    ansi: false,
                },
            },
        ) {
            captured = txt;
            if captured.contains("WG_E2E_MARKER") {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(captured.contains("WG_E2E_MARKER"), "capture={captured:?}");

    // StreamOpen (DialBegin -> StreamOpen -> TCP echo) works over WireGuard.
    let (echo_port, echo_srv) = echo_server();
    let ticket = match send_wg(&mut rpc, 7, Request::DialBegin { port: echo_port }) {
        Ok(Response::Ticket { ticket, .. }) => ticket,
        other => panic!("DialBegin failed: {other:?}"),
    };
    let mut stream_conn = tunnel
        .dial_tcp("10.92.0.1:7297".parse().unwrap(), Duration::from_secs(5))
        .unwrap();
    stream_conn
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream_conn
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    wg_hello(&mut stream_conn);
    assert!(matches!(
        send_wg(&mut stream_conn, 2, Request::StreamOpen { ticket }),
        Ok(Response::Ok)
    ));
    write_data(&mut stream_conn, b"ping-wg").unwrap();
    write_frame(&mut stream_conn, &StreamFrame::End).unwrap();
    let mut echoed = Vec::new();
    while let Some(frame) = read_frame(&mut stream_conn).unwrap() {
        match frame {
            StreamFrame::Data(chunk) => echoed.extend_from_slice(&chunk),
            StreamFrame::End | StreamFrame::Close(_) => break,
        }
    }
    assert_eq!(&echoed, b"ping-wg");
    drop(stream_conn);
    let _ = echo_srv.join();
    let _ = send_wg(&mut rpc, 8, Request::ClosePane { pane });
    drop(rpc);
    tunnel.shutdown();

    // 2. Unauthorized peer (unlisted public key) cannot connect.
    let rogue_tunnel = connect_tunnel(rogue_sk, "10.92.0.3/24", srv_pk, udp_port);
    assert!(
        rogue_tunnel
            .dial_tcp("10.92.0.1:7297".parse().unwrap(), Duration::from_millis(700))
            .is_err(),
        "unauthorized WireGuard peer must be rejected"
    );
    rogue_tunnel.shutdown();

    // 3. ReloadConfig from local Unix client reconfigures (new port), disables, and re-enables.
    let (local, _rx) = env.connect();
    write_listen_config(&env, true, udp_port, 7298, &cli_pk_b64);
    assert!(matches!(
        local.request(Request::ReloadConfig),
        Ok(Response::Ok)
    ));

    let tunnel2 = connect_tunnel(cli_sk.clone(), "10.92.0.2/24", srv_pk, udp_port);
    let mut rpc2 = tunnel2
        .dial_tcp("10.92.0.1:7298".parse().unwrap(), Duration::from_secs(5))
        .expect("reconfigured port 7298 should accept");
    rpc2.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    wg_hello(&mut rpc2);
    assert!(matches!(
        send_wg(&mut rpc2, 2, Request::Whoami),
        Ok(Response::Whoami(p)) if p.kind == PrincipalKind::WireGuard
    ));
    drop(rpc2);
    tunnel2.shutdown();

    // Disable via ReloadConfig -> listener stops.
    write_listen_config(&env, false, udp_port, 7298, &cli_pk_b64);
    assert!(matches!(
        local.request(Request::ReloadConfig),
        Ok(Response::Ok)
    ));
    let tunnel3 = connect_tunnel(cli_sk.clone(), "10.92.0.2/24", srv_pk, udp_port);
    assert!(
        tunnel3
            .dial_tcp("10.92.0.1:7298".parse().unwrap(), Duration::from_millis(700))
            .is_err(),
        "disabled wireguard.listen must reject connections"
    );
    tunnel3.shutdown();

    // Re-enable via ReloadConfig -> listener accepts again.
    write_listen_config(&env, true, udp_port, 7299, &cli_pk_b64);
    assert!(matches!(
        local.request(Request::ReloadConfig),
        Ok(Response::Ok)
    ));
    let tunnel4 = connect_tunnel(cli_sk, "10.92.0.2/24", srv_pk, udp_port);
    let mut rpc4 = tunnel4
        .dial_tcp("10.92.0.1:7299".parse().unwrap(), Duration::from_secs(5))
        .expect("re-enabled port 7299 should accept");
    rpc4.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    wg_hello(&mut rpc4);
    assert!(matches!(
        send_wg(&mut rpc4, 2, Request::Whoami),
        Ok(Response::Whoami(p)) if p.kind == PrincipalKind::WireGuard
    ));
    drop(rpc4);
    tunnel4.shutdown();
}

#[test]
fn wireguard_caller_cannot_set_theme_over_wireguard() {
    let env = Env::new("wg-set-theme");
    let srv_sk = SecretKey::generate();
    let srv_pk = srv_sk.public_key();
    let cli_sk = SecretKey::generate();
    let cli_pk_b64 = cli_sk.public_key().to_base64();

    let key_path = env.dir.join("wg-server.key");
    std::fs::write(&key_path, format!("{}\n", secret_b64(&srv_sk))).unwrap();
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let udp_port = free_udp_port();
    let tcp_port = 7301;
    let config_toml = format!(
        r#"[terminal]
shell = ["/bin/sh"]

[wireguard.listen]
enabled = true
listen = "127.0.0.1:{udp_port}"
address = "10.92.0.1/24"
port = {tcp_port}
mtu = 1280
private_key_file = "{}"

[[wireguard.listen.peers]]
name = "iphone-test"
public_key = "{cli_pk_b64}"
allowed_ips = ["10.92.0.2/32"]
"#,
        key_path.display()
    );
    std::fs::write(env.dir.join("config/config.toml"), &config_toml).unwrap();
    let _daemon = env.start();

    let tunnel = connect_tunnel(cli_sk, "10.92.0.2/24", srv_pk, udp_port);
    let mut rpc = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match tunnel.dial_tcp(
                format!("10.92.0.1:{tcp_port}").parse().unwrap(),
                Duration::from_millis(500),
            ) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("failed to connect to WG listener: {e}"),
            }
        }
    };
    rpc.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    wg_hello(&mut rpc);

    let res = send_wg(
        &mut rpc,
        2,
        Request::SetTheme {
            spec: "dark:catppuccin-mocha".into(),
        },
    );
    assert!(
        res.is_err(),
        "WireGuard peer must be denied Request::SetTheme, got: {res:?}"
    );
    drop(rpc);
    tunnel.shutdown();
}
