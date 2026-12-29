use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;

/// The iOS app.
fn mobile(env: &Env) -> (Arc<Client>, Receiver<Event>) {
    mobile_with(env, &[CAP_MOBILE, CAP_PANE_PAGER])
}

fn mobile_with(env: &Env, capabilities: &[&str]) -> (Arc<Client>, Receiver<Event>) {
    let (tx, rx) = unbounded();
    let stream = thurm_client::connect_daemon(&env.socket).unwrap();
    let c = Client::from_stream(
        stream,
        "e2e-ios",
        false,
        capabilities,
        move |ev| {
            let _ = tx.send(ev);
        },
        || {},
    )
    .expect("connect");
    (c, rx)
}

fn size(cols: u16, rows: u16) -> PaneSize {
    PaneSize {
        cols,
        rows,
        cell_width: 8,
        cell_height: 16,
    }
}

fn pane_size(c: &Client, pane: PaneId) -> (u16, u16) {
    match c.request(Request::PaneInfo { pane }).unwrap() {
        Response::PaneInfo(info) => (info.size.cols, info.size.rows),
        other => panic!("{other:?}"),
    }
}

/// A raw connection saying Hello with `version` and `capabilities`, for peers the client library
/// can't be (older, newer, without active sizes).
fn raw_hello(
    env: &Env,
    version: u32,
    capabilities: &[&str],
) -> (UnixStream, Result<Response, String>) {
    let mut s = UnixStream::connect(&env.socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let hello = Request::Hello {
        client: "e2e-raw".into(),
        version,
        ui: false,
        capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
    };
    let r = raw_request(&mut s, 1, hello);
    (s, r)
}

fn raw_request(s: &mut UnixStream, id: u64, request: Request) -> Result<Response, String> {
    s.write_all(&codec::encode(&Envelope { id, request }).unwrap())
        .unwrap();
    loop {
        let frame = codec::read_frame(s).unwrap().expect("daemon closed");
        if let ServerMessage::Response { id: got, result } = codec::decode(&frame).unwrap()
            && got == id
        {
            return result;
        }
    }
}

#[test]
fn hello_accepts_the_compatibility_window() {
    let env = Env::new("hello-window");
    let _daemon = env.start();
    let (_, newer) = raw_hello(&env, PROTOCOL_VERSION + 1, &[]);
    assert!(
        matches!(newer, Ok(Response::Hello { version, .. }) if version == PROTOCOL_VERSION),
        "{newer:?}"
    );
    let (_, older) = raw_hello(&env, MIN_COMPATIBLE_PROTOCOL - 1, &[]);
    assert!(
        matches!(&older, Err(e) if e.contains("protocol mismatch")),
        "{older:?}"
    );
}

#[test]
fn pane_takes_the_size_of_the_client_that_used_it_last() {
    let env = Env::new("active-size");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (phone, _) = mobile(&env);
    let pane = create(&mac, &env.dir);

    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    phone
        .request(Request::Resize {
            pane,
            size: size(50, 30),
        })
        .unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));

    // Back at the Mac: focusing the pane gives it the Mac's size again, without a Resize.
    mac.request(Request::Focus {
        pane,
        focused: true,
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (120, 40));

    // Typing on the phone takes it back.
    phone
        .request(Request::Input {
            pane,
            data: b" ".to_vec(),
        })
        .unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));

    // The phone leaves (backgrounded): the Mac's size returns.
    drop(phone);
    let deadline = Instant::now() + Duration::from_secs(5);
    while pane_size(&mac, pane) != (120, 40) {
        assert!(Instant::now() < deadline, "the Mac's size did not return");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The phone splits a pane, and the Mac lays its window out again and resizes every pane: the
/// pane the phone shows keeps the phone's size, and the Mac's new size is kept for later.
#[test]
fn a_mac_relayout_does_not_take_the_phones_pane() {
    let env = Env::new("held-relayout");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (phone, _) = mobile(&env);
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    phone
        .request(Request::Resize {
            pane,
            size: size(50, 30),
        })
        .unwrap();

    mac.request(Request::Resize {
        pane,
        size: size(60, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));

    // The phone lets go: the Mac's latest size applies.
    phone.request(Request::Unsubscribe { pane }).unwrap();
    assert_eq!(pane_size(&mac, pane), (60, 40));
}

/// A mobile client that doesn't page panes (the web client showing a split, an app from before
/// [`CAP_PANE_PAGER`]) holds nothing: the Mac's relayout resizes the pane as before.
#[test]
fn a_mobile_client_showing_splits_does_not_hold() {
    let env = Env::new("unheld-relayout");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (web, _) = mobile_with(&env, &[CAP_MOBILE]);
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    web.request(Request::Resize {
        pane,
        size: size(50, 30),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));

    mac.request(Request::Resize {
        pane,
        size: size(60, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (60, 40));
}

/// Holding stops a `Resize` only: typing on the Mac takes the pane back.
#[test]
fn typing_on_the_mac_takes_a_held_pane_back() {
    let env = Env::new("held-typing");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (phone, _) = mobile(&env);
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    phone
        .request(Request::Resize {
            pane,
            size: size(50, 30),
        })
        .unwrap();

    mac.request(Request::Input {
        pane,
        data: b" ".to_vec(),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (120, 40));

    // No longer held: a Mac resize applies again.
    mac.request(Request::Resize {
        pane,
        size: size(100, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (100, 40));
}

/// A client that stops showing a pane (the phone swiping on, the Mac hiding its tab) gives the
/// size to the client still showing it.
#[test]
fn unsubscribing_gives_the_size_back() {
    let env = Env::new("unsubscribe-size");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (phone, _) = mobile(&env);
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    phone
        .request(Request::Resize {
            pane,
            size: size(50, 30),
        })
        .unwrap();
    phone.request(Request::Unsubscribe { pane }).unwrap();
    assert_eq!(pane_size(&mac, pane), (120, 40));

    // The other way round: the phone shows it again, then the Mac hides it.
    phone
        .request(Request::Resize {
            pane,
            size: size(50, 30),
        })
        .unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));
    mac.request(Request::Unsubscribe { pane }).unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));
}

/// A phone that goes quiet while holding a pane lets go: the size the Mac asked for meanwhile
/// applies.
#[test]
fn a_silent_phone_releases_its_hold() {
    let env = Env::new("silent-hold");
    let _daemon = env.start_with(&[("THURM_MOBILE_SILENCE_MS", Path::new("800"))]);
    let (mac, _) = env.connect();
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();

    let caps = [
        thurm_proto::CAP_MOBILE,
        thurm_proto::CAP_PANE_PAGER,
        thurm_proto::CAP_ACTIVE_SIZE,
    ];
    let (mut phone, hello) = raw_hello(&env, PROTOCOL_VERSION, &caps);
    assert!(hello.is_ok(), "{hello:?}");
    let r = raw_request(
        &mut phone,
        2,
        Request::Resize {
            pane,
            size: size(50, 30),
        },
    );
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    mac.request(Request::Resize {
        pane,
        size: size(90, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));

    let deadline = Instant::now() + Duration::from_secs(5);
    while pane_size(&mac, pane) != (90, 40) {
        assert!(
            Instant::now() < deadline,
            "the silent phone kept holding the pane"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(phone);
}

/// A client leaving gives the size back only if the pane had its size: another one that wants
/// the same size does not own it.
#[test]
fn a_client_with_the_same_size_leaving_keeps_the_owners_size() {
    let env = Env::new("size-owner");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let pane = create(&mac, &env.dir);
    let caps = [thurm_proto::CAP_ACTIVE_SIZE];
    let (mut b, hello) = raw_hello(&env, PROTOCOL_VERSION, &caps);
    assert!(hello.is_ok(), "{hello:?}");
    let (mut c, hello) = raw_hello(&env, PROTOCOL_VERSION, &caps);
    assert!(hello.is_ok(), "{hello:?}");
    let (mut a, hello) = raw_hello(&env, PROTOCOL_VERSION, &[]);
    assert!(hello.is_ok(), "{hello:?}");
    for (s, size) in [
        (&mut b, size(80, 24)),
        (&mut c, size(120, 40)),
        (&mut a, size(80, 24)),
    ] {
        let r = raw_request(s, 2, Request::Resize { pane, size });
        assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    }
    assert_eq!(pane_size(&mac, pane), (80, 24));
    drop(b);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(pane_size(&mac, pane), (80, 24), "B never owned the size");
    drop(a);
    drop(c);
}

#[test]
fn clients_without_active_sizes_keep_last_resize_winning() {
    let env = Env::new("legacy-size");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();

    let (mut old, _) = raw_hello(&env, PROTOCOL_VERSION, &[]);
    let r = raw_request(
        &mut old,
        2,
        Request::Resize {
            pane,
            size: size(70, 20),
        },
    );
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    assert_eq!(pane_size(&mac, pane), (70, 20));

    // Its input does not give the pane back to anyone, and leaving changes nothing either.
    let _ = raw_request(
        &mut old,
        3,
        Request::Input {
            pane,
            data: b" ".to_vec(),
        },
    );
    drop(old);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(pane_size(&mac, pane), (70, 20));
}

#[test]
fn mobile_clients_get_notifications_but_no_window_commands() {
    let env = Env::new("mobile-events");
    let _daemon = env.start();
    let (mac, mac_events) = env.connect();
    let (phone, phone_events) = mobile(&env);
    let pane = create(&mac, &env.dir);

    // An agent asks for permission: the phone hears about it and can answer.
    mac.request(Request::Input {
        pane,
        data: b"/bin/cat\r".to_vec(),
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(mac.request(Request::PaneInfo { pane }), Ok(Response::PaneInfo(i))
        if i.foreground.as_ref().is_some_and(|f| f.name == "cat"))
    {
        assert!(Instant::now() < deadline, "cat never became the foreground");
        std::thread::sleep(Duration::from_millis(100));
    }
    hook(&mac, pane, "prompt-submit", None);
    hook(&mac, pane, "permission-prompt", None);
    let deadline = Instant::now() + Duration::from_secs(5);
    let prompt = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Event::Notify {
            pane: p,
            permission: Some(prompt),
            ..
        } = phone_events.recv_timeout(left).expect("no notification")
            && p == pane
        {
            break prompt;
        }
    };
    let r = phone.request(Request::AnswerPermission {
        pane,
        prompt,
        allow: true,
    });
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");

    phone
        .request(Request::Ui(UiCommand::Focus { pane }))
        .unwrap();
    // Other events (pane and agent updates) can come first: wait for the one we want.
    let got = |rx: &Receiver<Event>, wait: Duration| {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(Event::Ui(UiCommand::Focus { .. })) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    };
    assert!(
        got(&mac_events, Duration::from_secs(5)),
        "the Mac app should get the UI command"
    );
    assert!(
        !got(&phone_events, Duration::from_secs(1)),
        "the phone is not a desktop window"
    );

    // A phone alone is no open window.
    drop(mac);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match phone.request(Request::Ui(UiCommand::Focus { pane })) {
            Err(e) if e.to_string().contains("no Thurm window is open") => break,
            other => {
                assert!(Instant::now() < deadline, "{other:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// An `Env` with push on (`[push] relay` set; each device names its own relay).
fn push_env(name: &str) -> Env {
    let env = Env::new(name);
    let path = env.dir.join("config/config.toml");
    let mut config = std::fs::read_to_string(&path).unwrap();
    config.push_str("\n[push]\nrelay = \"https://push.example.net\"\n");
    std::fs::write(path, config).unwrap();
    env
}

fn register(c: &Client, device: &str, relay: &str, name: &str) {
    let r = c.request(Request::RegisterPushDevice {
        device: device.into(),
        relay: relay.into(),
        secret: "s".repeat(64),
        host: "studio".into(),
        name: name.into(),
    });
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
}

fn set_push_rules(c: &Client, device: &str, rules: thurm_proto::PushRules) {
    let r = c.request(Request::SetPushRules {
        device: device.into(),
        rules,
    });
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
}

fn fake_relay_with(
    responder: impl Fn(&str, &str) -> &'static str + Send + 'static,
) -> (String, Receiver<(String, String)>) {
    use std::io::{BufRead, BufReader, Read};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (tx, rx) = unbounded();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            let mut len = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
                head.push_str(&line);
            }
            let mut body = vec![0; len];
            let _ = reader.read_exact(&mut body);
            let body_str = String::from_utf8_lossy(&body).into_owned();
            let resp = responder(&head, &body_str);
            let _ = stream.write_all(resp.as_bytes());
            let _ = tx.send((head, body_str));
        }
    });
    (url, rx)
}

/// Runs `/bin/cat` in `pane` and waits for it, so agent hooks have a process to belong to.
fn run_cat(c: &Client, pane: PaneId) {
    c.request(Request::Input {
        pane,
        data: b"/bin/cat\r".to_vec(),
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(c.request(Request::PaneInfo { pane }), Ok(Response::PaneInfo(i))
        if i.foreground.as_ref().is_some_and(|f| f.name == "cat"))
    {
        assert!(Instant::now() < deadline, "cat never became the foreground");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The next `/v1/push` post within `wait`, skipping Live Activity posts.
fn next_push(posts: &Receiver<(String, String)>, wait: Duration) -> Option<serde_json::Value> {
    next_post(posts, "/v1/push", wait)
}

/// The next post to `path` within `wait`, skipping the others.
fn next_post(
    posts: &Receiver<(String, String)>,
    path: &str,
    wait: Duration,
) -> Option<serde_json::Value> {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let (head, body) = posts.recv_timeout(left).ok()?;
        if head.starts_with(&format!("POST {path} ")) {
            return Some(serde_json::from_str(&body).unwrap());
        }
    }
}

/// Whether `events` carries a `PaneRead` for `pane` within `wait`.
fn heard_read(events: &Receiver<Event>, pane: PaneId, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(Event::PaneRead { pane: p }) if p == pane => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}

/// A relay that answers 200 to every request and hands over each one's headers and body.
fn fake_relay() -> (String, Receiver<(String, String)>) {
    use std::io::{BufRead, BufReader, Read};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (tx, rx) = unbounded();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            let mut len = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
                head.push_str(&line);
            }
            let mut body = vec![0; len];
            let _ = reader.read_exact(&mut body);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            let _ = tx.send((head, String::from_utf8_lossy(&body).into_owned()));
        }
    });
    (url, rx)
}

#[test]
fn permission_prompts_reach_registered_phones_when_the_app_is_closed() {
    let env = push_env("push");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (relay, posts) = fake_relay();
    register(&mac, "dev-1", &relay, "iPhone");

    let pane = create(&mac, &env.dir);
    mac.request(Request::Input {
        pane,
        data: b"/bin/cat\r".to_vec(),
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(mac.request(Request::PaneInfo { pane }), Ok(Response::PaneInfo(i))
        if i.foreground.as_ref().is_some_and(|f| f.name == "cat"))
    {
        assert!(Instant::now() < deadline, "cat never became the foreground");
        std::thread::sleep(Duration::from_millis(100));
    }
    hook(&mac, pane, "prompt-submit", None);
    hook(&mac, pane, "permission-prompt", None);

    let (head, body) = posts
        .recv_timeout(Duration::from_secs(10))
        .expect("nothing reached the relay");
    assert!(head.starts_with("POST /v1/push "), "{head}");
    let lower = head.to_ascii_lowercase();
    assert!(lower.contains("x-thurm-signature:"), "{head}");
    assert!(lower.contains("x-thurm-timestamp:"), "{head}");
    let b: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(b["device"], "dev-1");
    assert_eq!(b["host"], "studio");
    assert_eq!(b["pane"], pane);
    assert!(b["permission"].is_u64(), "{body}");
    assert_eq!(b["body"], "asks for permission");

    // With the app open, the phone hears it live instead.
    let (phone, phone_events) = mobile(&env);
    register(&phone, "dev-1", &relay, "iPhone");
    hook(&mac, pane, "stop", None);
    hook(&mac, pane, "prompt-submit", None);
    hook(&mac, pane, "permission-prompt", None);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Event::Notify {
            permission: Some(_),
            ..
        } = phone_events
            .recv_timeout(left)
            .expect("the open app got no notice")
        {
            break;
        }
    }
    assert!(
        posts.recv_timeout(Duration::from_secs(1)).is_err(),
        "pushed while the app was open"
    );
}

#[test]
fn followed_agents_post_live_activity_updates_until_the_pane_closes() {
    let env = push_env("activity");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (relay, posts) = fake_relay();
    let r = mac.request(Request::RegisterPushDevice {
        device: "dev-1".into(),
        relay,
        secret: "s".repeat(64),
        host: "studio".into(),
        name: "iPhone".into(),
    });
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    let pane = create(&mac, &env.dir);
    mac.request(Request::Input {
        pane,
        data: b"/bin/cat\r".to_vec(),
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(mac.request(Request::PaneInfo { pane }), Ok(Response::PaneInfo(i))
        if i.foreground.as_ref().is_some_and(|f| f.name == "cat"))
    {
        assert!(Instant::now() < deadline, "cat never became the foreground");
        std::thread::sleep(Duration::from_millis(100));
    }
    hook(&mac, pane, "prompt-submit", None);

    // Following needs a registered device and a hex token.
    let bad = mac.request(Request::FollowAgent {
        device: "nobody".into(),
        pane,
        token: "ab12".into(),
    });
    assert!(bad.is_err(), "{bad:?}");
    let r = mac.request(Request::FollowAgent {
        device: "dev-1".into(),
        pane,
        token: "ab12cd".into(),
    });
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");

    let activity = |what: &str| -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let (head, body) = posts
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no {what}"));
            if head.starts_with("POST /v1/activity ") {
                return serde_json::from_str(&body).unwrap();
            }
        }
    };
    // Following a non-permission state immediately posts the current daemon state so a permission
    // prompt (or earlier state) resolved before FollowAgent arrived is cleared on the Lock Screen.
    let started = activity("initial working update");
    assert_eq!(started["event"], "update");
    assert_eq!(started["token"], "ab12cd");
    assert_eq!(started["state"]["status"], "working");
    assert_eq!(started["state"]["agent"], "Claude Code");

    hook(&mac, pane, "permission-prompt", None);
    let asked = activity("permission update");
    assert_eq!(asked["event"], "update");
    assert_eq!(asked["token"], "ab12cd");
    assert_eq!(asked["state"]["status"], "permission");
    assert_eq!(asked["state"]["agent"], "Claude Code");
    assert!(asked["state"]["permission"].is_u64());

    // Re-following while a permission prompt is active seeds `last` without posting a request-less
    // overwrite (preserving the phone's locally rendered verbatim request and Allow button).
    let r = mac.request(Request::FollowAgent {
        device: "dev-1".into(),
        pane,
        token: "ef3456".into(),
    });
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    let quiet_until = Instant::now() + Duration::from_millis(400);
    while let Ok((head, body)) =
        posts.recv_timeout(quiet_until.saturating_duration_since(Instant::now()))
    {
        assert!(
            !head.starts_with("POST /v1/activity "),
            "FollowAgent must not push a request-less activity overwrite while a permission prompt is active: {body}"
        );
    }

    hook(&mac, pane, "prompt-submit", None);
    let resumed = activity("working update");
    assert_eq!(resumed["event"], "update");
    assert_eq!(resumed["token"], "ef3456");
    assert_eq!(resumed["state"]["status"], "working");
    assert_eq!(resumed["state"]["agent"], "Claude Code");

    // Following with a fresh token after the permission prompt already resolved immediately sends
    // the resolved working state so a stale Lock Screen prompt is never left behind.
    let r = mac.request(Request::FollowAgent {
        device: "dev-1".into(),
        pane,
        token: "99aa88".into(),
    });
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    let synced = activity("resolved-state sync update");
    assert_eq!(synced["event"], "update");
    assert_eq!(synced["token"], "99aa88");
    assert_eq!(synced["state"]["status"], "working");

    mac.request(Request::ClosePane { pane }).unwrap();
    let end = activity("end");
    assert_eq!(end["event"], "end");
    assert_eq!(end["state"]["status"], "ended");
    assert_eq!(end["state"]["agent"], "Claude Code");
}

/// iOS suspends the app without closing its connection: a phone that stops talking is dropped,
/// and the pane it had resized goes back to the Mac's size.
#[test]
fn a_silent_phone_is_dropped_and_gives_the_pane_back() {
    let env = Env::new("silent-phone");
    let _daemon = env.start_with(&[("THURM_MOBILE_SILENCE_MS", Path::new("800"))]);
    let (mac, _) = env.connect();
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();

    let caps = [thurm_proto::CAP_MOBILE, thurm_proto::CAP_ACTIVE_SIZE];
    let (mut phone, hello) = raw_hello(&env, PROTOCOL_VERSION, &caps);
    assert!(hello.is_ok(), "{hello:?}");
    let r = raw_request(
        &mut phone,
        2,
        Request::Resize {
            pane,
            size: size(50, 30),
        },
    );
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    assert_eq!(pane_size(&mac, pane), (50, 30));

    // Pinging keeps it: still the phone's size after longer than the silence limit.
    for id in 3..6 {
        std::thread::sleep(Duration::from_millis(400));
        let r = raw_request(&mut phone, id, Request::Ping);
        assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    }
    assert_eq!(pane_size(&mac, pane), (50, 30));

    // Then silence, with the connection still open.
    let deadline = Instant::now() + Duration::from_secs(5);
    while pane_size(&mac, pane) != (120, 40) {
        assert!(Instant::now() < deadline, "the silent phone kept the pane");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(phone);
}

/// Reads what the daemon sends a raw phone, on a thread: the output events so far, and whether
/// the daemon closed the connection.
struct Listening {
    outputs: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
}

fn listen(mut phone: UnixStream) -> Listening {
    phone.set_read_timeout(None).unwrap();
    let outputs = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicBool::new(false));
    let (o, c) = (outputs.clone(), closed.clone());
    std::thread::spawn(move || {
        while let Ok(Some(frame)) = codec::read_frame(&mut phone) {
            if let Ok(ServerMessage::Event(Event::Output { .. })) = codec::decode(&frame) {
                o.fetch_add(1, Ordering::Relaxed);
            }
        }
        c.store(true, Ordering::Relaxed);
    });
    Listening { outputs, closed }
}

/// A phone busy with output that it doesn't answer (its session loop is blocked behind it) is
/// not gone: it stays connected past the silence limit while output keeps coming, and goes
/// once the output stops and it says nothing.
#[test]
fn a_phone_receiving_output_stays_connected_while_it_says_nothing() {
    let env = Env::new("busy-phone");
    let _daemon = env.start_with(&[("THURM_MOBILE_SILENCE_MS", Path::new("800"))]);
    let (mac, _) = env.connect();
    let pane = create(&mac, &env.dir);

    let (mut phone, hello) = raw_hello(&env, PROTOCOL_VERSION, &[CAP_MOBILE]);
    assert!(hello.is_ok(), "{hello:?}");
    let r = raw_request(&mut phone, 2, Request::Subscribe { pane });
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    let phone = listen(phone);

    // Stopped by a file rather than ^C, which bash can miss between `echo` and `sleep`.
    let stop = env.dir.join("stop-ticking");
    mac.request(Request::Input {
        pane,
        data: format!(
            "while [ ! -e '{}' ]; do echo tick; sleep 0.2; done\r",
            stop.display()
        )
        .into_bytes(),
    })
    .unwrap();
    // Several silence limits of output, none of it answered.
    std::thread::sleep(Duration::from_millis(3000));
    assert!(
        !phone.closed.load(Ordering::Relaxed),
        "the busy phone was dropped"
    );
    assert!(phone.outputs.load(Ordering::Relaxed) > 5);

    std::fs::write(&stop, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !phone.closed.load(Ordering::Relaxed) {
        assert!(
            Instant::now() < deadline,
            "the phone that went quiet was kept"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A phone that neither sends nor receives anything is dropped after the silence limit.
#[test]
fn a_phone_that_neither_sends_nor_hears_is_dropped() {
    let env = Env::new("deaf-phone");
    let _daemon = env.start_with(&[("THURM_MOBILE_SILENCE_MS", Path::new("800"))]);
    let (phone, hello) = raw_hello(&env, PROTOCOL_VERSION, &[CAP_MOBILE]);
    assert!(hello.is_ok(), "{hello:?}");
    let phone = listen(phone);

    let deadline = Instant::now() + Duration::from_secs(10);
    while !phone.closed.load(Ordering::Relaxed) {
        assert!(Instant::now() < deadline, "the silent phone was kept");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The Mac app says Hello again on its connection (to read the daemon's version) without
/// listing capabilities: its active size must survive that, or the phone keeps the pane.
#[test]
fn a_second_hello_keeps_the_clients_capabilities() {
    let env = Env::new("second-hello");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let r = mac.request(Request::Hello {
        client: "Thurm.app".into(),
        version: PROTOCOL_VERSION,
        ui: true,
        capabilities: vec![],
    });
    assert!(matches!(r, Ok(Response::Hello { .. })), "{r:?}");
    let (phone, _) = mobile(&env);
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    phone
        .request(Request::Resize {
            pane,
            size: size(50, 30),
        })
        .unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));
    drop(phone);
    let deadline = Instant::now() + Duration::from_secs(5);
    while pane_size(&mac, pane) != (120, 40) {
        assert!(
            Instant::now() < deadline,
            "the Mac did not get its size back"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One phone open, another in a pocket: only the open one goes without the push.
#[test]
fn only_the_phone_with_the_app_open_misses_the_push() {
    let env = push_env("push-two-phones");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (relay, posts) = fake_relay();
    let (phone, _phone_events) = mobile(&env);
    register(&phone, "dev-open", &relay, "iPhone");
    register(&mac, "dev-pocket", &relay, "iPad");
    let pane = create(&mac, &env.dir);
    run_cat(&mac, pane);
    hook(&mac, pane, "prompt-submit", None);
    hook(&mac, pane, "permission-prompt", None);
    let b = next_push(&posts, Duration::from_secs(10)).expect("the iPad got nothing");
    assert_eq!(b["device"], "dev-pocket");
    assert!(
        next_push(&posts, Duration::from_secs(1)).is_none(),
        "the open iPhone was pushed too"
    );
}

/// Revoking a phone on the Mac (by its key's name) stops its notices and drops the phones'
/// connections, one without a push registration too (which phone it is, is unknown).
#[test]
fn a_revoked_phone_is_forgotten_and_dropped() {
    let env = push_env("push-revoke");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (relay, posts) = fake_relay();
    let (phone, _phone_events) = mobile(&env);
    register(&phone, "dev-1", &relay, "Nikola's iPhone");
    let (unregistered, _events) = mobile(&env);
    let r = mac.request(Request::RevokePhone {
        name: "Nikola's-iPhone".into(),
    });
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");

    let deadline = Instant::now() + Duration::from_secs(5);
    while phone.request(Request::Ping).is_ok() || unregistered.request(Request::Ping).is_ok() {
        assert!(Instant::now() < deadline, "a phone is still connected");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        mac.request(Request::Ping).is_ok(),
        "the Mac app was dropped"
    );
    let pane = create(&mac, &env.dir);
    run_cat(&mac, pane);
    hook(&mac, pane, "prompt-submit", None);
    hook(&mac, pane, "permission-prompt", None);
    assert!(
        next_push(&posts, Duration::from_secs(2)).is_none(),
        "the revoked phone was pushed"
    );
}

/// Reading a pane on the Mac takes its notice off the phone's lock screen, once.
#[test]
fn a_pane_read_on_the_mac_clears_the_phones_notice() {
    let env = push_env("read-on-mac");
    let _daemon = env.start();
    let (mac, mac_events) = env.connect();
    let (relay, posts) = fake_relay();
    register(&mac, "dev-1", &relay, "iPhone");
    let pane = create(&mac, &env.dir);
    run_cat(&mac, pane);
    hook(&mac, pane, "prompt-submit", None);
    hook(&mac, pane, "permission-prompt", None);
    let first = next_push(&posts, Duration::from_secs(10)).expect("no notice");
    hook(&mac, pane, "stop", None);
    hook(&mac, pane, "prompt-submit", None);
    hook(&mac, pane, "permission-prompt", None);
    let second = next_push(&posts, Duration::from_secs(10)).expect("no second notice");
    assert!(
        second["seq"].as_u64() > first["seq"].as_u64(),
        "{first} {second}"
    );

    mac.request(Request::Focus {
        pane,
        focused: true,
    })
    .unwrap();
    let b = next_post(&posts, "/v1/read", Duration::from_secs(10)).expect("the phone never heard");
    assert_eq!(b["device"], "dev-1");
    assert_eq!(b["host"], "studio");
    assert_eq!(b["pane"], pane);
    // Up to the last notice: one sent after this read stays when the read comes late.
    assert_eq!(b["seq"], second["seq"]);
    assert!(heard_read(&mac_events, pane, Duration::from_secs(5)));

    // Already read: looking again or typing is no news.
    mac.request(Request::Focus {
        pane,
        focused: true,
    })
    .unwrap();
    mac.request(Request::Input {
        pane,
        data: b"x".to_vec(),
    })
    .unwrap();
    assert!(next_post(&posts, "/v1/read", Duration::from_secs(1)).is_none());
    assert!(!heard_read(&mac_events, pane, Duration::from_millis(500)));
}

/// A program's own notification is unread too: reading its pane says so, once.
#[test]
fn a_program_notification_is_read_once() {
    let env = push_env("read-program");
    let _daemon = env.start();
    let (mac, events) = env.connect();
    let pane = create(&mac, &env.dir);
    mac.request(Request::Input {
        pane,
        data: b"printf '\\033]9;done\\a'\r".to_vec(),
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let sound = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Event::Notify { pane: p, sound, .. } =
            events.recv_timeout(left).expect("no notification")
            && p == pane
        {
            break sound;
        }
    };
    assert_eq!(sound, None);

    mac.request(Request::Focus {
        pane,
        focused: true,
    })
    .unwrap();
    assert!(heard_read(&events, pane, Duration::from_secs(5)));

    mac.request(Request::Focus {
        pane,
        focused: true,
    })
    .unwrap();
    assert!(!heard_read(&events, pane, Duration::from_millis(500)));
}

/// Reading a pane on one phone tells the Mac (live) and the other phones (through the relay),
/// but not the phone that read it.
#[test]
fn a_pane_read_on_the_phone_reaches_the_mac_and_other_phones() {
    let env = push_env("read-on-phone");
    let _daemon = env.start();
    let (mac, mac_events) = env.connect();
    let (relay, posts) = fake_relay();
    register(&mac, "dev-pocket", &relay, "iPad");
    let pane = create(&mac, &env.dir);
    run_cat(&mac, pane);
    hook(&mac, pane, "prompt-submit", None);
    hook(&mac, pane, "permission-prompt", None);
    next_push(&posts, Duration::from_secs(10)).expect("no notice");

    let (phone, _phone_events) = mobile(&env);
    register(&phone, "dev-open", &relay, "iPhone");
    phone
        .request(Request::Focus {
            pane,
            focused: true,
        })
        .unwrap();
    assert!(heard_read(&mac_events, pane, Duration::from_secs(5)));
    let b = next_post(&posts, "/v1/read", Duration::from_secs(10)).expect("the iPad never heard");
    assert_eq!(b["device"], "dev-pocket");
    assert!(next_post(&posts, "/v1/read", Duration::from_secs(1)).is_none());
}

/// A closed pane's notices would open nothing: they come down too.
#[test]
fn a_closed_panes_notice_comes_down() {
    let env = push_env("read-on-close");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (relay, posts) = fake_relay();
    register(&mac, "dev-1", &relay, "iPhone");
    let pane = create(&mac, &env.dir);
    run_cat(&mac, pane);
    hook(&mac, pane, "prompt-submit", None);
    hook(&mac, pane, "permission-prompt", None);
    next_push(&posts, Duration::from_secs(10)).expect("no notice");
    mac.request(Request::ClosePane { pane }).unwrap();
    let b = next_post(&posts, "/v1/read", Duration::from_secs(10)).expect("the phone never heard");
    assert_eq!(b["pane"], pane);
}

/// A held pane outlives its process, but the agent's notice goes with it.
#[test]
fn a_held_panes_notice_comes_down_when_it_exits() {
    let env = push_env("read-on-exit");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (relay, posts) = fake_relay();
    register(&mac, "dev-1", &relay, "iPhone");
    let pane = match mac
        .request(Request::CreatePane(CreatePane {
            cwd: Some(env.dir.display().to_string()),
            size: size(80, 24),
            hold: true,
            ..Default::default()
        }))
        .unwrap()
    {
        Response::PaneCreated { pane } => pane,
        other => panic!("{other:?}"),
    };
    run_cat(&mac, pane);
    hook(&mac, pane, "prompt-submit", None);
    hook(&mac, pane, "permission-prompt", None);
    next_push(&posts, Duration::from_secs(10)).expect("no notice");
    // Typing here would read it: end the shell from outside instead.
    let pid = match mac.request(Request::PaneInfo { pane }).unwrap() {
        Response::PaneInfo(info) => info.pid.expect("the shell's pid"),
        other => panic!("{other:?}"),
    };
    std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap();
    let b = next_post(&posts, "/v1/read", Duration::from_secs(10)).expect("the phone never heard");
    assert_eq!(b["pane"], pane);
    assert!(
        matches!(mac.request(Request::PaneInfo { pane }), Ok(Response::PaneInfo(i)) if !i.alive),
        "the held pane went away"
    );
}

/// A held pane outlives its process, not its agent: no state is left there to answer, and a
/// hook arriving late does not bring one back.
#[test]
fn a_held_panes_agent_goes_with_its_process() {
    let env = Env::new("held-agent-exit");
    let _daemon = env.start();
    let (c, events) = env.connect();
    let pane = match c
        .request(Request::CreatePane(CreatePane {
            cwd: Some(env.dir.display().to_string()),
            size: size(80, 24),
            hold: true,
            ..Default::default()
        }))
        .unwrap()
    {
        Response::PaneCreated { pane } => pane,
        other => panic!("{other:?}"),
    };
    run_cat(&c, pane);
    hook(&c, pane, "prompt-submit", None);
    hook(&c, pane, "stop", None);
    assert_eq!(agent(&c, pane).map(|a| a.status), Some(AgentStatus::Done));
    let (pid, title) = match c.request(Request::PaneInfo { pane }).unwrap() {
        Response::PaneInfo(info) => (info.pid.expect("the shell's pid"), info.title),
        other => panic!("{other:?}"),
    };
    std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap();
    // Clients hear it before the exit itself.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut cleared = false;
    loop {
        match events.recv_timeout(Duration::from_millis(200)) {
            Ok(Event::PaneInfo(i)) if i.id == pane && !i.alive && i.agent.is_none() => {
                // What it was at the exit, not the agent's last terminal title.
                assert_eq!(i.title, title);
                cleared = true
            }
            Ok(Event::PaneExited { pane: p, .. }) if p == pane => break,
            _ => assert!(Instant::now() < deadline, "the held pane never exited"),
        }
    }
    assert!(cleared, "no PaneInfo without the agent before PaneExited");
    assert_eq!(agent(&c, pane), None);

    let r = c.request(Request::AgentHook {
        pane,
        agent: "claude".into(),
        event: "stop".into(),
        session_id: None,
        message: None,
        transcript_path: None,
        pgrp: None,
    });
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    assert_eq!(agent(&c, pane), None);
}

/// The iPad showing a tab of splits: it claims the tab's panes instead of paging one.
fn ipad(env: &Env) -> (Arc<Client>, Receiver<Event>) {
    mobile_with(env, &[CAP_MOBILE])
}

fn own(c: &Client, panes: &[PaneId], mode: OwnMode) {
    let r = c
        .request(Request::OwnPanes {
            panes: panes.to_vec(),
            mode,
        })
        .unwrap();
    assert!(matches!(r, Response::Ok), "{r:?}");
}

fn disown(c: &Client, panes: &[PaneId]) {
    let r = c
        .request(Request::DisownPanes {
            panes: panes.to_vec(),
        })
        .unwrap();
    assert!(matches!(r, Response::Ok), "{r:?}");
}

/// The `SizeOwner` events for `pane` that reached `c` so far, in order.
fn owner_events(c: &Client, events: &Receiver<Event>, pane: PaneId) -> Vec<bool> {
    // Everything sent to `c` before the answer to this has been handed over.
    c.request(Request::Ping).unwrap();
    events
        .try_iter()
        .filter_map(|ev| match ev {
            Event::SizeOwner { pane: p, yours } if p == pane => Some(yours),
            _ => None,
        })
        .collect()
}

/// [`raw_request`], keeping the events that came before the answer.
fn raw_request_events(
    s: &mut UnixStream,
    id: u64,
    request: Request,
) -> (Result<Response, String>, Vec<Event>) {
    s.write_all(&codec::encode(&Envelope { id, request }).unwrap())
        .unwrap();
    let mut events = Vec::new();
    loop {
        let frame = codec::read_frame(s).unwrap().expect("daemon closed");
        match codec::decode(&frame).unwrap() {
            ServerMessage::Response { id: got, result } if got == id => return (result, events),
            ServerMessage::Event(ev) => events.push(ev),
            ServerMessage::Response { .. } => {}
        }
    }
}

/// The iPad, which pages no panes, claims the pane it shows: the Mac laying its window out
/// again waits, also for a pane claimed before the iPad sized it.
#[test]
fn a_claimed_pane_keeps_its_size_against_a_mac_relayout() {
    let env = Env::new("own-relayout");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (ipad, _) = ipad(&env);
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    ipad.request(Request::Resize {
        pane,
        size: size(50, 30),
    })
    .unwrap();
    own(&ipad, &[pane], OwnMode::Take);

    mac.request(Request::Resize {
        pane,
        size: size(60, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));

    // Its own resize keeps the claim.
    ipad.request(Request::Resize {
        pane,
        size: size(70, 30),
    })
    .unwrap();
    mac.request(Request::Resize {
        pane,
        size: size(61, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (70, 30));

    // Claimed before the iPad sized it: its first resize applies, the Mac's waits.
    let other = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane: other,
        size: size(120, 40),
    })
    .unwrap();
    own(&ipad, &[other, 999_999], OwnMode::Take);
    mac.request(Request::Resize {
        pane: other,
        size: size(100, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, other), (120, 40));
    ipad.request(Request::Resize {
        pane: other,
        size: size(50, 30),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, other), (50, 30));
}

/// Asking for a pane the phone holds leaves it with the phone; once the phone lets go, the
/// client that asked claims it, and the Mac laying out again waits.
#[test]
fn requesting_a_held_pane_waits_for_the_holder() {
    let env = Env::new("own-request");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (phone, _) = mobile(&env);
    let (ipad, _) = ipad(&env);
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    phone
        .request(Request::Resize {
            pane,
            size: size(50, 30),
        })
        .unwrap();
    ipad.request(Request::Resize {
        pane,
        size: size(70, 30),
    })
    .unwrap();
    own(&ipad, &[pane], OwnMode::Request);
    assert_eq!(pane_size(&mac, pane), (50, 30));

    disown(&phone, &[]);
    assert_eq!(pane_size(&mac, pane), (70, 30));
    mac.request(Request::Resize {
        pane,
        size: size(100, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (70, 30));

    // The same when the phone leaves.
    disown(&ipad, &[pane]);
    assert_eq!(pane_size(&mac, pane), (100, 40));
    phone
        .request(Request::Resize {
            pane,
            size: size(50, 30),
        })
        .unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));
    own(&ipad, &[pane], OwnMode::Request);
    assert_eq!(pane_size(&mac, pane), (50, 30));
    drop(phone);
    let deadline = Instant::now() + Duration::from_secs(5);
    while pane_size(&mac, pane) != (70, 30) {
        assert!(Instant::now() < deadline, "the iPad did not get the pane");
        std::thread::sleep(Duration::from_millis(20));
    }
    mac.request(Request::Resize {
        pane,
        size: size(90, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (70, 30));
}

/// The iPad asks for panes the phone holds before it has sized them: once the phone lets go
/// (of one by disowning it, of the other by leaving), the iPad holds them, its first resize
/// applies, and the Mac's waits.
#[test]
fn a_request_before_resizing_claims_the_pane_when_the_holder_lets_go() {
    let env = Env::new("own-request-unsized");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (phone, _) = mobile(&env);
    let (ipad, _) = ipad(&env);
    let disowned = create(&mac, &env.dir);
    let left = create(&mac, &env.dir);
    for pane in [disowned, left] {
        mac.request(Request::Resize {
            pane,
            size: size(120, 40),
        })
        .unwrap();
        phone
            .request(Request::Resize {
                pane,
                size: size(50, 30),
            })
            .unwrap();
    }
    own(&ipad, &[disowned, left], OwnMode::Request);
    assert_eq!(pane_size(&mac, disowned), (50, 30));
    assert_eq!(pane_size(&mac, left), (50, 30));

    disown(&phone, &[disowned]);
    assert_eq!(pane_size(&mac, disowned), (120, 40));
    drop(phone);
    let deadline = Instant::now() + Duration::from_secs(5);
    while pane_size(&mac, left) != (120, 40) {
        assert!(Instant::now() < deadline, "the phone's size stayed");
        std::thread::sleep(Duration::from_millis(20));
    }

    for pane in [disowned, left] {
        ipad.request(Request::Resize {
            pane,
            size: size(70, 30),
        })
        .unwrap();
        assert_eq!(pane_size(&mac, pane), (70, 30));
        mac.request(Request::Resize {
            pane,
            size: size(100, 40),
        })
        .unwrap();
        assert_eq!(pane_size(&mac, pane), (70, 30));
    }
}

/// Letting go of a claimed pane gives the Mac its size back; the iPad still shows the pane, so
/// using it there takes it again.
#[test]
fn disowning_gives_the_size_to_the_other_client() {
    let env = Env::new("disown");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (ipad, _) = ipad(&env);
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    ipad.request(Request::Resize {
        pane,
        size: size(50, 30),
    })
    .unwrap();
    own(&ipad, &[pane], OwnMode::Take);
    mac.request(Request::Resize {
        pane,
        size: size(100, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));

    disown(&ipad, &[pane]);
    assert_eq!(pane_size(&mac, pane), (100, 40));

    ipad.request(Request::Focus {
        pane,
        focused: true,
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));
}

/// A claim stops a `Resize` only: typing on the Mac takes the pane, and ends the claim.
#[test]
fn typing_on_the_mac_takes_a_claimed_pane() {
    let env = Env::new("own-typing");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (ipad, _) = ipad(&env);
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    ipad.request(Request::Resize {
        pane,
        size: size(50, 30),
    })
    .unwrap();
    own(&ipad, &[pane], OwnMode::Take);

    mac.request(Request::Input {
        pane,
        data: b" ".to_vec(),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (120, 40));

    mac.request(Request::Resize {
        pane,
        size: size(100, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (100, 40));
}

/// Clients that know `SizeOwner` hear it for the panes they subscribe to, from the start; one
/// that doesn't never gets it.
#[test]
fn size_owner_reaches_only_capable_subscribers() {
    let env = Env::new("size-owner-events");
    let _daemon = env.start();
    let (mac, mac_events) = env.connect();
    let (ipad, ipad_events) = ipad(&env);
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();

    mac.request(Request::Subscribe { pane }).unwrap();
    assert_eq!(owner_events(&mac, &mac_events, pane), [true]);
    ipad.request(Request::Subscribe { pane }).unwrap();
    assert_eq!(owner_events(&ipad, &ipad_events, pane), [false]);
    let (mut old, hello) = raw_hello(&env, PROTOCOL_VERSION, &[CAP_MOBILE, CAP_ACTIVE_SIZE]);
    assert!(hello.is_ok(), "{hello:?}");
    let mut old_events = Vec::new();
    let (r, events) = raw_request_events(&mut old, 2, Request::Subscribe { pane });
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    old_events.extend(events);

    ipad.request(Request::Resize {
        pane,
        size: size(50, 30),
    })
    .unwrap();
    assert_eq!(owner_events(&ipad, &ipad_events, pane), [true]);
    assert_eq!(owner_events(&mac, &mac_events, pane), [false]);

    // Claiming a pane it has already changes nothing.
    own(&ipad, &[pane], OwnMode::Take);
    assert!(owner_events(&ipad, &ipad_events, pane).is_empty());
    assert!(owner_events(&mac, &mac_events, pane).is_empty());

    disown(&ipad, &[]);
    assert_eq!(owner_events(&mac, &mac_events, pane), [true]);
    assert_eq!(owner_events(&ipad, &ipad_events, pane), [false]);

    let (r, events) = raw_request_events(&mut old, 3, Request::Ping);
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    old_events.extend(events);
    assert!(
        old_events
            .iter()
            .any(|ev| matches!(ev, Event::Resized { pane: p, .. } if *p == pane)),
        "{old_events:?}"
    );
    assert!(
        !old_events
            .iter()
            .any(|ev| matches!(ev, Event::SizeOwner { .. })),
        "{old_events:?}"
    );
}

/// A claim made before the iPad has sized the pane holds it, but the pane keeps the Mac's size,
/// so the Mac still owns it until the iPad's first resize.
#[test]
fn a_claim_before_resizing_changes_the_owner_with_the_first_resize() {
    let env = Env::new("own-unsized-events");
    let _daemon = env.start();
    let (mac, mac_events) = env.connect();
    let (ipad, ipad_events) = ipad(&env);
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    mac.request(Request::Subscribe { pane }).unwrap();
    ipad.request(Request::Subscribe { pane }).unwrap();
    assert_eq!(owner_events(&mac, &mac_events, pane), [true]);
    assert_eq!(owner_events(&ipad, &ipad_events, pane), [false]);

    own(&ipad, &[pane], OwnMode::Take);
    assert!(owner_events(&mac, &mac_events, pane).is_empty());
    assert!(owner_events(&ipad, &ipad_events, pane).is_empty());
    assert_eq!(pane_size(&mac, pane), (120, 40));

    ipad.request(Request::Resize {
        pane,
        size: size(50, 30),
    })
    .unwrap();
    assert_eq!(owner_events(&ipad, &ipad_events, pane), [true]);
    assert_eq!(owner_events(&mac, &mac_events, pane), [false]);
    assert_eq!(pane_size(&mac, pane), (50, 30));
}

/// Disowning a pane it sized but does not hold (a Mac's ordinary resize) changes nothing.
#[test]
fn disowning_a_pane_it_does_not_hold_changes_nothing() {
    let env = Env::new("disown-unheld");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (ipad, _) = ipad(&env);
    let pane = create(&mac, &env.dir);
    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    ipad.request(Request::Resize {
        pane,
        size: size(50, 30),
    })
    .unwrap();
    mac.request(Request::Resize {
        pane,
        size: size(100, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (100, 40));

    disown(&mac, &[pane]);
    assert_eq!(pane_size(&mac, pane), (100, 40));
    disown(&mac, &[]);
    assert_eq!(pane_size(&mac, pane), (100, 40));
}

/// A claim list naming too many panes is refused, and the connection stays usable; a pane
/// named several times is claimed as if named once.
#[test]
fn oversized_claim_lists_are_refused() {
    let env = Env::new("own-bounds");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (ipad, _) = ipad(&env);
    let pane = create(&mac, &env.dir);
    let many = vec![pane; 1025];
    let err = ipad
        .request(Request::OwnPanes {
            panes: many.clone(),
            mode: OwnMode::Take,
        })
        .unwrap_err()
        .to_string();
    assert!(err.contains("too many panes"), "{err}");
    let err = ipad
        .request(Request::DisownPanes { panes: many })
        .unwrap_err()
        .to_string();
    assert!(err.contains("too many panes"), "{err}");

    mac.request(Request::Resize {
        pane,
        size: size(120, 40),
    })
    .unwrap();
    ipad.request(Request::Resize {
        pane,
        size: size(50, 30),
    })
    .unwrap();
    own(&ipad, &[pane; 1024], OwnMode::Take);
    mac.request(Request::Resize {
        pane,
        size: size(100, 40),
    })
    .unwrap();
    assert_eq!(pane_size(&mac, pane), (50, 30));
    disown(&ipad, &[pane, pane, pane]);
    assert_eq!(pane_size(&mac, pane), (100, 40));
}

/// Replacing a remote host's SSH phone key revokes the retired phone's push registration and
/// active Live Activity follow through the remote host's daemon even when no Mac daemon client is
/// connected, and drops the retired phone's open connection; the replacement registers after.
#[test]
fn remote_key_replacement_revokes_old_push_and_follow_without_mac_client() {
    use thurm_remote::pairing::{
        DeviceKey, OnConflict, PendingPushRevokes, RemoteDaemonSession, authorize_with_push_cleanup,
    };
    use thurm_remote::{RemoteExec, SshError};

    struct LocalRemote(PathBuf);
    impl RemoteExec for LocalRemote {
        fn run(
            &self,
            script: &str,
            args: &[&str],
            _input: Option<&[u8]>,
            _timeout: Duration,
        ) -> Result<String, SshError> {
            let out = Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .arg("thurm")
                .args(args)
                .env("THURM_HOME", &self.0)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            match out.status.code() {
                Some(0) => Ok(stdout),
                code => Err(SshError::Remote {
                    code: code.unwrap_or(-1),
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                }),
            }
        }
    }

    let env = push_env("remote-key-replace");
    let _daemon = env.start();
    let (relay_old, posts_old) = fake_relay();
    let (relay_new, posts_new) = fake_relay();

    let pane = {
        let (setup, _) = env.connect();
        let pane = create(&setup, &env.dir);
        run_cat(&setup, pane);
        hook(&setup, pane, "prompt-submit", None);
        hook(&setup, pane, "permission-prompt", None);
        pane
    };
    // Old SSH-paired phone registers and follows the pane's active permission prompt, and stays
    // connected (no Mac daemon client is connected to the remote host).
    let (old_phone, _old_events) = mobile(&env);
    register(&old_phone, "dev-old", &relay_old, "iPhone");
    old_phone
        .request(Request::FollowAgent {
            device: "dev-old".into(),
            pane,
            token: "aa11bb".into(),
        })
        .unwrap();

    let remote_home = env.dir.join("remote-home");
    std::fs::create_dir_all(&remote_home).unwrap();
    let ssh = LocalRemote(remote_home.clone());
    let pending = PendingPushRevokes::new(env.dir.join("pending.json"));

    let k1 = DeviceKey::parse(
        "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBCX3gCbaYfg5u9YLs2Wl/JueENke93ZHXviQRq40gOlkHjaEa1MveakIBTyg0/VVXe/fFWxV3pteMd9Pe1sUf8g= thurm-ios:iPhone",
    )
    .unwrap();
    // Second valid P-256 public key (different point) under the same device name `iPhone`.
    let k2 = DeviceKey::parse(
        "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBCX3gCbaYfg5u9YLs2Wl/JueENke93ZHXviQRq40gOlkHjaEa1MveakIBTyg0/VVXe/fFWxV3pteMd9Pe1sVf8g= thurm-ios:iPhone",
    )
    .unwrap();

    // Initial authorization writes k1 without needing the daemon.
    assert!(
        !authorize_with_push_cleanup(
            &ssh,
            &k1,
            "devbox",
            &pending,
            "remote:devbox",
            OnConflict::Refuse,
            || -> Result<RemoteDaemonSession, String> { panic!("unexpected daemon open") },
        )
        .unwrap()
    );

    // Replace k1 -> k2 with NO Mac daemon client connected: `authorize_with_push_cleanup`
    // opens a daemon session, replaces authorized_keys, and revokes the name: `dev-old`, its Live
    // Activity follow and its open connection go.
    let sock = env.socket.clone();
    let replaced = authorize_with_push_cleanup(
        &ssh,
        &k2,
        "devbox",
        &pending,
        "remote:devbox",
        OnConflict::Replace,
        move || {
            let client = Client::connect(
                ConnectOptions {
                    socket: sock,
                    spawn_daemon: None,
                    client_name: "thurm-pair-cleanup",
                    ui: false,
                },
                |_| {},
                || {},
            )
            .map_err(|e| e.to_string())?;
            Ok(RemoteDaemonSession::from_client(client))
        },
    )
    .unwrap();
    assert!(replaced);
    assert!(
        old_phone.request(Request::Ping).is_err(),
        "the retired phone's open connection is dropped"
    );

    // Register the replacement phone and follow the pane, then transition agent state:
    // ONLY the replacement phone gets updates; the retired phone gets neither notices nor
    // Live Activity updates.
    {
        let (new_phone, _) = mobile(&env);
        register(&new_phone, "dev-new", &relay_new, "iPhone");
        new_phone
            .request(Request::FollowAgent {
                device: "dev-new".into(),
                pane,
                token: "cc22dd".into(),
            })
            .unwrap();
    }
    let (driver, _) = env.connect();
    hook(&driver, pane, "prompt-submit", None);
    hook(&driver, pane, "permission-prompt", None);

    let mut saw_new_notice = false;
    let mut saw_new_activity = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(saw_new_notice && saw_new_activity) {
        let left = deadline.saturating_duration_since(Instant::now());
        let (head, body) = posts_new
            .recv_timeout(left)
            .expect("replacement phone should receive both notice and activity update");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["device"], "dev-new");
        if head.starts_with("POST /v1/push ") {
            saw_new_notice = true;
        } else if head.starts_with("POST /v1/activity ") {
            saw_new_activity = true;
        }
    }
    assert!(
        posts_old.recv_timeout(Duration::from_millis(500)).is_err(),
        "retired phone must receive neither notices nor Live Activity updates after remote key replacement"
    );
}

#[test]
fn osc7501_permission_blocked_kind_pushes_permission_copy_without_prompt_id() {
    let env = push_env("push-osc7501-perm");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (relay, posts) = fake_relay();
    register(&mac, "dev-1", &relay, "iPhone");

    let pane = create(&mac, &env.dir);
    mac.request(Request::Input {
        pane,
        data: b"printf '\\033]7501;state=blocked:kind=permission:app=terraform:msg=QXBwbHk/\\033\\\\'\r".to_vec(),
    })
    .unwrap();

    let push = next_push(&posts, Duration::from_secs(10)).expect("push for osc7501 permission");
    assert_eq!(push["device"], "dev-1");
    assert_eq!(push["pane"], pane);
    assert_eq!(push["title"], "terraform");
    assert_eq!(push["body"], "asks for permission");
    assert!(push["permission"].is_null(), "PUSH-1 violated: {push:?}");
}

#[test]
fn set_push_rules_filters_notices_by_kind_and_skips_muted_reads() {
    let env = push_env("push-rules-e2e");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (relay, posts) = fake_relay();

    // Unknown device returns an error without dropping the connection.
    let err = mac
        .request(Request::SetPushRules {
            device: "unknown-dev".into(),
            rules: thurm_proto::PushRules::default(),
        })
        .unwrap_err()
        .to_string();
    assert!(err.contains("register the device for push first"), "{err}");

    register(&mac, "dev-filtered", &relay, "FilteredPhone");
    register(&mac, "dev-all", &relay, "AllPhone");
    register(&mac, "dev-disabled", &relay, "MutedPhone");

    set_push_rules(
        &mac,
        "dev-filtered",
        thurm_proto::PushRules {
            enabled: true,
            permission: true,
            needs_input: true,
            done: false,
            error: true,
            push_to_start: false,
        },
    );
    set_push_rules(
        &mac,
        "dev-disabled",
        thurm_proto::PushRules {
            enabled: false,
            ..Default::default()
        },
    );

    let pane = create(&mac, &env.dir);
    run_cat(&mac, pane);

    // 1. Stop -> NoticeKind::Done: only dev-all receives /v1/push.
    hook(&mac, pane, "prompt-submit", None);
    hook(&mac, pane, "stop", None);
    let push_done = next_push(&posts, Duration::from_secs(10)).expect("push for done");
    assert_eq!(push_done["device"], "dev-all");
    assert_eq!(push_done["body"], "finished");
    assert!(
        posts.recv_timeout(Duration::from_millis(350)).is_err(),
        "muted devices must not receive Done push"
    );

    // Focus -> /v1/read goes ONLY to dev-all (never dev-filtered or dev-disabled).
    mac.request(Request::Focus {
        pane,
        focused: true,
    })
    .unwrap();
    let read_done = next_post(&posts, "/v1/read", Duration::from_secs(5)).expect("read for done");
    assert_eq!(read_done["device"], "dev-all");
    assert!(
        posts.recv_timeout(Duration::from_millis(350)).is_err(),
        "muted devices must not receive /v1/read"
    );

    // 2. Notification -> NoticeKind::NeedsInput: dev-filtered and dev-all receive /v1/push;
    //    dev-disabled receives nothing.
    hook(&mac, pane, "notification", None);
    let mut got_devs = Vec::new();
    for _ in 0..2 {
        let p = next_push(&posts, Duration::from_secs(10)).expect("push for needs_input");
        assert_eq!(p["body"], "is waiting for input");
        got_devs.push(p["device"].as_str().unwrap().to_owned());
    }
    got_devs.sort();
    assert_eq!(got_devs, vec!["dev-all", "dev-filtered"]);
    assert!(posts.recv_timeout(Duration::from_millis(350)).is_err());

    mac.request(Request::Focus {
        pane,
        focused: true,
    })
    .unwrap();
    let mut read_devs = Vec::new();
    for _ in 0..2 {
        let r = next_post(&posts, "/v1/read", Duration::from_secs(5)).expect("read for needs_input");
        read_devs.push(r["device"].as_str().unwrap().to_owned());
    }
    read_devs.sort();
    assert_eq!(read_devs, vec!["dev-all", "dev-filtered"]);
    assert!(posts.recv_timeout(Duration::from_millis(350)).is_err());
}

#[test]
fn push_to_start_lifecycle_transitions_to_follow_and_recovers_from_activity_gone() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let env = push_env("push-start-e2e");
    let _daemon = env.start();
    let (mac, _) = env.connect();

    let return_activity_gone = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&return_activity_gone);
    let (relay, posts) = fake_relay_with(move |head, body| {
        if head.starts_with("POST /v1/activity ")
            && flag.load(Ordering::Acquire)
            && body.contains("\"event\":\"start\"")
        {
            "HTTP/1.1 410 Gone\r\nX-Thurm-Activity: unknown\r\nContent-Length: 0\r\n\r\n"
        } else {
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"
        }
    });

    register(&mac, "dev-1", &relay, "iPhone");
    set_push_rules(
        &mac,
        "dev-1",
        thurm_proto::PushRules {
            push_to_start: true,
            ..Default::default()
        },
    );

    let pane = create(&mac, &env.dir);
    run_cat(&mac, pane);

    // 1. Offline device with push_to_start=true receives event: "start" on working turn.
    hook(&mac, pane, "prompt-submit", None);
    let start = next_post(&posts, "/v1/activity", Duration::from_secs(10))
        .expect("push-to-start activity");
    assert_eq!(start["device"], "dev-1");
    assert_eq!(start["host"], "studio");
    assert_eq!(start["pane"], pane);
    assert_eq!(start["event"], "start");
    assert_eq!(start["attributes-type"], "AgentActivityAttributes");
    assert_eq!(
        start["attributes"],
        serde_json::json!({ "host": "studio", "pane": pane })
    );
    assert!(start.get("token").is_none(), "start must omit token: {start:?}");
    assert_eq!(start["state"]["status"], "working");
    assert!(
        start["state"].get("request").is_none(),
        "PUSH-1 violated: {start:?}"
    );

    // 2. Permission prompt on same pane delivers /v1/push, NOT a second event: "start".
    hook(&mac, pane, "permission-prompt", None);
    let push = next_push(&posts, Duration::from_secs(10)).expect("permission push");
    assert_eq!(push["device"], "dev-1");
    assert!(
        next_post(&posts, "/v1/activity", Duration::from_millis(400)).is_none(),
        "must not send a duplicate event: start"
    );

    // 3. Phone opens, re-registers (must NOT wipe rules), follows the pane, then closes.
    let (phone, _) = mobile(&env);
    register(&phone, "dev-1", &relay, "iPhone");
    let r = phone.request(Request::FollowAgent {
        device: "dev-1".into(),
        pane,
        token: "aa11bb".into(),
    });
    assert!(matches!(r, Ok(Response::Ok)), "{r:?}");
    drop(phone);
    std::thread::sleep(Duration::from_millis(150));

    hook(&mac, pane, "stop", None);
    let upd = next_post(&posts, "/v1/activity", Duration::from_secs(10)).expect("follow update");
    assert_eq!(upd["event"], "update");
    assert_eq!(upd["token"], "aa11bb");
    assert_eq!(upd["state"]["status"], "done");

    mac.request(Request::ClosePane { pane }).unwrap();
    let end = next_post(&posts, "/v1/activity", Duration::from_secs(10)).expect("follow end");
    assert_eq!(end["event"], "end");
    assert_eq!(end["token"], "aa11bb");

    // 4. ActivityGone (410 + X-Thurm-Activity: unknown) on start clears push_to_start without
    //    dropping dev-1 registration.
    return_activity_gone.store(true, Ordering::Release);
    let pane2 = create(&mac, &env.dir);
    run_cat(&mac, pane2);
    hook(&mac, pane2, "prompt-submit", None);
    let gone_start =
        next_post(&posts, "/v1/activity", Duration::from_secs(10)).expect("attempted start");
    assert_eq!(gone_start["event"], "start");

    // Drain any transient posts briefly, then confirm dev-1 still receives /v1/push.
    std::thread::sleep(Duration::from_millis(200));
    hook(&mac, pane2, "permission-prompt", None);
    let still_pushed = next_push(&posts, Duration::from_secs(10))
        .expect("device must remain registered after start ActivityGone");
    assert_eq!(still_pushed["device"], "dev-1");

    // 5. Re-enabling SetPushRules(push_to_start: true) restores Push-to-Start.
    mac.request(Request::ClosePane { pane: pane2 }).unwrap();
    return_activity_gone.store(false, Ordering::Release);
    set_push_rules(
        &mac,
        "dev-1",
        thurm_proto::PushRules {
            push_to_start: true,
            ..Default::default()
        },
    );
    let pane3 = create(&mac, &env.dir);
    run_cat(&mac, pane3);
    hook(&mac, pane3, "prompt-submit", None);
    let recovered =
        next_post(&posts, "/v1/activity", Duration::from_secs(10)).expect("recovered start");
    assert_eq!(recovered["event"], "start");
    assert_eq!(recovered["pane"], pane3);
}

#[test]
fn push_to_start_is_suppressed_while_mobile_client_is_open() {
    let env = push_env("push-start-open");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (relay, posts) = fake_relay();

    let (phone, _) = mobile(&env);
    register(&phone, "dev-1", &relay, "iPhone");
    set_push_rules(
        &phone,
        "dev-1",
        thurm_proto::PushRules {
            push_to_start: true,
            ..Default::default()
        },
    );

    let pane = create(&mac, &env.dir);
    run_cat(&mac, pane);
    hook(&mac, pane, "prompt-submit", None);
    assert!(
        next_post(&posts, "/v1/activity", Duration::from_millis(500)).is_none(),
        "push-to-start must be suppressed while mobile client is open"
    );
    hook(&mac, pane, "stop", None);
    assert!(next_post(&posts, "/v1/activity", Duration::from_millis(300)).is_none());

    // Once mobile client disconnects, a fresh working turn triggers event: "start".
    drop(phone);
    std::thread::sleep(Duration::from_millis(200));
    hook(&mac, pane, "prompt-submit", None);
    let start =
        next_post(&posts, "/v1/activity", Duration::from_secs(10)).expect("start after close");
    assert_eq!(start["event"], "start");
    assert_eq!(start["pane"], pane);
}

#[test]
fn git_diff_scoped_and_commits_roundtrip_over_daemon() {
    let env = Env::new("git-diff-scopes");
    std::process::Command::new("git")
        .arg("-C")
        .arg(&env.dir)
        .args(["init", "-q", "-b", "main"])
        .status()
        .unwrap();
    std::fs::write(env.dir.join("tracked.txt"), "base\n").unwrap();
    std::process::Command::new("git")
        .arg("-C")
        .arg(&env.dir)
        .args(["add", "tracked.txt"])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .arg("-C")
        .arg(&env.dir)
        .args([
            "-c",
            "user.name=Dev",
            "-c",
            "user.email=dev@example.com",
            "commit",
            "-q",
            "-m",
            "init repo",
        ])
        .status()
        .unwrap();

    std::fs::write(env.dir.join("tracked.txt"), "staged\n").unwrap();
    std::process::Command::new("git")
        .arg("-C")
        .arg(&env.dir)
        .args(["add", "tracked.txt"])
        .status()
        .unwrap();
    std::fs::write(env.dir.join("tracked.txt"), "unstaged\n").unwrap();
    std::fs::write(env.dir.join("new.txt"), "hi\n").unwrap();

    let _daemon = env.start();
    let (phone, _) = mobile(&env);
    assert!(phone.capabilities().iter().any(|c| c == CAP_GIT_DIFF_SCOPES));

    let pane = create(&phone, &env.dir);

    let Response::GitDiff(staged) = phone
        .request(Request::GitDiffScoped {
            pane,
            scope: thurm_proto::GitDiffScope::Staged,
        })
        .unwrap()
    else {
        panic!("expected GitDiff");
    };
    assert_eq!(staged.files.len(), 1);
    assert!(staged.files[0].patch.contains("+staged"));

    let Response::GitDiff(unstaged) = phone
        .request(Request::GitDiffScoped {
            pane,
            scope: thurm_proto::GitDiffScope::Unstaged,
        })
        .unwrap()
    else {
        panic!("expected GitDiff");
    };
    assert!(unstaged.files.iter().any(|f| f.path == "tracked.txt" && f.patch.contains("+unstaged")));
    assert!(unstaged.files.iter().any(|f| f.path == "new.txt" && f.status == thurm_proto::GitFileStatus::Untracked));

    let Response::GitCommits(commits) = phone
        .request(Request::GitCommits {
            pane,
            limit: Some(10),
        })
        .unwrap()
    else {
        panic!("expected GitCommits");
    };
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].summary, "init repo");

    let Response::GitDiff(commit_diff) = phone
        .request(Request::GitDiffScoped {
            pane,
            scope: thurm_proto::GitDiffScope::Commit {
                rev: Some(commits[0].oid.clone()),
            },
        })
        .unwrap()
    else {
        panic!("expected GitDiff");
    };
    assert_eq!(commit_diff.files.len(), 1);
    assert_eq!(commit_diff.files[0].path, "tracked.txt");
    assert_eq!(commit_diff.files[0].status, thurm_proto::GitFileStatus::Added);
}

#[test]
fn pane_titles_preserves_shell_title_alongside_agent_topic() {
    let env = Env::new("pane-titles-e2e");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (legacy, rx_legacy) = mobile_with(&env, &[CAP_MOBILE, CAP_PANE_PAGER, CAP_AGENT_ACTIVITY]);
    let (titles, rx_titles) = mobile_with(
        &env,
        &[
            CAP_MOBILE,
            CAP_PANE_PAGER,
            CAP_AGENT_ACTIVITY,
            CAP_PANE_TITLES,
        ],
    );
    assert!(titles.capabilities().iter().any(|c| c == CAP_PANE_TITLES));

    let pane = create(&mac, &env.dir);
    run_cat(&mac, pane);

    // Set an OSC 2 shell title while an agent with a generated topic is active.
    mac.request(Request::Input {
        pane,
        data: b"\x1b]2;zsh ~/src/project\x07title-one\r".to_vec(),
    })
    .unwrap();
    let mut got_initial = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(Response::PaneTitles(pt)) = titles.request(Request::PaneInfo { pane })
            && pt.shell_title.as_deref() == Some("zsh ~/src/project")
        {
            got_initial = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(got_initial, "expected shell_title from OSC 2 title");

    // Set agent topic via hook: info.title becomes topic while shell_title stays preserved.
    hook(&mac, pane, "prompt-submit", None);
    mac.request(Request::AgentHook {
        pane,
        agent: "claude".into(),
        event: "session-title".into(),
        session_id: None,
        message: Some("Fix login bug".into()),
        transcript_path: None,
        pgrp: fg_pgrp(&mac, pane),
    })
    .unwrap();

    let Response::PaneTitles(pt) = titles.request(Request::PaneInfo { pane }).unwrap() else {
        panic!("expected Response::PaneTitles");
    };
    assert_eq!(pt.info.title, "Fix login bug");
    assert_eq!(pt.shell_title.as_deref(), Some("zsh ~/src/project"));

    let Response::PanesWithTitles(list) = titles.request(Request::ListPanes).unwrap() else {
        panic!("expected Response::PanesWithTitles");
    };
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].info.title, "Fix login bug");
    assert_eq!(list[0].shell_title.as_deref(), Some("zsh ~/src/project"));

    // Older CAP_AGENT_ACTIVITY-only client continues receiving Response::PaneActivity.
    let Response::PaneActivity(act) = legacy.request(Request::PaneInfo { pane }).unwrap() else {
        panic!("expected Response::PaneActivity for legacy client");
    };
    assert_eq!(act.info.title, "Fix login bug");

    // Drain prior events and emit a shell-title-only spinner update while agent topic stays fixed.
    while rx_legacy.try_recv().is_ok() {}
    while rx_titles.try_recv().is_ok() {}

    titles
        .request(Request::Input {
            pane,
            data: b"\x1b]2;\xE2\x97\x90 Claude Code\x07title-two\r".to_vec(),
        })
        .unwrap();

    // Monitor coalesces the shell_title update onto Event::PaneTitles without sending PaneActivity
    // title churn to the legacy client.
    let mut saw_titles_event = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(Event::PaneTitles(pt)) = rx_titles.recv_timeout(Duration::from_millis(200))
            && pt.info.id == pane
            && pt.shell_title.as_deref() == Some("◐ Claude Code")
        {
            assert_eq!(pt.info.title, "Fix login bug");
            saw_titles_event = true;
            break;
        }
    }
    assert!(saw_titles_event, "expected coalesced Event::PaneTitles with updated shell_title");

    // Legacy client should still see zero PaneActivity title-change events from that spinner update
    // (only the periodic 2s idle_ms tick, if any, with unchanged title "Fix login bug").
    while let Ok(ev) = rx_legacy.try_recv() {
        if let Event::PaneActivity(a) = ev {
            assert_eq!(a.info.title, "Fix login bug");
        }
    }
}

#[test]
fn answer_permission_with_and_interrupt_agent_e2e() {
    let env = Env::new("perm-actions-e2e");
    let _daemon = env.start();
    let (mac, _) = env.connect();
    let (phone, rx_phone) = mobile(&env);
    assert!(phone.capabilities().iter().any(|c| c == CAP_PERMISSION_ACTIONS));
    assert!(phone.capabilities().iter().any(|c| c == CAP_AGENT_INTERRUPT));

    let pane = create(&mac, &env.dir);
    mac.request(Request::Input {
        pane,
        data: b"stty -echo && /bin/cat\r".to_vec(),
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(mac.request(Request::PaneInfo { pane }), Ok(Response::PaneInfo(i))
        if i.foreground.as_ref().is_some_and(|f| f.name == "cat"))
    {
        assert!(Instant::now() < deadline, "cat never became the foreground");
        std::thread::sleep(Duration::from_millis(50));
    }

    // Put a 2-option prompt on screen first: AllowForSession must fail closed and keep prompt.
    mac.request(Request::Input {
        pane,
        data: b"Do you want to proceed?\r1. Yes\r2. No\r".to_vec(),
    })
    .unwrap();
    wait_match(&mac, pane, "2\\. No");

    hook(&mac, pane, "prompt-submit", None);
    hook(&mac, pane, "permission-prompt", None);
    let Response::PendingPrompt(Some(pp)) =
        phone.request(Request::GetPendingPrompt { pane }).unwrap()
    else {
        panic!("expected PendingPrompt");
    };

    let err_2opt = phone
        .request(Request::AnswerPermissionWith {
            pane,
            prompt: pp.prompt,
            action: thurm_proto::PermissionAction::AllowForSession,
        })
        .unwrap_err();
    assert!(
        err_2opt.to_string().contains("session approval"),
        "{err_2opt}"
    );
    // Prompt remains untouched.
    assert!(matches!(
        phone.request(Request::GetPendingPrompt { pane }).unwrap(),
        Response::PendingPrompt(Some(p)) if p.prompt == pp.prompt
    ));

    // Attached terminal blocks AnswerPermissionWith and InterruptAgent.
    mac.request(Request::AttachTerminal {
        pane,
        size: size(80, 24),
    })
    .unwrap();
    let err_attached = phone
        .request(Request::AnswerPermissionWith {
            pane,
            prompt: pp.prompt,
            action: thurm_proto::PermissionAction::AllowOnce,
        })
        .unwrap_err();
    assert!(err_attached.to_string().contains("attached terminal"), "{err_attached}");
    mac.request(Request::DetachTerminal { pane }).unwrap();

    // Put a 3-option Claude-style prompt on screen and trigger a fresh permission-prompt hook.
    mac.request(Request::Input {
        pane,
        data: b"Do you want to proceed?\r1. Yes\r2. Yes, allow during this session\r3. No, and tell Claude what to do\r".to_vec(),
    })
    .unwrap();
    wait_match(&mac, pane, "tell Claude what to do");
    hook(&mac, pane, "permission-prompt", None);
    let Response::PendingPrompt(Some(pp2)) =
        phone.request(Request::GetPendingPrompt { pane }).unwrap()
    else {
        panic!("expected second PendingPrompt");
    };

    while rx_phone.try_recv().is_ok() {}
    assert!(matches!(
        phone
            .request(Request::AnswerPermissionWith {
                pane,
                prompt: pp2.prompt,
                action: thurm_proto::PermissionAction::DenyWithReason {
                    reason: "use ripgrep instead".into(),
                },
            })
            .unwrap(),
        Response::Ok
    ));
    wait_match(&mac, pane, "3use ripgrep instead");
    assert!(
        heard_read(&rx_phone, pane, Duration::from_secs(5)),
        "AnswerPermissionWith must trigger pane_read"
    );

    // Also verify AllowForSession succeeds on the 3-option prompt and triggers pane_read.
    hook(&mac, pane, "permission-prompt", None);
    let Response::PendingPrompt(Some(pp3)) =
        phone.request(Request::GetPendingPrompt { pane }).unwrap()
    else {
        panic!("expected third PendingPrompt");
    };
    while rx_phone.try_recv().is_ok() {}
    assert!(matches!(
        phone
            .request(Request::AnswerPermissionWith {
                pane,
                prompt: pp3.prompt,
                action: thurm_proto::PermissionAction::AllowForSession,
            })
            .unwrap(),
        Response::Ok
    ));
    assert!(
        heard_read(&rx_phone, pane, Duration::from_secs(5)),
        "AllowForSession must trigger pane_read"
    );

    // Agent is now Working; InterruptAgent succeeds while attached rejects, and fails when Idle.
    mac.request(Request::AttachTerminal {
        pane,
        size: size(80, 24),
    })
    .unwrap();
    let err_int_att = phone.request(Request::InterruptAgent { pane }).unwrap_err();
    assert!(err_int_att.to_string().contains("attached terminal"), "{err_int_att}");
    mac.request(Request::DetachTerminal { pane }).unwrap();

    assert!(matches!(
        phone.request(Request::InterruptAgent { pane }).unwrap(),
        Response::Ok
    ));

    hook(&mac, pane, "stop", None);
    let err_idle = phone.request(Request::InterruptAgent { pane }).unwrap_err();
    assert!(
        err_idle.to_string().contains("no working agent"),
        "{err_idle}"
    );
}
