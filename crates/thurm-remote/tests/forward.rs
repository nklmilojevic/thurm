//! Forwards carrying real connections, through a stand-in daemon whose streams echo (see
//! `support/tailnet_fakes.rs`).

#[path = "support/tailnet_fakes.rs"]
#[allow(dead_code)]
mod fakes;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use thurm_remote::forward::Forwards;

fn dir(name: &str) -> PathBuf {
    // Short: a Unix socket path has a length limit.
    let d = PathBuf::from(format!("/tmp/tfw-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Whether the peer ended `conn` within a few seconds.
fn ended(conn: &mut TcpStream) -> bool {
    conn.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut buf = [0u8; 64];
    while Instant::now() < deadline {
        match conn.read(&mut buf) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => return true,
        }
    }
    false
}

#[test]
fn closing_a_forward_ends_its_open_connections() {
    let d = dir("close");
    let socket = d.join("d.sock");
    fakes::daemon(&socket);
    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone());
    f.check("devbox").unwrap();
    let (fw, _) = f.open("devbox", 5173, Some(0)).unwrap();

    let mut conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
    conn.write_all(b"ping").unwrap();
    let mut got = [0u8; 4];
    conn.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping", "carried through the stream");

    // Closed while the connection is open and idle: it ends, it doesn't keep its access.
    f.close(fw.id).unwrap();
    assert!(ended(&mut conn), "the connection outlived its forward");

    // The same when the host goes away.
    let (fw, _) = f.open("devbox", 5174, Some(0)).unwrap();
    let mut conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
    conn.write_all(b"pong").unwrap();
    conn.read_exact(&mut got).unwrap();
    f.retain_hosts(&[]);
    assert!(ended(&mut conn), "the connection outlived its host");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_forward_counts_its_connections_and_tells_of_changes() {
    let d = dir("count");
    let socket = d.join("d.sock");
    fakes::daemon(&socket);
    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone());
    f.check("devbox").unwrap();
    let (fw, _) = f.open("devbox", 5173, Some(0)).unwrap();
    // What each notice found the forward carrying, in the order they came.
    let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (heard, counted, id) = (told.clone(), f.clone(), fw.id);
    f.on_connections(move || {
        let now = counted.connections().get(&id).copied();
        heard.lock().unwrap().push(now);
    });
    assert_eq!(f.connections().get(&fw.id), Some(&0));
    assert!(told.lock().unwrap().is_empty());

    let roundtrip = |conn: &mut TcpStream| {
        conn.write_all(b"ping").unwrap();
        let mut got = [0u8; 4];
        conn.read_exact(&mut got).unwrap();
    };
    let mut one = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
    let mut two = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
    roundtrip(&mut one);
    roundtrip(&mut two);
    assert_eq!(f.connections().get(&fw.id), Some(&2));
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    // A notice that found both: those of the two coming have all been sent by then, or are
    // this one.
    until("the connections were not told of", &|| {
        told.lock().unwrap().last() == Some(&Some(2))
    });
    // Two that came together are told of together, not one by one.
    assert!(told.lock().unwrap().len() <= 2);

    drop(one);
    until("a connection that ended is still counted", &|| {
        f.connections().get(&fw.id) == Some(&1)
    });
    // Only a notice sent for the connection that ended finds one left: a late one for the two
    // that came would have found two.
    until("the connection that ended was not told of", &|| {
        told.lock().unwrap().last() == Some(&Some(1))
    });
    f.close(fw.id).unwrap();
    assert!(
        f.connections().is_empty(),
        "a closed forward is not counted"
    );
    drop(two);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_link_to_one_loopback_dials_that_one() {
    use thurm_proto::stream::Loopback;
    let d = dir("family");
    let socket = d.join("d.sock");
    fakes::daemon(&socket);
    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone());
    f.check("devbox").unwrap();
    let dials = |port| {
        fakes::DIALS
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| *p == port)
            .map(|(_, at)| *at)
            .collect::<Vec<_>>()
    };
    let roundtrip = |local: u16| {
        let mut conn = TcpStream::connect(("127.0.0.1", local)).unwrap();
        conn.write_all(b"ping").unwrap();
        let mut got = [0u8; 4];
        conn.read_exact(&mut got).unwrap();
    };
    // The host has one program on 127.0.0.1:4000 and another on [::1]:4000.
    let (v6, _) = f
        .open_for("devbox", 4000, Some(0), Some("http://[::1]:4000/"))
        .unwrap();
    let (any, new) = f
        .open_for("devbox", 4000, Some(0), Some("http://localhost:4000/"))
        .unwrap();
    assert!(new, "a localhost link reused the [::1] forward");
    let (v4, new) = f
        .open_for("devbox", 4000, Some(0), Some("http://127.0.0.1:4000/"))
        .unwrap();
    assert!(new, "a 127.0.0.1 link reused another forward");
    assert_eq!(
        (v6.at, any.at, v4.at),
        (Loopback::V6, Loopback::Any, Loopback::V4)
    );
    roundtrip(v6.local);
    assert_eq!(dials(4000), [Loopback::V6]);
    roundtrip(v4.local);
    roundtrip(any.local);
    assert_eq!(dials(4000), [Loopback::V6, Loopback::V4, Loopback::Any]);
    // Opened again for an [::1] link: the [::1] forward, no other.
    let (again, new) = f
        .open_for("devbox", 4000, Some(0), Some("http://[::1]:4000/x"))
        .unwrap();
    assert!(!new);
    assert_eq!(again.id, v6.id);
    for fw in [v6, any, v4] {
        f.close(fw.id).unwrap();
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_forward_carries_a_bounded_number_of_connections() {
    let d = dir("cap");
    // A daemon that never answers: each connection's worker waits on it.
    let socket = d.join("mute.sock");
    let _mute = UnixListener::bind(&socket).unwrap();
    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone()).with_max_connections(2);
    let (fw, _) = f.open("devbox", 6000, Some(0)).unwrap();

    let mut held: Vec<TcpStream> = (0..2)
        .map(|_| TcpStream::connect(("127.0.0.1", fw.local)).unwrap())
        .collect();
    // Let the accept loop take both before the third arrives.
    std::thread::sleep(Duration::from_millis(300));
    let mut extra = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
    assert!(
        ended(&mut extra),
        "a connection over the limit got a worker"
    );
    for c in &mut held {
        c.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let mut b = [0u8; 1];
        let r = c.read(&mut b);
        assert!(
            matches!(&r, Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)),
            "a connection within the limit was dropped: {r:?}"
        );
    }
    f.close(fw.id).unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_host_that_moves_drops_its_connection_and_forwards() {
    let d = dir("moved");
    let socket = d.join("d.sock");
    fakes::daemon(&socket);
    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone());
    f.check("devbox").unwrap();
    assert!(f.connected("devbox"));
    let (fw, _) = f.open("devbox", 5175, Some(0)).unwrap();
    let mut conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
    conn.write_all(b"ping").unwrap();
    let mut got = [0u8; 4];
    conn.read_exact(&mut got).unwrap();

    // Its [[remote]] now points elsewhere: nothing opened for the old destination stays.
    f.host_moved("devbox");
    assert!(!f.connected("devbox"));
    assert!(f.list().is_empty());
    assert!(
        ended(&mut conn),
        "a connection to the old destination outlived the move"
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// A daemon that answers Hello and keeps each connection open until [`Downable::down`].
struct Downable {
    path: PathBuf,
    conns: std::sync::Arc<std::sync::Mutex<Vec<std::os::unix::net::UnixStream>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Downable {
    fn up(path: PathBuf) -> Downable {
        use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};
        let ln = UnixListener::bind(&path).unwrap();
        let conns: std::sync::Arc<std::sync::Mutex<Vec<std::os::unix::net::UnixStream>>> =
            Default::default();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (kept, stopped) = (conns.clone(), stop.clone());
        std::thread::spawn(move || {
            for conn in ln.incoming() {
                if stopped.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                let Ok(mut conn) = conn else { return };
                kept.lock().unwrap().push(conn.try_clone().unwrap());
                std::thread::spawn(move || {
                    while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                        let result = match env.request {
                            Request::Hello { .. } => Ok(Response::Hello {
                                version: thurm_proto::PROTOCOL_VERSION,
                                daemon_pid: std::process::id(),
                                restored: false,
                                build: thurm_proto::BUILD.into(),
                                capabilities: thurm_proto::CAPABILITIES
                                    .iter()
                                    .map(|c| (*c).to_owned())
                                    .collect(),
                            }),
                            _ => Ok(Response::Ok),
                        };
                        let msg = ServerMessage::Response { id: env.id, result };
                        if codec::write_message(&mut conn, &msg).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Downable { path, conns, stop }
    }

    /// The tunnel goes down: its connections end, and nothing answers on its socket.
    fn down(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = std::os::unix::net::UnixStream::connect(&self.path);
        for c in self.conns.lock().unwrap().drain(..) {
            let _ = c.shutdown(std::net::Shutdown::Both);
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

#[test]
fn a_dropped_connection_is_not_taken_for_a_live_host() {
    let d = dir("dropped");
    let socket = d.join("d.sock");
    let daemon = Downable::up(socket.clone());
    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone());
    f.check("devbox").unwrap();
    assert!(f.connected("devbox"));
    daemon.down();
    // The kept connection notices it is gone.
    let deadline = Instant::now() + Duration::from_secs(5);
    while f.check("devbox").is_ok() {
        assert!(
            Instant::now() < deadline,
            "a dropped connection still passes the check"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let e = f.check("devbox").unwrap_err();
    assert!(e.contains("not connected"), "{e}");
    // Back up: the check makes a new connection.
    let _again = Downable::up(socket.clone());
    f.check("devbox").unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

/// A daemon that answers Hello after `delay` and counts the dials it is asked for.
fn slow_daemon(path: PathBuf, delay: Duration) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
    use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};
    let dials = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = dials.clone();
    let ln = UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || {
        for conn in ln.incoming() {
            let Ok(mut conn) = conn else { return };
            let counted = counted.clone();
            std::thread::spawn(move || {
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                    let result = match env.request {
                        Request::Hello { .. } => {
                            std::thread::sleep(delay);
                            Ok(Response::Hello {
                                version: thurm_proto::PROTOCOL_VERSION,
                                daemon_pid: std::process::id(),
                                restored: false,
                                build: thurm_proto::BUILD.into(),
                                capabilities: thurm_proto::CAPABILITIES
                                    .iter()
                                    .map(|c| (*c).to_owned())
                                    .collect(),
                            })
                        }
                        Request::DialBegin { port } => {
                            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Ok(Response::Ticket {
                                ticket: format!("ticket-{port}"),
                                expires_ms: 60_000,
                            })
                        }
                        _ => Ok(Response::Ok),
                    };
                    let msg = ServerMessage::Response { id: env.id, result };
                    if codec::write_message(&mut conn, &msg).is_err() {
                        return;
                    }
                }
            });
        }
    });
    dials
}

#[test]
fn a_connection_to_a_closed_forward_asks_the_host_for_nothing() {
    let d = dir("no-dial");
    let socket = d.join("slow.sock");
    let dials = slow_daemon(socket.clone(), Duration::from_millis(400));
    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone());
    let (fw, _) = f.open("devbox", 5176, Some(0)).unwrap();
    // A connection comes in; while its worker still waits for the daemon, the forward closes.
    let _conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    f.close(fw.id).unwrap();
    // Well after the daemon answered: it was never asked to dial the port.
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(
        dials.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a closed forward dialled the host"
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// A daemon whose streams take the data and never answer or end (an idle service): it reports
/// when a stream's connection goes away.
fn idle_daemon(path: PathBuf) -> std::sync::mpsc::Receiver<()> {
    use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};
    let (gone_tx, gone_rx) = std::sync::mpsc::channel();
    let ln = UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || {
        for conn in ln.incoming() {
            let Ok(mut conn) = conn else { return };
            let gone_tx = gone_tx.clone();
            std::thread::spawn(move || {
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                    let stream = matches!(env.request, Request::StreamOpen { .. });
                    let result = match env.request {
                        Request::Hello { .. } => Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: std::process::id(),
                            restored: false,
                            build: thurm_proto::BUILD.into(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|c| (*c).to_owned())
                                .collect(),
                        }),
                        Request::DialBegin { port } => Ok(Response::Ticket {
                            ticket: format!("ticket-{port}"),
                            expires_ms: 60_000,
                        }),
                        _ => Ok(Response::Ok),
                    };
                    let msg = ServerMessage::Response { id: env.id, result };
                    if codec::write_message(&mut conn, &msg).is_err() {
                        return;
                    }
                    if stream {
                        // Take frames, End included, and never say anything back.
                        while let Ok(Some(_)) = thurm_proto::stream::read_frame(&mut conn) {}
                        let _ = gone_tx.send(());
                        return;
                    }
                }
            });
        }
    });
    gone_rx
}

#[test]
fn closing_ends_a_stream_whose_client_had_finished_sending() {
    let d = dir("half");
    let socket = d.join("idle.sock");
    let gone = idle_daemon(socket.clone());
    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone());
    let (fw, _) = f.open("devbox", 5177, Some(0)).unwrap();
    // A client sends its request and ends its side; the service on the host says nothing yet.
    let mut conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
    conn.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
    conn.shutdown(std::net::Shutdown::Write).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    // Closing the forward ends the host's side too.
    f.close(fw.id).unwrap();
    assert!(
        gone.recv_timeout(Duration::from_secs(3)).is_ok(),
        "the stream to the host outlived its forward"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_connection_made_while_the_host_moved_is_not_kept() {
    let d = dir("moving-control");
    let socket = d.join("slow.sock");
    let _dials = slow_daemon(socket.clone(), Duration::from_millis(400));
    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone());
    // A check starts connecting to the host's daemon (slowly); the host is pointed elsewhere
    // meanwhile.
    let checking = {
        let f = f.clone();
        std::thread::spawn(move || f.check("devbox"))
    };
    std::thread::sleep(Duration::from_millis(100));
    f.host_moved("devbox");
    let r = checking.join().unwrap();
    assert!(r.is_err(), "a check across a move passed: {r:?}");
    assert!(
        !f.connected("devbox"),
        "a connection made for the old destination was kept"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn client_registry_provider_carries_reuses_and_honors_disconnect_and_move() {
    use std::sync::Arc;
    use thurm_client::stream::UnixSocketOpener;
    use thurm_client::{Client, ConnectOptions};
    use thurm_remote::forward::{ClientRegistryProvider, Endpoint};

    let d = dir("registry-e2e");
    let socket = d.join("d.sock");
    fakes::daemon(&socket);

    let registry = Arc::new(ClientRegistryProvider::new());
    let f = Forwards::with_provider(d.join("forwards.json"), registry.clone());

    let connect = || {
        Client::connect(
            ConnectOptions {
                socket: socket.clone(),
                spawn_daemon: None,
                client_name: "mobile-forward-test",
                ui: false,
            },
            |_| {},
            || {},
        )
        .unwrap()
    };

    let c1 = connect();
    let opener = Arc::new(UnixSocketOpener(socket.clone()));
    registry.attach(
        "devbox",
        Endpoint {
            client: c1,
            opener: opener.clone(),
            epoch: 1,
        },
    );
    f.check("devbox").unwrap();

    let (fw, new) = f
        .open_for("devbox", 4123, Some(0), Some("http://[::1]:4123/"))
        .unwrap();
    assert!(new);
    let (reused, new) = f
        .open_for("devbox", 4123, None, Some("http://[::1]:4123/sub"))
        .unwrap();
    assert!(!new);
    assert_eq!(reused.id, fw.id);

    let mut conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
    conn.write_all(b"ping").unwrap();
    let mut got = [0u8; 4];
    conn.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping");

    // Epoch mismatch does not detach; matching disconnect + close_active_connections cuts active
    // sockets while keeping the loopback listener alive.
    assert!(!registry.detach_if_epoch("devbox", 999));
    assert!(registry.detach_if_epoch("devbox", 1));
    f.host_disconnected("devbox");
    f.close_active_connections("devbox");
    assert!(ended(&mut conn));
    assert_eq!(f.list().len(), 1);

    // Reattach a new endpoint, open a new connection through the existing listener, then verify
    // host_moved closes both the listener and its active connection.
    let c2 = connect();
    registry.attach(
        "devbox",
        Endpoint {
            client: c2,
            opener,
            epoch: 2,
        },
    );
    let mut conn2 = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
    conn2.write_all(b"pong").unwrap();
    conn2.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"pong");

    f.host_moved("devbox");
    assert!(!f.connected("devbox"));
    assert!(f.list().is_empty());
    assert!(ended(&mut conn2));
    let _ = std::fs::remove_dir_all(&d);
}

/// Process-scoped loopback port outside both Linux (`32768..=60999`) and macOS (`49152..=65535`)
/// default ephemeral ranges (and disjoint from unit tests' `21_000..=28_999`), probing both
/// `127.0.0.1` and `[::1]` by connecting (never binding a throwaway listener that another test
/// could race on).
fn private_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let base = 13_000 + (std::process::id() % 40) as u16 * 200;
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(n < 200, "no private port left");
        let port = base + n;
        let answers = |addr: std::net::SocketAddr| {
            TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
        };
        if !answers((std::net::Ipv4Addr::LOCALHOST, port).into())
            && !answers((std::net::Ipv6Addr::LOCALHOST, port).into())
        {
            return port;
        }
    }
}

#[test]
fn temporary_callback_forward_serves_and_auto_closes_after_idle() {
    let d = dir("temp-callback");
    let socket = d.join("d.sock");
    fakes::daemon(&socket);
    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone())
        .with_temp_grace(Duration::from_millis(50))
        .with_temp_idle_after_serve(Duration::from_millis(120))
        .with_temp_ttl(Duration::from_secs(60));
    f.check("devbox").unwrap();

    let port = private_port();
    let (fw, new) = f.open_temporary("devbox", port, Some(port)).unwrap();
    assert!(new);
    assert_eq!(fw.local, port);

    // Carry a real callback round-trip through the temporary forward.
    {
        let mut conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
        conn.write_all(b"code").unwrap();
        let mut got = [0u8; 4];
        conn.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"code");
    }

    // Once the connection ends, the background sweeper closes the temporary forward promptly.
    let deadline = Instant::now() + Duration::from_secs(5);
    while f.get(fw.id).is_some() {
        assert!(
            Instant::now() < deadline,
            "temporary callback forward stayed open after serving"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn temporary_callback_forward_expires_even_with_idle_open_connection() {
    use std::sync::{Arc, Mutex};
    use thurm_remote::forward::Change;

    let d = dir("temp-expire-open");
    let socket = d.join("d.sock");
    fakes::daemon(&socket);
    let theirs = socket.clone();
    let closed_reasons: Arc<Mutex<Vec<(u64, String)>>> = Default::default();
    let capture = closed_reasons.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone())
        .with_temp_grace(Duration::from_secs(30))
        .with_temp_idle_after_serve(Duration::from_secs(30))
        .with_temp_ttl(Duration::from_millis(150))
        .with_temp_expire_drain(Duration::from_millis(100));
    f.on_change(move |c| {
        if let Change::Closed { forward, why } = c {
            capture.lock().unwrap().push((forward.id, why));
        }
    });
    f.check("devbox").unwrap();

    let port = private_port();
    let (fw, new) = f.open_temporary("devbox", port, Some(port)).unwrap();
    assert!(new);

    // Connect a client and keep it completely idle without sending or closing.
    let mut idle_conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();

    // Even with the idle connection open, expiry + bounded drain must close the forward and end
    // the connection rather than letting it linger indefinitely.
    let deadline = Instant::now() + Duration::from_secs(5);
    while f.get(fw.id).is_some() {
        assert!(
            Instant::now() < deadline,
            "temporary callback forward outlived TTL + drain with an open idle connection"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ended(&mut idle_conn), "idle connection outlived expired temporary forward");
    assert!(
        closed_reasons
            .lock()
            .unwrap()
            .iter()
            .any(|(id, why)| *id == fw.id && why == "expired"),
        "expected expired close reason, got {:?}",
        *closed_reasons.lock().unwrap()
    );

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn temporary_callback_forward_handles_stream_refusal_after_handshake() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use thurm_proto::stream::{StreamClose, StreamFrame, read_frame, write_frame};
    use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

    let d = dir("temp-refused");
    let socket = d.join("d.sock");
    let refuse = Arc::new(AtomicBool::new(true));
    let refuse_srv = refuse.clone();
    let ln = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for conn in ln.incoming() {
            let Ok(mut conn) = conn else { break };
            let refuse = refuse_srv.clone();
            std::thread::spawn(move || {
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                    let is_stream = matches!(env.request, Request::StreamOpen { .. });
                    let result = match env.request {
                        Request::Hello { .. } => Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: std::process::id(),
                            restored: false,
                            build: thurm_proto::BUILD.into(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|c| (*c).to_owned())
                                .collect(),
                        }),
                        Request::DialAt { port, .. } | Request::DialBegin { port } => {
                            Ok(Response::Ticket {
                                ticket: format!("ticket-{port}"),
                                expires_ms: 60_000,
                            })
                        }
                        _ => Ok(Response::Ok),
                    };
                    if codec::write_message(&mut conn, &ServerMessage::Response { id: env.id, result })
                        .is_err()
                    {
                        break;
                    }
                    if is_stream {
                        if refuse.load(Ordering::Acquire) {
                            let _ = write_frame(
                                &mut conn,
                                &StreamFrame::Close(StreamClose::Refused(
                                    "nothing accepts connections".into(),
                                )),
                            );
                        } else {
                            while let Ok(Some(frame)) = read_frame(&mut conn) {
                                match frame {
                                    StreamFrame::Data(_) => {
                                        if write_frame(&mut conn, &frame).is_err() {
                                            break;
                                        }
                                    }
                                    StreamFrame::End => {
                                        let _ = write_frame(&mut conn, &StreamFrame::End);
                                        let _ = write_frame(
                                            &mut conn,
                                            &StreamFrame::Close(StreamClose::Ok),
                                        );
                                        break;
                                    }
                                    StreamFrame::Close(_) => break,
                                }
                            }
                        }
                        break;
                    }
                }
            });
        }
    });

    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone())
        .with_temp_grace(Duration::from_millis(80))
        .with_temp_idle_after_serve(Duration::from_millis(120))
        .with_temp_ttl(Duration::from_secs(60));
    f.check("devbox").unwrap();

    let port = private_port();
    let (fw, new) = f.open_temporary("devbox", port, Some(port)).unwrap();
    assert!(new);

    // 1. First attempt is refused AFTER StreamOpen Ok (e.g. callback server started late):
    // must NOT mark served or close after temp_idle_after_serve.
    {
        let mut conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
        assert!(ended(&mut conn));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        f.get(fw.id).is_some(),
        "initial StreamClose::Refused must not mark the forward served or close it"
    );

    // 2. Callback server comes up; switch idle timeout long so only post-serve refusal closes it.
    let f2_ref = f.clone();
    refuse.store(false, Ordering::Release);
    {
        let mut conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
        conn.write_all(b"auth").unwrap();
        let mut got = [0u8; 4];
        conn.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"auth");
    }

    // 3. Callback server exits; follow-up connection gets StreamClose::Refused -> closes promptly.
    refuse.store(true, Ordering::Release);
    {
        let mut conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
        assert!(ended(&mut conn));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while f2_ref.get(fw.id).is_some() {
        assert!(
            Instant::now() < deadline,
            "temporary forward stayed open after follow-up refusal"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn temporary_callback_forward_reuse_ignores_stale_earlier_connection() {
    let d = dir("temp-reuse-active");
    let socket = d.join("d.sock");
    fakes::daemon(&socket);
    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone())
        .with_temp_grace(Duration::from_millis(50))
        .with_temp_idle_after_serve(Duration::from_millis(120))
        .with_temp_ttl(Duration::from_secs(60));
    f.check("devbox").unwrap();

    let port = private_port();
    let (fw, new) = f.open_temporary("devbox", port, Some(port)).unwrap();
    assert!(new);

    // Attempt 1 opens a connection and completes a round-trip, keeping the socket open.
    let mut attempt1_conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
    attempt1_conn.write_all(b"old1").unwrap();
    let mut got = [0u8; 4];
    attempt1_conn.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"old1");

    // Attempt 2 retries sign-in while attempt 1's connection is still open.
    let (reused, new) = f.open_temporary("devbox", port, Some(port)).unwrap();
    assert!(!new);
    assert_eq!(reused.id, fw.id);

    // Attempt 1's connection now closes. Its worker must NOT mark attempt 2 as served.
    drop(attempt1_conn);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        f.get(fw.id).is_some(),
        "stale connection from an earlier attempt expired the retried sign-in forward"
    );

    // Attempt 2's own connection completes -> now the forward closes after temp_idle_after_serve.
    {
        let mut attempt2_conn = TcpStream::connect(("127.0.0.1", fw.local)).unwrap();
        attempt2_conn.write_all(b"new2").unwrap();
        attempt2_conn.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"new2");
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while f.get(fw.id).is_some() {
        assert!(
            Instant::now() < deadline,
            "retried sign-in forward stayed open after serving attempt 2"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn temporary_callback_forward_targets_distinct_ipv4_and_ipv6_remote_listeners() {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use thurm_proto::stream::{Loopback, StreamClose, StreamFrame, read_frame, write_frame};
    use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

    // Skip IPv6 assertions only if the test machine has no IPv6 loopback interface.
    if std::net::TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).is_err() {
        return;
    }

    let d = dir("temp-v4-v6");
    let socket = d.join("d.sock");
    let tickets: Arc<Mutex<HashMap<String, Loopback>>> = Default::default();
    let tickets_srv = tickets.clone();
    let ln = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        let mut next_ticket: u64 = 0;
        for conn in ln.incoming() {
            let Ok(mut conn) = conn else { break };
            let tickets = tickets_srv.clone();
            next_ticket += 1;
            let base = next_ticket * 1000;
            std::thread::spawn(move || {
                let mut seq = 0u64;
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                    let stream_ticket = match &env.request {
                        Request::StreamOpen { ticket } => Some(ticket.clone()),
                        _ => None,
                    };
                    let result = match env.request {
                        Request::Hello { .. } => Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: std::process::id(),
                            restored: false,
                            build: thurm_proto::BUILD.into(),
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .map(|c| (*c).to_owned())
                                .collect(),
                        }),
                        Request::DialAt { port, at } => {
                            seq += 1;
                            let t = format!("t-{base}-{seq}-{port}");
                            tickets.lock().unwrap().insert(t.clone(), at);
                            Ok(Response::Ticket {
                                ticket: t,
                                expires_ms: 60_000,
                            })
                        }
                        Request::DialBegin { port } => {
                            seq += 1;
                            let t = format!("t-{base}-{seq}-{port}");
                            tickets.lock().unwrap().insert(t.clone(), Loopback::Any);
                            Ok(Response::Ticket {
                                ticket: t,
                                expires_ms: 60_000,
                            })
                        }
                        _ => Ok(Response::Ok),
                    };
                    if codec::write_message(&mut conn, &ServerMessage::Response { id: env.id, result })
                        .is_err()
                    {
                        break;
                    }
                    if let Some(t) = stream_ticket {
                        // Simulate distinct remote IPv4 and IPv6 services on the same port:
                        // Loopback::Any dials IPv4 first (matching real thurmd), Loopback::V6
                        // dials IPv6, Loopback::V4 dials IPv4.
                        let at = tickets
                            .lock()
                            .unwrap()
                            .remove(&t)
                            .unwrap_or(Loopback::Any);
                        let tag: &[u8] = match at {
                            Loopback::V6 => b"v6",
                            Loopback::V4 | Loopback::Any => b"v4",
                        };
                        let _ = read_frame(&mut conn);
                        let _ = write_frame(&mut conn, &StreamFrame::Data(tag.to_vec()));
                        let _ = write_frame(&mut conn, &StreamFrame::End);
                        let _ = write_frame(&mut conn, &StreamFrame::Close(StreamClose::Ok));
                        break;
                    }
                }
            });
        }
    });

    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone())
        .with_temp_grace(Duration::from_secs(30))
        .with_temp_idle_after_serve(Duration::from_secs(30))
        .with_temp_ttl(Duration::from_secs(60));
    f.check("devbox").unwrap();

    // 1. Open distinct temporary IPv4 and IPv6 exact-port forwards on the SAME port.
    let port = private_port();
    let (fw_v6, new_v6) = f
        .open_temporary_at("devbox", port, Some(port), Loopback::V6)
        .unwrap();
    assert!(new_v6);
    assert_eq!(fw_v6.local, port);
    assert_eq!(fw_v6.at, Loopback::V6);

    let (fw_v4, new_v4) = f
        .open_temporary_at("devbox", port, Some(port), Loopback::V4)
        .unwrap();
    assert!(new_v4);
    assert_eq!(fw_v4.local, port);
    assert_eq!(fw_v4.at, Loopback::V4);

    // Connecting to [::1]:port reaches the remote IPv6 listener; 127.0.0.1:port reaches IPv4.
    let mut c6 = TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, port)).unwrap();
    c6.write_all(b"hi").unwrap();
    let _ = c6.shutdown(std::net::Shutdown::Write);
    let mut got = [0u8; 2];
    c6.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"v6", "IPv6 callback must reach the remote IPv6 listener");

    let mut c4 = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
    c4.write_all(b"hi").unwrap();
    let _ = c4.shutdown(std::net::Shutdown::Write);
    c4.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"v4", "IPv4 callback must reach the remote IPv4 listener");

    f.close(fw_v6.id).unwrap();
    f.close(fw_v4.id).unwrap();

    // 2. Pre-existing IPv6 exact-port user forward is reused cleanly by a Loopback::V6 callback
    // without clobbering its original link.
    let port2 = private_port();
    let orig_link = format!("http://[::1]:{port2}/dashboard");
    let (existing_v6, new) = f
        .open_for("devbox", port2, Some(port2), Some(&orig_link))
        .unwrap();
    assert!(new);
    assert_eq!(existing_v6.at, Loopback::V6);
    let (reused_v6, new) = f
        .open_temporary_at("devbox", port2, Some(port2), Loopback::V6)
        .unwrap();
    assert!(!new, "IPv6 callback must reuse pre-existing IPv6 exact-port forward");
    assert_eq!(reused_v6.id, existing_v6.id);
    assert_eq!(reused_v6.link.as_deref(), Some(orig_link.as_str()));

    f.close(existing_v6.id).unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn streams_only_daemon_rejects_exact_family_temporary_callbacks() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use thurm_proto::stream::{Loopback, StreamClose, StreamFrame, read_frame, write_frame};
    use thurm_proto::{Envelope, Request, Response, ServerMessage, codec};

    if std::net::TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).is_err() {
        return;
    }

    let d = dir("streams-only-dial-at");
    let socket = d.join("d.sock");
    let dial_begin_hits = Arc::new(AtomicUsize::new(0));
    let dial_begin_srv = dial_begin_hits.clone();
    let ln = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for conn in ln.incoming() {
            let Ok(mut conn) = conn else { break };
            let dial_begin_srv = dial_begin_srv.clone();
            std::thread::spawn(move || {
                while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut conn) {
                    let is_stream = matches!(env.request, Request::StreamOpen { .. });
                    let result = match env.request {
                        Request::Hello { .. } => Ok(Response::Hello {
                            version: thurm_proto::PROTOCOL_VERSION,
                            daemon_pid: std::process::id(),
                            restored: false,
                            build: thurm_proto::BUILD.into(),
                            // Streams supported, but CAP_DIAL_AT intentionally absent!
                            capabilities: thurm_proto::CAPABILITIES
                                .iter()
                                .copied()
                                .filter(|&c| c != thurm_proto::CAP_DIAL_AT)
                                .map(str::to_owned)
                                .collect(),
                        }),
                        Request::DialBegin { port } => {
                            dial_begin_srv.fetch_add(1, Ordering::AcqRel);
                            Ok(Response::Ticket {
                                ticket: format!("legacy-{port}"),
                                expires_ms: 60_000,
                            })
                        }
                        Request::DialAt { .. } => Err("unknown request".into()),
                        _ => Ok(Response::Ok),
                    };
                    if codec::write_message(&mut conn, &ServerMessage::Response { id: env.id, result })
                        .is_err()
                    {
                        break;
                    }
                    if is_stream {
                        let _ = read_frame(&mut conn);
                        let _ = write_frame(&mut conn, &StreamFrame::Data(b"ok".to_vec()));
                        let _ = write_frame(&mut conn, &StreamFrame::End);
                        let _ = write_frame(&mut conn, &StreamFrame::Close(StreamClose::Ok));
                        break;
                    }
                }
            });
        }
    });

    let theirs = socket.clone();
    let f = Forwards::new(d.join("forwards.json"), move |_| theirs.clone())
        .with_temp_ttl(Duration::from_secs(60));

    // Preflight accepts ordinary forwards and Loopback::Any temporary forwards,
    // but refuses exact-family (V4/V6) temporary callbacks with an upgrade error.
    f.check("devbox").unwrap();
    f.check_for("devbox", Loopback::Any, true).unwrap();
    f.check_for("devbox", Loopback::V6, false).unwrap();
    f.check_for("devbox", Loopback::V4, false).unwrap();
    let err_v6 = f.check_for("devbox", Loopback::V6, true).unwrap_err();
    assert!(
        err_v6.contains("upgrade") && err_v6.contains("[::1]"),
        "expected upgrade error for V6, got: {err_v6}"
    );
    let err_v4 = f.check_for("devbox", Loopback::V4, true).unwrap_err();
    assert!(
        err_v4.contains("upgrade") && err_v4.contains("127.0.0.1"),
        "expected upgrade error for V4, got: {err_v4}"
    );

    // Defense in depth in the worker (e.g., after reconnect to an older streams-only daemon):
    // an exact-family temporary forward must NEVER fall back to DialBegin.
    let p_v6 = private_port();
    let (fw_v6, _) = f
        .open_temporary_at("devbox", p_v6, Some(p_v6), Loopback::V6)
        .unwrap();
    {
        let mut conn = TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, p_v6)).unwrap();
        assert!(
            ended(&mut conn),
            "exact-family temporary forward must not relay through streams-only daemon"
        );
    }
    assert_eq!(
        dial_begin_hits.load(Ordering::Acquire),
        0,
        "streams-only daemon must never receive DialBegin for exact-family temporary V6 callback"
    );
    f.close(fw_v6.id).unwrap();

    // Legacy fallback remains intact for Loopback::Any temporary forwards and ordinary forwards.
    let p_any = private_port();
    let (fw_any, _) = f
        .open_temporary_at("devbox", p_any, Some(p_any), Loopback::Any)
        .unwrap();
    {
        let mut conn = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, p_any)).unwrap();
        conn.write_all(b"hi").unwrap();
        let _ = conn.shutdown(std::net::Shutdown::Write);
        let mut got = [0u8; 2];
        conn.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ok");
    }
    f.close(fw_any.id).unwrap();

    let p_ord = private_port();
    let (fw_ord, _) = f
        .open_for("devbox", p_ord, Some(p_ord), Some(&format!("http://[::1]:{p_ord}/")))
        .unwrap();
    {
        let mut conn = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, p_ord)).unwrap();
        conn.write_all(b"hi").unwrap();
        let _ = conn.shutdown(std::net::Shutdown::Write);
        let mut got = [0u8; 2];
        conn.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ok");
    }
    assert_eq!(dial_begin_hits.load(Ordering::Acquire), 2);
    f.close(fw_ord.id).unwrap();

    let _ = std::fs::remove_dir_all(&d);
}
