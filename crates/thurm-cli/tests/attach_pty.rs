//! Run the attachment CLI against an isolated socket and a test PTY.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use thurm_proto::{Envelope, Event, Request, Response, ServerMessage, codec};

fn open_pty_with_retry(size: &mut libc::winsize) -> (File, File) {
    let mut delays = [1_u64, 2, 3, 4, 5, 5, 5].into_iter();
    loop {
        let mut master = -1;
        let mut slave = -1;
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                size as *mut libc::winsize,
            )
        };
        if rc == 0 {
            return unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        }
        let err = std::io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(-6) | Some(libc::ENXIO))
            && let Some(ms) = delays.next()
        {
            std::thread::sleep(Duration::from_millis(ms));
            continue;
        }
        panic!("openpty failed: {err}");
    }
}

fn terminal_flags(file: &File) -> libc::tcflag_t {
    let mut term = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(file.as_raw_fd(), &mut term) }, 0);
    term.c_lflag
}

fn read_frame(master: &mut File, deadline: Instant) -> Vec<u8> {
    read_until(master, deadline, |output| {
        // Each cell has an ANSI style. The final cursor command ends the frame.
        output.ends_with(b"\x1b[2 q\x1b[?25h") || output.ends_with(b"\x1b[1 q\x1b[?25h")
    })
}

fn read_until(master: &mut File, deadline: Instant, complete: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut output = Vec::new();
    loop {
        assert!(Instant::now() < deadline, "attachment did not render");
        let mut poll = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut poll, 1, 100) } > 0 {
            let mut buf = [0; 8192];
            let n = master.read(&mut buf).unwrap();
            output.extend_from_slice(&buf[..n]);
            if complete(&output) {
                break;
            }
        }
    }
    output
}

fn exercise(stop: u8) {
    let dir = std::env::temp_dir().join(format!("thurm-attach-pty-{}-{stop}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("d.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (tx, rx) = mpsc::channel();
    let (resize_tx, resize_rx) = mpsc::channel();
    let (detach_tx, detach_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        for connection in 0..if stop == 3 { 2 } else { 1 } {
            let (mut stream, _) = listener.accept().unwrap();
            while let Ok(Some(frame)) = codec::read_frame(&mut stream) {
                let env: Envelope = codec::decode(&frame).unwrap();
                let response = match env.request {
                    Request::Hello { .. } => Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    },
                    Request::AttachTerminal { pane, size } => {
                        stream
                            .write_all(
                                &codec::encode(&ServerMessage::Event(Event::Attach {
                                    pane,
                                    size,
                                    state: if connection == 0 {
                                        b"previous screen\x1b[2;1H".to_vec()
                                    } else {
                                        assert_eq!((size.cols, size.rows), (100, 30));
                                        b"updated screen\x1b[2;1H".to_vec()
                                    },
                                }))
                                .unwrap(),
                            )
                            .unwrap();
                        Response::Ok
                    }
                    Request::Input { data, .. } => {
                        tx.send(data).unwrap();
                        if stop == 2 {
                            break;
                        }
                        Response::Ok
                    }
                    Request::DetachTerminal { .. } => {
                        detach_tx.send(()).unwrap();
                        Response::Ok
                    }
                    Request::Resize { size, .. } => {
                        resize_tx.send(size).unwrap();
                        Response::Ok
                    }
                    other => panic!("unexpected request: {other:?}"),
                };
                stream
                    .write_all(
                        &codec::encode(&ServerMessage::Response {
                            id: env.id,
                            result: Ok(response),
                        })
                        .unwrap(),
                    )
                    .unwrap();
            }
        }
    });
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 640,
        ws_ypixel: 384,
    };
    let (mut master, slave) = open_pty_with_retry(&mut size);
    let before = terminal_flags(&slave);
    let mut child = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .args(["attach", "--pane", "7"])
        .env("THURM_SOCKET", &socket)
        .env_remove("THURM_PANE_ID")
        .env("TERM", "xterm-256color")
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let output = read_frame(&mut master, deadline);
    let mut host = thurm_term::Terminal::new(
        thurm_proto::PaneSize {
            cols: 80,
            rows: 24,
            ..Default::default()
        },
        thurm_term::EngineConfig::default(),
    );
    host.advance(b"\x1b[3;12r\x1b[?6h\x1b[4h\x1b(0");
    host.advance(&output);
    assert!(host.screen_text().starts_with("previous screen"));
    let frame = host
        .snapshot(7, &mut thurm_term::ClientView::new())
        .unwrap()
        .frame;
    assert_eq!((frame.cursor.row, frame.cursor.col), (1, 0));
    assert_eq!(terminal_flags(&slave) & (libc::ICANON | libc::ECHO), 0);
    size.ws_col = 96;
    size.ws_row = 28;
    assert_eq!(
        unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &size) },
        0
    );
    let resized = resize_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!((resized.cols, resized.rows), (96, 28));
    master.write_all(b"hello\r").unwrap();
    assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), b"hello\r");
    if stop == 3 {
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTSTP) }, 0);
        loop {
            let mut status = 0;
            let waited = unsafe {
                libc::waitpid(
                    child.id() as i32,
                    &mut status,
                    libc::WNOHANG | libc::WUNTRACED,
                )
            };
            if waited != 0 {
                assert_eq!(waited, child.id() as i32);
                assert!(
                    libc::WIFSTOPPED(status),
                    "attachment exited instead of stopping"
                );
                break;
            }
            assert!(Instant::now() < deadline, "attachment did not suspend");
            std::thread::sleep(Duration::from_millis(20));
        }
        detach_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let cleanup = read_until(&mut master, deadline, |output| {
            output.ends_with(b"\x1b[?1049l\x1b[?6l\x1b[4l\x1b[?69l\x1b[r\x1b(B\x0f")
        });
        host.advance(&cleanup);
        assert!(!host.screen_text().contains("previous screen"));
        assert_eq!(
            terminal_flags(&slave) & !libc::PENDIN,
            before & !libc::PENDIN
        );
        size.ws_col = 100;
        size.ws_row = 30;
        assert_eq!(
            unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &size) },
            0
        );
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGCONT) }, 0);
        let output = read_frame(&mut master, deadline);
        host.resize(thurm_proto::PaneSize {
            cols: 100,
            rows: 30,
            ..Default::default()
        });
        host.advance(&output);
        assert!(host.screen_text().starts_with("updated screen"));
        assert_eq!(terminal_flags(&slave) & (libc::ICANON | libc::ECHO), 0);
        master.write_all(b"resumed\r").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            b"resumed\r"
        );
        master.write_all(b"\x1dd").unwrap();
    } else if stop == 1 {
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM);
        }
    } else if stop == 0 {
        master.write_all(b"\x1dd").unwrap();
    }
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(
                status.code(),
                Some(match stop {
                    1 => 143,
                    2 => 1,
                    _ => 0,
                })
            );
            break;
        }
        assert!(Instant::now() < deadline, "attachment did not stop");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The kernel can set PENDIN when canonical input is restored.
    assert_eq!(
        terminal_flags(&slave) & !libc::PENDIN,
        before & !libc::PENDIN
    );
    server.join().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn detach_restores_terminal() {
    exercise(0);
}
#[test]
fn termination_restores_terminal() {
    exercise(1);
}

#[test]
fn disconnect_restores_terminal() {
    exercise(2);
}

#[test]
fn suspension_releases_pane_and_resume_restores_attachment() {
    exercise(3);
}

#[test]
fn chat_terminal_and_interactive_attachment() {
    use serde_json::{Value, json};

    let dir = std::env::temp_dir().join(format!("thurm-chat-pty-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("d.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (tx, rx) = mpsc::channel();
    let (publish, updates) = mpsc::channel();
    let (decide, decisions) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let mut subscription = Value::Null;
        let mut turn = "a";
        let mut pending = Value::Null;
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            while let Ok(Some(frame)) = codec::read_frame(&mut stream) {
                let env: Envelope = codec::decode(&frame).unwrap();
                let mut rejection = None;
                let response = match env.request {
                    Request::Hello { .. } => Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: 1,
                        restored: false,
                        build: "test".into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    },
                    Request::ManagedChat { payload } => {
                        let req: Value = serde_json::from_str(&payload).unwrap();
                        let reply = match req["op"].as_str().unwrap() {
                            "terminal" => {
                                assert_eq!(req, json!({"op":"terminal","thread_id":"t"}));
                                json!({"pane":42})
                            }
                            "page" => {
                                assert_eq!(req["thread_id"], "t");
                                if subscription.is_null() {
                                    subscription = req["subscription_id"].clone();
                                    assert!(subscription.is_string());
                                }
                                assert_eq!(req["subscription_id"], subscription);
                                let events = match req["after"].as_u64().unwrap() {
                                    0 => json!([{"seq":1,"kind":"user","text":"backscroll"}]),
                                    1 => {
                                        updates.recv_timeout(Duration::from_secs(5)).unwrap();
                                        json!([{"seq":2,"kind":"user","text":"other client"},
                                            {"seq":3,"kind":"tool","text":"tool output\u{1b}[2J"}])
                                    }
                                    3 => json!([]),
                                    _ => panic!("bad cursor"),
                                };
                                if let Ok(value) = decisions.try_recv() {
                                    pending = value;
                                }
                                json!({"thread":{"id":"t","turn_id":turn,"status":"completed"},"events":events,"pending":pending})
                            }
                            "submit" => {
                                assert!(req["operation_id"].is_string());
                                assert_eq!(req["thread_id"], "t");
                                // Another client completes a turn between the last page and Enter.
                                turn = "b";
                                if req["expected_turn_id"] != turn {
                                    rejection = Some("stale turn".to_owned());
                                }
                                tx.send(req).unwrap();
                                json!({})
                            }
                            "unsubscribe" => {
                                assert_eq!(req["subscription_id"], subscription);
                                json!({})
                            }
                            _ => panic!("unexpected chat request {req}"),
                        };
                        Response::ManagedChat {
                            payload: reply.to_string(),
                        }
                    }
                    other => panic!("unexpected request: {other:?}"),
                };
                stream
                    .write_all(
                        &codec::encode(&ServerMessage::Response {
                            id: env.id,
                            result: rejection.map_or(Ok(response), Err),
                        })
                        .unwrap(),
                    )
                    .unwrap();
            }
        }
    });

    let mut cli = Command::new(env!("CARGO_BIN_EXE_thurm"));
    let output = cli
        .env("THURM_SOCKET", &socket)
        .args(["--json", "chat", "terminal", "t"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"{\"pane\":42}\n");
    let (mut master, slave) = open_pty_with_retry(&mut libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    });
    let before = terminal_flags(&slave);
    let mut child = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .args(["chat", "attach", "t"])
        .env("THURM_SOCKET", &socket)
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let first = read_until(&mut master, deadline, |bytes| bytes.ends_with(b"> "));
    assert!(String::from_utf8_lossy(&first).contains("backscroll"));
    master.write_all(b"plain").unwrap();
    publish.send(()).unwrap();
    let update = read_until(&mut master, deadline, |bytes| {
        String::from_utf8_lossy(bytes).contains("tool output") && bytes.ends_with(b"> plain")
    });
    assert!(String::from_utf8_lossy(&update).contains("other client"));
    assert!(!String::from_utf8_lossy(&update).contains("\x1b[2J"));
    master.write_all(b" message\r\r").unwrap();
    let rejected = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(rejected["text"], "plain message");
    assert_eq!(rejected["expected_turn_id"], "a");
    let refreshed = read_until(&mut master, deadline, |bytes| {
        String::from_utf8_lossy(bytes).contains("Turn b · completed")
            && bytes.ends_with(b"> plain message")
    });
    assert!(String::from_utf8_lossy(&refreshed).contains("stale turn"));
    master.write_all(b"!\r").unwrap();
    let retry = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(retry["text"], "plain message!");
    assert_eq!(retry["expected_turn_id"], "b");
    assert_ne!(retry["operation_id"], rejected["operation_id"]);
    master.write_all(b"parked").unwrap();
    read_until(&mut master, deadline, |bytes| bytes.ends_with(b"> parked"));
    decide
        .send(json!({"turn_id":"b","text":"Proceed?","data":{"decision_id":"b1"}}))
        .unwrap();
    read_until(&mut master, deadline, |bytes| {
        String::from_utf8_lossy(bytes).contains("Decision b1") && bytes.ends_with(b"> parked")
    });
    master.write_all(b"\r").unwrap();
    read_until(&mut master, deadline, |bytes| {
        String::from_utf8_lossy(bytes).contains("Use /answer") && bytes.ends_with(b"> ")
    });
    decide.send(Value::Null).unwrap();
    read_until(&mut master, deadline, |bytes| bytes.ends_with(b"> parked"));
    assert!(rx.try_recv().is_err());
    master.write_all(b"\x15/quit\rignored\r").unwrap();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        terminal_flags(&slave) & !libc::PENDIN,
        before & !libc::PENDIN
    );
    server.join().unwrap();
    assert!(rx.try_recv().is_err());
    std::fs::remove_dir_all(dir).unwrap();
}
