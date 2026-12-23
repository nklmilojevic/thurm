//! Clipboard tools in a pane: copies go to the apps, pastes ask the app that last focused the
//! pane.

use std::io::Write;
use std::os::unix::net::UnixStream;

use super::*;

/// A pane's clipboard tool: no UI, like `thurm clip`.
fn tool(env: &Env) -> Arc<Client> {
    let stream = thurm_client::connect_daemon(&env.socket).unwrap();
    Client::from_stream(stream, "e2e-clip", false, &[], |_| {}, || {}).expect("connect")
}

fn get(
    c: &Arc<Client>,
    pane: PaneId,
    mime: &str,
) -> std::thread::JoinHandle<Result<Vec<u8>, String>> {
    let c = c.clone();
    let mime = mime.to_owned();
    std::thread::spawn(
        move || match c.request(Request::ClipboardGet { pane, mime }) {
            Ok(Response::ClipboardData { data }) => Ok(data),
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(e.to_string()),
        },
    )
}

/// The next clipboard query on `rx`, skipping other events.
fn query(rx: &Receiver<Event>) -> Option<(PaneId, u64, String)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Ok(ev) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        if let Event::ClipboardQuery { pane, id, mime } = ev {
            return Some((pane, id, mime));
        }
    }
    None
}

fn no_query(rx: &Receiver<Event>) {
    while let Ok(ev) = rx.recv_timeout(Duration::from_millis(300)) {
        assert!(!matches!(ev, Event::ClipboardQuery { .. }), "{ev:?}");
    }
}

/// An `Env` whose daemon has `terminal.osc52 = osc52`: copies and pastes need it to allow them.
fn clip_env(name: &str, osc52: &str) -> Env {
    let env = Env::new(name);
    std::fs::write(
        env.dir.join("config/config.toml"),
        format!("[terminal]\nshell = [\"/bin/sh\"]\nosc52 = \"{osc52}\"\n"),
    )
    .unwrap();
    env
}

fn focus(c: &Client, pane: PaneId) {
    c.request(Request::Focus {
        pane,
        focused: true,
    })
    .unwrap();
}

fn answer(c: &Client, id: u64, data: Option<Vec<u8>>) -> Result<Response, String> {
    c.request(Request::ClipboardAnswer { id, data })
        .map_err(|e| e.to_string())
}

#[test]
fn a_paste_asks_the_app_that_focused_the_pane_last() {
    let env = clip_env("clip-route", "copy-paste");
    let _daemon = env.start();
    let (a, a_rx) = env.connect();
    let (b, b_rx) = env.connect();
    let pane = create(&a, &env.dir);
    let other = create(&a, &env.dir);
    focus(&a, pane);
    focus(&b, pane);
    focus(&a, other);
    let tool = tool(&env);

    let paste = get(&tool, pane, CLIP_TEXT);
    let (p, id, mime) = query(&b_rx).expect("b focused the pane last");
    assert_eq!((p, mime.as_str()), (pane, CLIP_TEXT));
    no_query(&a_rx);
    assert!(
        answer(&a, id, Some(b"not mine".to_vec())).is_err(),
        "only the app asked answers"
    );
    answer(&b, id, Some(b"hello".to_vec())).unwrap();
    assert_eq!(paste.join().unwrap(), Ok(b"hello".to_vec()));
    assert!(answer(&b, id, None).is_err(), "answered once");

    // Images come back as they are.
    let png = vec![0x89, b'P', b'N', b'G', 0, 1, 2, 255];
    let paste = get(&tool, other, CLIP_PNG);
    let (_, id, mime) = query(&a_rx).expect("a focused the other pane");
    assert_eq!(mime, CLIP_PNG);
    answer(&a, id, Some(png.clone())).unwrap();
    assert_eq!(paste.join().unwrap(), Ok(png));

    // The app that looked last is gone: another one is asked.
    drop(b);
    std::thread::sleep(Duration::from_millis(200));
    let paste = get(&tool, pane, CLIP_TARGETS);
    let (_, id, _) = query(&a_rx).expect("falls back to a connected app");
    answer(&a, id, Some(format!("{CLIP_TEXT}\n").into_bytes())).unwrap();
    assert_eq!(paste.join().unwrap(), Ok(b"text/plain\n".to_vec()));

    let Err(e) = get(&tool, pane, "image/jpeg").join().unwrap() else {
        panic!("only text and png");
    };
    assert!(e.contains("unsupported"), "{e}");
    assert!(get(&tool, u64::MAX, CLIP_TEXT).join().unwrap().is_err());
}

#[test]
fn a_refusal_reaches_the_tool() {
    let env = clip_env("clip-deny", "copy-paste");
    let _daemon = env.start();
    let (app, rx) = env.connect();
    let pane = create(&app, &env.dir);
    focus(&app, pane);
    let tool = tool(&env);
    let paste = get(&tool, pane, CLIP_TEXT);
    let (_, id, _) = query(&rx).unwrap();
    answer(&app, id, None).unwrap();
    let e = paste.join().unwrap().unwrap_err();
    assert!(e.contains("not shared"), "{e}");
}

#[test]
fn a_paste_gives_up_when_the_app_says_nothing() {
    let env = clip_env("clip-timeout", "copy-paste");
    let _daemon = env.start_with(&[("THURM_CLIP_TIMEOUT_MS", Path::new("400"))]);
    let (app, rx) = env.connect();
    let pane = create(&app, &env.dir);
    focus(&app, pane);
    let tool = tool(&env);
    let started = Instant::now();
    let paste = get(&tool, pane, CLIP_TEXT);
    let (_, id, _) = query(&rx).unwrap();
    let e = paste.join().unwrap().unwrap_err();
    assert!(e.contains("did not answer"), "{e}");
    assert!(started.elapsed() >= Duration::from_millis(400));
    assert!(
        answer(&app, id, Some(b"late".to_vec())).is_err(),
        "too late"
    );
}

#[test]
fn clipboards_over_32_mib_are_refused() {
    let env = clip_env("clip-cap", "copy-paste");
    let _daemon = env.start();
    let (app, rx) = env.connect();
    let pane = create(&app, &env.dir);
    focus(&app, pane);
    let tool = tool(&env);
    let paste = get(&tool, pane, CLIP_PNG);
    let (_, id, _) = query(&rx).unwrap();
    assert!(answer(&app, id, Some(vec![0; CLIP_MAX + 1])).is_err());
    let e = paste.join().unwrap().unwrap_err();
    assert!(e.contains("32 MiB"), "{e}");

    let e = tool
        .request(Request::ClipboardSet {
            pane,
            text: "x".repeat(CLIP_MAX + 1),
        })
        .unwrap_err()
        .to_string();
    assert!(e.contains("32 MiB"), "{e}");
}

/// A client sending pastes without waiting for answers gets the ones over the limit refused at
/// once, and the app is asked only for those let through.
#[test]
fn a_flood_of_pastes_is_bounded() {
    let env = clip_env("clip-flood", "copy-paste");
    let _daemon = env.start_with(&[("THURM_CLIP_TIMEOUT_MS", Path::new("20000"))]);
    let (app, rx) = env.connect();
    let pane = create(&app, &env.dir);
    focus(&app, pane);
    let mut s = UnixStream::connect(&env.socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let hello = Request::Hello {
        client: "e2e-flood".into(),
        version: PROTOCOL_VERSION,
        ui: false,
        capabilities: CAPABILITIES.iter().map(|c| (*c).to_owned()).collect(),
    };
    let mut frames = codec::encode(&Envelope {
        id: 1,
        request: hello,
    })
    .unwrap();
    const SENT: u64 = 200;
    for id in 2..2 + SENT {
        frames.extend(
            codec::encode(&Envelope {
                id,
                request: Request::ClipboardGet {
                    pane,
                    mime: CLIP_TEXT.into(),
                },
            })
            .unwrap(),
        );
    }
    let started = Instant::now();
    s.write_all(&frames).unwrap();
    let mut refused = 0;
    while refused < SENT - 64 {
        let frame = codec::read_frame(&mut s).unwrap().expect("daemon closed");
        if let ServerMessage::Response { result: Err(e), .. } = codec::decode(&frame).unwrap() {
            assert!(e.contains("too many"), "{e}");
            refused += 1;
        }
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "refused at once, not after the answer timeout"
    );
    let mut asked = 0;
    while query(&rx).is_some() {
        asked += 1;
        if asked == 64 {
            break;
        }
    }
    assert_eq!(asked, 64);
    no_query(&rx);
}

/// Runs `req` from `c` on a thread of its own: a tool waiting for the app's answer.
fn ask(c: &Arc<Client>, req: Request) -> std::thread::JoinHandle<Result<Response, String>> {
    let c = c.clone();
    std::thread::spawn(move || c.request(req).map_err(|e| e.to_string()))
}

/// The next copy or clear the app is asked to do, skipping other events.
fn write_of(rx: &Receiver<Event>) -> Option<(PaneId, u64, Option<String>)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Ok(ev) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        match ev {
            Event::ClipboardWrite { pane, id, text } => return Some((pane, id, text)),
            Event::ClipboardStore { text, .. } => panic!("stored {text:?} with no answer"),
            Event::ClipboardSpoolReady { .. } => panic!("spooled clipboard with no answer"),
            _ => {}
        }
    }
    None
}

fn nothing_asked(rx: &Receiver<Event>) {
    while let Ok(ev) = rx.recv_timeout(Duration::from_millis(300)) {
        assert!(
            !matches!(
                ev,
                Event::ClipboardQuery { .. }
                    | Event::ClipboardWrite { .. }
                    | Event::ClipboardStore { .. }
                    | Event::ClipboardSpoolReady { .. }
            ),
            "{ev:?}"
        );
    }
}

/// A copy and a clear go to the app that focused the pane last, and the tool hears whether that
/// app took them: this Mac's own policy may refuse what the host allows.
#[test]
fn copies_and_clears_are_answered_by_the_app() {
    let env = clip_env("clip-copy", "copy-paste");
    let _daemon = env.start();
    let (a, a_rx) = env.connect();
    let (b, b_rx) = env.connect();
    let pane = create(&a, &env.dir);
    focus(&a, pane);
    focus(&b, pane);
    let tool = tool(&env);
    for (req, text) in [
        (
            Request::ClipboardSet {
                pane,
                text: "copied".into(),
            },
            Some("copied".to_string()),
        ),
        (Request::ClipboardClear { pane }, None),
    ] {
        let done = ask(&tool, req.clone());
        let (p, id, asked) = write_of(&b_rx).expect("b focused the pane last");
        assert_eq!((p, asked), (pane, text.clone()));
        answer(&b, id, Some(Vec::new())).unwrap();
        assert!(matches!(done.join().unwrap(), Ok(Response::Ok)));

        let refused = ask(&tool, req);
        let (_, id, _) = write_of(&b_rx).unwrap();
        answer(&b, id, None).unwrap();
        let e = refused.join().unwrap().unwrap_err();
        assert!(e.contains("terminal.osc52"), "{text:?}: {e}");
    }
    nothing_asked(&a_rx);
    for req in [
        Request::ClipboardSet {
            pane: u64::MAX,
            text: "x".into(),
        },
        Request::ClipboardClear { pane: u64::MAX },
    ] {
        assert!(tool.request(req).is_err());
    }
}

#[test]
fn this_hosts_osc52_setting_applies_to_clipboard_tools() {
    for (osc52, copy, paste) in [
        ("disabled", false, false),
        ("copy", true, false),
        ("paste", false, true),
        ("copy-paste", true, true),
    ] {
        let env = clip_env(&format!("clip-osc52-{osc52}"), osc52);
        let _daemon = env.start();
        let (app, rx) = env.connect();
        let pane = create(&app, &env.dir);
        focus(&app, pane);
        let tool = tool(&env);
        for req in [
            Request::ClipboardSet {
                pane,
                text: "x".into(),
            },
            Request::ClipboardClear { pane },
        ] {
            let done = ask(&tool, req);
            if copy {
                let (_, id, _) = write_of(&rx).expect("asked");
                answer(&app, id, Some(Vec::new())).unwrap();
                assert!(done.join().unwrap().is_ok(), "{osc52}");
            } else {
                let e = done.join().unwrap().unwrap_err();
                assert!(e.contains("terminal.osc52"), "{osc52}: {e}");
                nothing_asked(&rx);
            }
        }
        for mime in [CLIP_TEXT, CLIP_TARGETS] {
            let paste_thread = get(&tool, pane, mime);
            if paste {
                let (_, id, _) = query(&rx).expect("asked");
                answer(&app, id, Some(b"y".to_vec())).unwrap();
                assert!(paste_thread.join().unwrap().is_ok(), "{osc52} {mime}");
            } else {
                let e = paste_thread.join().unwrap().unwrap_err();
                assert!(e.contains("terminal.osc52"), "{osc52} {mime}: {e}");
                no_query(&rx);
            }
        }
    }
}

/// Clipboard contents on their way through the daemon are bounded in all: an answer or a copy
/// over what is left is refused, and what was held is given back once written.
#[test]
fn clipboard_data_held_at_once_is_bounded() {
    let env = clip_env("clip-held", "copy-paste");
    let _daemon = env.start_with(&[("THURM_CLIP_HELD_BYTES", Path::new("1000"))]);
    let (app, rx) = env.connect();
    let pane = create(&app, &env.dir);
    focus(&app, pane);
    let tool = tool(&env);
    for _ in 0..3 {
        let paste = get(&tool, pane, CLIP_PNG);
        let (_, id, _) = query(&rx).unwrap();
        answer(&app, id, Some(vec![1; 600])).unwrap();
        assert_eq!(
            paste.join().unwrap(),
            Ok(vec![1; 600]),
            "given back after each"
        );
    }
    let paste = get(&tool, pane, CLIP_PNG);
    let (_, id, _) = query(&rx).unwrap();
    assert!(answer(&app, id, Some(vec![1; 1001])).is_err());
    let e = paste.join().unwrap().unwrap_err();
    assert!(e.contains("too much clipboard data"), "{e}");
    let e = tool
        .request(Request::ClipboardSet {
            pane,
            text: "x".repeat(1001),
        })
        .unwrap_err()
        .to_string();
    assert!(e.contains("too much clipboard data"), "{e}");
    let done = ask(
        &tool,
        Request::ClipboardSet {
            pane,
            text: "x".repeat(1000),
        },
    );
    let (_, id, _) = write_of(&rx).unwrap();
    answer(&app, id, Some(Vec::new())).unwrap();
    assert!(matches!(done.join().unwrap(), Ok(Response::Ok)));
}

/// A raw connection that says Hello and then sends `requests`, reading nothing back.
fn stalled(env: &Env, ui: bool, requests: Vec<Request>) -> UnixStream {
    let mut s = UnixStream::connect(&env.socket).unwrap();
    let hello = Request::Hello {
        client: "e2e-stalled".into(),
        version: PROTOCOL_VERSION,
        ui,
        capabilities: CAPABILITIES.iter().map(|c| (*c).to_owned()).collect(),
    };
    for (id, request) in std::iter::once(hello).chain(requests).enumerate() {
        s.write_all(
            &codec::encode(&Envelope {
                id: id as u64 + 1,
                request,
            })
            .unwrap(),
        )
        .unwrap();
    }
    s
}

const MIB: usize = 1024 * 1024;

/// Pastes answered for a tool that does not read them stay counted until written: past the
/// limit, more answers are refused, though each one is queued as soon as it arrives.
#[test]
fn answers_queued_for_a_tool_that_does_not_read_are_bounded() {
    let env = clip_env("clip-stalled-tool", "copy-paste");
    let held = (3 * MIB).to_string();
    let _daemon = env.start_with(&[("THURM_CLIP_HELD_BYTES", Path::new(&held))]);
    let (app, rx) = env.connect();
    let pane = create(&app, &env.dir);
    focus(&app, pane);
    let gets = (0..5)
        .map(|_| Request::ClipboardGet {
            pane,
            mime: CLIP_PNG.into(),
        })
        .collect();
    let _tool = stalled(&env, false, gets);
    let mut taken = 0;
    for _ in 0..5 {
        let (_, id, _) = query(&rx).expect("asked");
        if answer(&app, id, Some(vec![7; MIB])).is_ok() {
            taken += 1;
        }
        // Let the waiting thread queue it for the tool.
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(taken, 3, "3 MiB queued for a tool that reads none of it");
}

/// Copies queued for an app that does not read them stay counted: past the limit, a tool's copy
/// is refused at once instead of queued.
#[test]
fn copies_queued_for_an_app_that_does_not_read_are_bounded() {
    let env = clip_env("clip-stalled-app", "copy-paste");
    let held = (3 * MIB).to_string();
    let _daemon = env.start_with(&[
        ("THURM_CLIP_HELD_BYTES", Path::new(&held)),
        ("THURM_CLIP_TIMEOUT_MS", Path::new("300")),
    ]);
    let tool = tool(&env);
    let pane = create(&tool, &env.dir);
    let _app = stalled(
        &env,
        true,
        vec![Request::Focus {
            pane,
            focused: true,
        }],
    );
    std::thread::sleep(Duration::from_millis(200));
    for i in 0..3 {
        let e = tool
            .request(Request::ClipboardSet {
                pane,
                text: "c".repeat(MIB),
            })
            .unwrap_err()
            .to_string();
        assert!(e.contains("did not answer"), "copy {i}: {e}");
    }
    let started = Instant::now();
    let e = tool
        .request(Request::ClipboardSet {
            pane,
            text: "c".repeat(MIB),
        })
        .unwrap_err()
        .to_string();
    assert!(e.contains("too much clipboard data"), "{e}");
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "refused at once"
    );
}

/// A plugin's `request` of a clipboard tool's request is refused with a reason (JSON would make
/// its up to 32 MiB many times that), and the requests of its own still work for that client.
#[test]
fn clipboard_requests_are_not_taken_through_request() {
    let env = clip_env("clip-plugin", "copy-paste");
    let _daemon = env.start();
    let (app, rx) = env.connect();
    let pane = create(&app, &env.dir);
    focus(&app, pane);
    let plugin = tool(&env);
    for req in [
        Request::ClipboardGet {
            pane,
            mime: CLIP_TEXT.into(),
        },
        Request::ClipboardSet {
            pane,
            text: "x".into(),
        },
        Request::ClipboardClear { pane },
        Request::ClipboardAnswer {
            id: 1,
            data: Some(vec![0; 16]),
        },
    ] {
        let e = plugin
            .request(Request::Ext {
                method: ext::method::REQUEST.into(),
                params: serde_json::json!({ "request": req }).to_string(),
            })
            .unwrap_err()
            .to_string();
        assert!(e.contains("not through `request`"), "{e}");
    }
    nothing_asked(&rx);
    let copied = ask(
        &plugin,
        Request::ClipboardSet {
            pane,
            text: "direct".into(),
        },
    );
    let (_, id, _) = write_of(&rx).expect("asked");
    answer(&app, id, Some(Vec::new())).unwrap();
    assert!(copied.join().unwrap().is_ok());
}

/// Only programs on this machine use the clipboard tools' requests: a phone sending them for a
/// pane is refused, and no app is asked.
#[test]
fn a_phone_cannot_use_the_tools_requests() {
    let env = clip_env("clip-phone-asks", "copy-paste");
    let _daemon = env.start();
    let (app, rx) = env.connect();
    let pane = create(&app, &env.dir);
    focus(&app, pane);
    let stream = thurm_client::connect_daemon(&env.socket).unwrap();
    let phone =
        Client::from_stream(stream, "e2e-ios", false, &[CAP_MOBILE], |_| {}, || {}).unwrap();
    for req in [
        Request::ClipboardGet {
            pane,
            mime: CLIP_TEXT.into(),
        },
        Request::ClipboardSet {
            pane,
            text: "x".into(),
        },
        Request::ClipboardClear { pane },
    ] {
        let e = phone.request(req).unwrap_err().to_string();
        assert!(e.contains("programs on this machine"), "{e}");
    }
    nothing_asked(&rx);
}

/// An app from before clipboard tools, a UI without the capability, that focuses `pane`. Raw:
/// [`Client`] would add the capabilities of this build.
fn old_app(env: &Env, pane: PaneId) -> UnixStream {
    let mut old = UnixStream::connect(&env.socket).unwrap();
    let hello = Request::Hello {
        client: "e2e-old-app".into(),
        version: PROTOCOL_VERSION,
        ui: true,
        capabilities: vec![CAP_ACTIVE_SIZE.into()],
    };
    old.write_all(
        &codec::encode(&Envelope {
            id: 1,
            request: hello,
        })
        .unwrap(),
    )
    .unwrap();
    let focus_old = Request::Focus {
        pane,
        focused: true,
    };
    old.write_all(
        &codec::encode(&Envelope {
            id: 2,
            request: focus_old,
        })
        .unwrap(),
    )
    .unwrap();
    old
}

#[test]
fn older_apps_and_phones_are_never_asked() {
    let env = clip_env("clip-old", "copy-paste");
    let _daemon = env.start();
    let (app, _) = env.connect();
    let pane = create(&app, &env.dir);
    drop(app);
    let mut old = old_app(&env, pane);
    // A phone, which says it can (its build has the capability) but is not a desktop UI.
    let stream = thurm_client::connect_daemon(&env.socket).unwrap();
    let (tx, phone_rx) = unbounded();
    let phone = Client::from_stream(
        stream,
        "e2e-ios",
        true,
        &[CAP_MOBILE],
        move |ev| {
            let _ = tx.send(ev);
        },
        || {},
    )
    .unwrap();
    focus(&phone, pane);
    std::thread::sleep(Duration::from_millis(200));
    let e = get(&tool(&env), pane, CLIP_TEXT)
        .join()
        .unwrap()
        .unwrap_err();
    assert!(e.contains("no Thurm app"), "{e}");
    // Nor are copies and clears, which go out as another event.
    for req in [
        Request::ClipboardSet {
            pane,
            text: "copied".into(),
        },
        Request::ClipboardClear { pane },
    ] {
        let e = ask(&tool(&env), req).join().unwrap().unwrap_err();
        assert!(e.contains("no Thurm app"), "{e}");
    }
    nothing_asked(&phone_rx);
    old.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    while let Ok(Some(frame)) = codec::read_frame(&mut old) {
        let msg: ServerMessage = codec::decode(&frame).unwrap();
        assert!(
            !matches!(
                msg,
                ServerMessage::Event(
                    Event::ClipboardQuery { .. }
                        | Event::ClipboardWrite { .. }
                        | Event::ClipboardStore { .. }
                        | Event::ClipboardSpoolReady { .. }
                )
            ),
            "{msg:?}"
        );
    }
}

/// A phone or an app from before clipboard tools looking at the pane after the desktop app did
/// leaves that app the one asked: neither of them could be.
#[test]
fn a_phone_or_older_app_looking_last_leaves_the_app_asked() {
    let env = clip_env("clip-not-last", "copy-paste");
    let _daemon = env.start();
    let (a, a_rx) = env.connect();
    let (b, b_rx) = env.connect();
    let pane = create(&a, &env.dir);
    focus(&a, pane);
    focus(&b, pane);
    let (tx, phone_rx) = unbounded();
    let phone = Client::from_stream(
        thurm_client::connect_daemon(&env.socket).unwrap(),
        "e2e-ios",
        true,
        &[CAP_MOBILE],
        move |ev| {
            let _ = tx.send(ev);
        },
        || {},
    )
    .unwrap();
    focus(&phone, pane);
    let _old = old_app(&env, pane);
    std::thread::sleep(Duration::from_millis(200));
    let paste = get(&tool(&env), pane, CLIP_TEXT);
    let Some((_, id, _)) = query(&b_rx) else {
        panic!("b is still the app that looked last: {:?}", paste.join());
    };
    answer(&b, id, Some(b"from b".to_vec())).unwrap();
    assert_eq!(paste.join().unwrap(), Ok(b"from b".to_vec()));
    no_query(&a_rx);
    nothing_asked(&phone_rx);
}

/// The clipboard tools stay first on PATH though the user's startup files put another `xclip`
/// in front of them: zsh reads `.zshrc` after the integration loads, fish its `config.fish`.
/// The daemon starts with a clean environment, so the shells read only the files written here.
#[test]
fn clipboard_tools_come_first_after_the_startup_files() {
    use std::os::unix::fs::PermissionsExt;
    let on_path = |name: &str| {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    };
    let mut shells: Vec<String> = ["zsh", "bash", "fish"]
        .into_iter()
        .filter_map(on_path)
        .map(|p| p.display().to_string())
        .collect();
    // On macOS with a newer Bash ahead of /bin/bash, also exercise bundled Bash 3.2's scalar
    // PROMPT_COMMAND path when /bin/bash is distinct from the first bash on PATH.
    let sys_bash = Path::new("/bin/bash");
    if sys_bash.is_file() {
        let sys_canon = std::fs::canonicalize(sys_bash).ok();
        let already = shells.iter().any(|s| {
            s == "/bin/bash" || std::fs::canonicalize(s).ok() == sys_canon
        });
        if !already {
            shells.push("/bin/bash".into());
        }
    }
    // zsh runs with GLOB_SUBST, SH_GLOB (with parens/pipe in the shim path), and default; each
    // shell also runs once with a startup file that sets a display.
    let cases: Vec<(&String, &str, bool)> = shells
        .iter()
        .flat_map(|sh| {
            let opts: &[&str] = if sh.ends_with("/zsh") {
                &["", "setopt globsubst\n", "setopt shglob\n"]
            } else {
                &[""]
            };
            opts.iter()
                .map(move |o| (sh, *o, false))
                .chain([(sh, "", true)])
        })
        .collect();
    let mut tested: Vec<String> = Vec::new();
    for (i, (shell, zsh_opts, display)) in cases.into_iter().enumerate() {
        let name = shell.rsplit('/').next().unwrap();
        let env = Env::new(&format!("clip-path-{name}-{i}"));
        let home = env.dir.join("home");
        // A glob/SH_GLOB character in the shims' path, and a directory its pattern would match:
        // the shims must be compared literally.
        let use_shglob = zsh_opts.contains("shglob");
        let shims_name = if use_shglob { "shims(1)|x" } else { "shims*x" };
        let shims_needle = if use_shglob { "(1)|x" } else { "s*x" };
        let shims = env.dir.join(shims_name);
        let lookalike = env.dir.join("shims1x");
        let real = home.join("real");
        for dir in [&shims, &lookalike, &real, &home.join(".config/fish")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for (dir, name) in [
            (&shims, "xclip"),
            (&real, "xclip"),
            (&lookalike, "lookalike-tool"),
        ] {
            let tool = dir.join(name);
            std::fs::write(&tool, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // The user's startup files put another xclip first, keep the look-alike directory and
        // an empty entry (the current directory), and name the shims twice side by side and
        // once more further down.
        let entries = format!(
            "{}::{}:{s}:{s}:$PATH:{s}",
            real.display(),
            lookalike.display(),
            s = shims.display()
        );
        let set_display = if display { "export DISPLAY=:9\n" } else { "" };
        let rc = format!("PS1='$ '\nexport PATH=\"{entries}\"\n{set_display}");
        std::fs::write(home.join(".zshrc"), format!("{zsh_opts}{rc}")).unwrap();
        std::fs::write(home.join(".bashrc"), &rc).unwrap();
        // The integration goes in through XDG_DATA_DIRS, which this machine's system-wide fish
        // setup may replace before fish reads it: then it is loaded here, as fish would have, so
        // the fish cases run everywhere fish is. Loaded already, it does nothing a second time.
        std::fs::write(
            home.join(".config/fish/config.fish"),
            format!(
                "source $THURM_SHELL_INTEGRATION/fish/vendor_conf.d/thurm.fish\n\
                 set -gx PATH {:?} . {:?} {s:?} {s:?} $PATH {s:?}\n{}function fish_prompt; echo -n '$ '; end\n",
                real.display().to_string(),
                lookalike.display().to_string(),
                if display { "set -gx DISPLAY :9\n" } else { "" },
                s = shims.display().to_string()
            ),
        )
        .unwrap();
        std::fs::write(
            env.dir.join("config/config.toml"),
            format!(
                "[terminal]\nshell = [{shell:?}]\n[terminal.env]\nTHURM_CLIP_SHIMS = {:?}\n",
                shims.display().to_string()
            ),
        )
        .unwrap();
        // As under a login shell that set up a NixOS or nix-darwin environment: their system
        // fish setup replaces XDG_DATA_DIRS, where the integration goes in, unless it is done.
        let done = Path::new("1");
        let _daemon = env.start_clean(&[
            ("HOME", &home),
            ("ZDOTDIR", &home),
            ("__NIX_DARWIN_SET_ENVIRONMENT_DONE", done),
            ("__NIXOS_SET_ENVIRONMENT_DONE", done),
        ]);
        let (c, _) = env.connect();
        let Response::PaneCreated { pane } = c
            .request(Request::CreatePane(CreatePane {
                cwd: Some(home.display().to_string()),
                size: PaneSize {
                    cols: 300,
                    rows: 24,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            }))
            .unwrap()
        else {
            panic!("no pane");
        };
        // Not waiting for a prompt: system-wide startup files may give it any look. A line
        // typed now waits for the shell, which runs it after its first prompt.
        if name == "fish" {
            assert!(
                fish_integration_loaded(&c, pane),
                "the integration did not load in fish"
            );
        }
        // With a display, the real xclip, and the shims off PATH.
        let first = if display { &real } else { &shims };
        let first = regex_escape(&first.join("xclip").display().to_string());
        send_until(&c, pane, b"command -v xclip\r", &format!("(?m)^{first}$"));
        let kept = regex_escape(&lookalike.join("lookalike-tool").display().to_string());
        send_until(
            &c,
            pane,
            b"command -v lookalike-tool\r",
            &format!("(?m)^{kept}$"),
        );
        // Once on PATH (none with a display): count exact shim directory matches.
        let count_cmd = format!(
            "sh -c 'echo SHIMS-$(echo \"$PATH\" | tr : \"\\n\" | grep -cF \"{shims_needle}\")'\r"
        );
        send_until(
            &c,
            pane,
            count_cmd.as_bytes(),
            if display {
                "(?m)^SHIMS-0$"
            } else {
                "(?m)^SHIMS-1$"
            },
        );
        // The empty entry (fish spells it `.`) is still there.
        send_until(
            &c,
            pane,
            b"sh -c 'case \":$PATH:\" in *::*|*:.:*) echo EMPTY-$((1))KEPT;; *) echo EMPTY-LOST;; esac'\r",
            "(?m)^EMPTY-1KEPT$",
        );
        // Preserve directories of `tr` and `grep` so probes keep working on minimal/Nix hosts.
        let probe_dirs = ["tr", "grep"]
            .into_iter()
            .filter_map(on_path)
            .filter_map(|p| p.parent().map(|d| d.display().to_string()))
            .collect::<Vec<_>>()
            .join(":");
        let base_dirs_sh = if probe_dirs.is_empty() {
            "/usr/bin:/bin".to_owned()
        } else {
            format!("/usr/bin:/bin:{probe_dirs}")
        };
        let base_dirs_fish = base_dirs_sh.replace(':', " ");
        // After a prompt hook or direnv/nix reload demotes/duplicates shims (or re-adds them
        // when a display is set), the next prompt puts them back first (or removes them when a
        // display is set).
        let reset_path = if name == "fish" {
            if display {
                format!(
                    "set -gx PATH {s:?} {:?} {s:?} {base_dirs_fish}; echo RESET-(echo DONE)\r",
                    real.display().to_string(),
                    s = shims.display().to_string()
                )
            } else {
                format!(
                    "set -gx PATH {:?} {s:?} {s:?} {base_dirs_fish}; echo RESET-(echo DONE)\r",
                    real.display().to_string(),
                    s = shims.display().to_string()
                )
            }
        } else if display {
            format!(
                "export PATH={s:?}:{:?}:{s:?}:{base_dirs_sh}; echo RESET-$((1))\r",
                real.display().to_string(),
                s = shims.display().to_string()
            )
        } else {
            format!(
                "export PATH={:?}:{s:?}:{s:?}:{base_dirs_sh}; echo RESET-$((1))\r",
                real.display().to_string(),
                s = shims.display().to_string()
            )
        };
        send_until(
            &c,
            pane,
            reset_path.as_bytes(),
            if name == "fish" {
                "(?m)^RESET-DONE$"
            } else {
                "(?m)^RESET-1$"
            },
        );
        send_until(
            &c,
            pane,
            b"sh -c 'echo AFTER:$(command -v xclip)'\r",
            &format!("(?m)^AFTER:{first}$"),
        );
        let after_count_cmd = format!(
            "sh -c 'echo AFTER-SHIMS-$(echo \"$PATH\" | tr : \"\\n\" | grep -cF \"{shims_needle}\")'\r"
        );
        send_until(
            &c,
            pane,
            after_count_cmd.as_bytes(),
            if display {
                "(?m)^AFTER-SHIMS-0$"
            } else {
                "(?m)^AFTER-SHIMS-1$"
            },
        );
        // Also simulate a prompt hook that drops shims (or re-adds them with a display) on every
        // prompt (matching direnv/mise); for Bash 5.1+ append after Thurm to test preexec repair.
        let hook_cmd = if name == "fish" {
            if display {
                format!(
                    "function __fake_direnv --on-event fish_prompt; set -gx PATH {s:?} {:?} {s:?} {base_dirs_fish}; end; echo HOOK-(echo OK)\r",
                    real.display().to_string(),
                    s = shims.display().to_string()
                )
            } else {
                format!(
                    "function __fake_direnv --on-event fish_prompt; set -gx PATH {:?} {base_dirs_fish}; end; echo HOOK-(echo OK)\r",
                    real.display().to_string()
                )
            }
        } else if name == "zsh" {
            if display {
                format!(
                    "_fake_direnv() {{ export PATH={s:?}:{:?}:{s:?}:{base_dirs_sh}; }}; precmd_functions=(_fake_direnv \"${{precmd_functions[@]}}\"); echo HOOK-$((1))\r",
                    real.display().to_string(),
                    s = shims.display().to_string()
                )
            } else {
                format!(
                    "_fake_direnv() {{ export PATH={:?}:{base_dirs_sh}; }}; precmd_functions=(_fake_direnv \"${{precmd_functions[@]}}\"); echo HOOK-$((1))\r",
                    real.display().to_string()
                )
            }
        } else if display {
            format!(
                "_fake_direnv() {{ export PATH={s:?}:{:?}:{s:?}:{base_dirs_sh}; }}; if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then PROMPT_COMMAND+=(_fake_direnv); else PROMPT_COMMAND=\"_fake_direnv;${{PROMPT_COMMAND}}\"; fi; echo HOOK-$((1))\r",
                real.display().to_string(),
                s = shims.display().to_string()
            )
        } else {
            format!(
                "_fake_direnv() {{ export PATH={:?}:{base_dirs_sh}; }}; if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then PROMPT_COMMAND+=(_fake_direnv); else PROMPT_COMMAND=\"_fake_direnv;${{PROMPT_COMMAND}}\"; fi; echo HOOK-$((1))\r",
                real.display().to_string()
            )
        };
        send_until(
            &c,
            pane,
            hook_cmd.as_bytes(),
            if name == "fish" {
                "(?m)^HOOK-OK$"
            } else {
                "(?m)^HOOK-1$"
            },
        );
        send_until(
            &c,
            pane,
            b"sh -c 'echo HOOK-AFTER:$(command -v xclip)'\r",
            &format!("(?m)^HOOK-AFTER:{first}$"),
        );
        let hook_count_cmd = format!(
            "sh -c 'echo HOOK-SHIMS-$(echo \"$PATH\" | tr : \"\\n\" | grep -cF \"{shims_needle}\")'\r"
        );
        send_until(
            &c,
            pane,
            hook_count_cmd.as_bytes(),
            if display {
                "(?m)^HOOK-SHIMS-0$"
            } else {
                "(?m)^HOOK-SHIMS-1$"
            },
        );
        tested.push(name.to_owned());
    }
    assert!(
        tested.iter().any(|s| s != "fish"),
        "no zsh or bash to test with: {shells:?}"
    );
    assert_eq!(
        tested.iter().filter(|s| *s == "fish").count(),
        if shells.iter().any(|s| s.ends_with("/fish")) {
            2
        } else {
            0
        },
        "each fish case ran"
    );
}

/// Whether Thurm's integration runs in the fish of `pane`.
fn fish_integration_loaded(c: &Client, pane: PaneId) -> bool {
    send_until(
        c,
        pane,
        b"set -q __thurm_fish_loaded; and echo THURM-(echo ON); or echo THURM-(echo OFF)\r",
        "(?m)^THURM-(ON|OFF)$",
    );
    capture(c, pane).lines().any(|l| l == "THURM-ON")
}

fn regex_escape(s: &str) -> String {
    s.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '/' || ch == '_' || ch == '-' {
                ch.to_string()
            } else {
                format!("\\{ch}")
            }
        })
        .collect()
}

#[test]
fn write_temp_file_runs_on_request_pool_without_blocking_ping() {
    let env = clip_env("clip-temp-pool", "copy-paste");
    let _daemon = env.start();
    let (c, _rx) = env.connect();
    let payload = vec![0x89u8; 2 * 1024 * 1024];
    let c2 = c.clone();
    let write_handle = std::thread::spawn(move || {
        c2.request(Request::WriteTempFile {
            name: "shot.png".into(),
            data: payload,
        })
    });
    for _ in 0..5 {
        assert!(matches!(c.request(Request::Ping), Ok(Response::Ok)));
    }
    let resp = write_handle.join().unwrap().unwrap();
    let Response::Text(path) = resp else {
        panic!("expected Response::Text, got {resp:?}");
    };
    assert_eq!(std::fs::read(&path).unwrap().len(), 2 * 1024 * 1024);
}

#[test]
fn clipboard_store_is_suppressed_for_mobile_clients() {
    let env = clip_env("clip-no-mobile-store", "copy-paste");
    let _daemon = env.start();
    let (desktop, desktop_rx) = env.connect();
    let (m_tx, mobile_rx) = unbounded();
    let mobile = Client::from_stream(
        thurm_client::connect_daemon(&env.socket).unwrap(),
        "e2e-ios",
        true,
        &[CAP_MOBILE],
        move |ev| {
            let _ = m_tx.send(ev);
        },
        || {},
    )
    .unwrap();

    let pane = create(&desktop, &env.dir);
    focus(&desktop, pane);
    send_until(
        &desktop,
        pane,
        b"printf '\\033]52;c;aGVsbG8=\\007DONE\\n'\r",
        "DONE",
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_desktop = false;
    while Instant::now() < deadline {
        if let Ok(ev) = desktop_rx.recv_timeout(Duration::from_millis(100))
            && matches!(
                ev,
                Event::ClipboardSpoolReady {
                    pane: p,
                    id: 0,
                    bytes: 5,
                    inline: Some(ref text),
                } if p == pane && text == "hello"
            )
        {
            got_desktop = true;
            break;
        }
    }
    assert!(got_desktop, "desktop UI should receive ClipboardSpoolReady");

    while let Ok(ev) = mobile_rx.recv_timeout(Duration::from_millis(250)) {
        assert!(
            !matches!(
                ev,
                Event::ClipboardStore { .. } | Event::ClipboardSpoolReady { .. }
            ),
            "mobile client must not receive clipboard store/spool: {ev:?}"
        );
    }
    drop(mobile);
}

#[test]
fn clipboard_request_routes_to_clipboard_ui_and_reply_enforces_guards() {
    let env = clip_env("clip-osc52-read", "copy-paste");
    let _daemon = env.start();
    let (a, a_rx) = env.connect();
    let (b, b_rx) = env.connect();
    let (m_tx, mobile_rx) = unbounded();
    let mobile = Client::from_stream(
        thurm_client::connect_daemon(&env.socket).unwrap(),
        "e2e-ios",
        true,
        &[CAP_MOBILE],
        move |ev| {
            let _ = m_tx.send(ev);
        },
        || {},
    )
    .unwrap();

    let pane = create(&a, &env.dir);
    focus(&a, pane);
    focus(&b, pane);
    focus(&mobile, pane);

    // Emit an OSC 52 read query from the shell.
    a.request(Request::Input {
        pane,
        data: b"printf '\\033]52;c;?\\007'\r".to_vec(),
    })
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_b = false;
    while Instant::now() < deadline {
        if let Ok(ev) = b_rx.recv_timeout(Duration::from_millis(100))
            && matches!(ev, Event::ClipboardRequest { pane: p } if p == pane)
        {
            got_b = true;
            break;
        }
    }
    assert!(got_b, "b (last focused desktop UI) must receive ClipboardRequest");

    while let Ok(ev) = a_rx.recv_timeout(Duration::from_millis(200)) {
        assert!(
            !matches!(ev, Event::ClipboardRequest { .. }),
            "non-target UI a must not receive ClipboardRequest: {ev:?}"
        );
    }
    while let Ok(ev) = mobile_rx.recv_timeout(Duration::from_millis(200)) {
        assert!(
            !matches!(ev, Event::ClipboardRequest { .. }),
            "mobile client must not receive ClipboardRequest: {ev:?}"
        );
    }

    // Wrong UI cannot reply.
    assert!(
        a.request(Request::ClipboardReply {
            pane,
            text: "wrong".into(),
        })
        .is_err()
    );
    // Mobile cannot reply.
    assert!(
        mobile
            .request(Request::ClipboardReply {
                pane,
                text: "mobile".into(),
            })
            .is_err()
    );
    // Oversized reply (> CLIP_MAX) is rejected without consuming the pending read or replying.
    assert!(
        b.request(Request::ClipboardReply {
            pane,
            text: "x".repeat(thurm_proto::CLIP_MAX + 1),
        })
        .is_err()
    );
    // Valid reply from target UI b succeeds once.
    b.request(Request::ClipboardReply {
        pane,
        text: "from-b".into(),
    })
    .unwrap();
    // Single-reply guard: second reply from b is rejected.
    assert!(
        b.request(Request::ClipboardReply {
            pane,
            text: "second".into(),
        })
        .is_err()
    );
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[b2 & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

fn emit_osc52_via_file(client: &Client, env: &Env, pane: PaneId, name: &str, text: &str, marker: &str) {
    let path = env.dir.join(name);
    let b64 = encode_base64(text.as_bytes());
    std::fs::write(&path, format!("\x1b]52;c;{b64}\x07")).unwrap();
    let cmd = format!("set +m; cat '{}'; printf '{marker}\\n'\r", path.display());
    send_until(client, pane, cmd.as_bytes(), marker);
}

fn legacy_ui_raw(env: &Env, name: &str) -> UnixStream {
    let mut stream = UnixStream::connect(&env.socket).unwrap();
    let hello = Request::Hello {
        client: name.into(),
        version: PROTOCOL_VERSION,
        ui: true,
        capabilities: vec![CAP_ACTIVE_SIZE.into(), CAP_CLIP_QUERY.into()],
    };
    stream
        .write_all(
            &codec::encode(&Envelope {
                id: 1,
                request: hello,
            })
            .unwrap(),
        )
        .unwrap();
    let frame = codec::read_frame(&mut stream).unwrap().unwrap();
    let msg: ServerMessage = codec::decode(&frame).unwrap();
    assert!(matches!(
        msg,
        ServerMessage::Response {
            id: 1,
            result: Ok(Response::Hello { .. })
        }
    ));
    stream
}

fn next_raw_clipboard_store(stream: &mut UnixStream) -> Option<(PaneId, String)> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let Ok(Some(frame)) = codec::read_frame(stream) else {
            break;
        };
        if let ServerMessage::Event(ev) = codec::decode(&frame).unwrap() {
            match ev {
                Event::ClipboardStore { pane, text } => return Some((pane, text)),
                Event::ClipboardSpoolReady { .. } => {
                    panic!("legacy UI without CAP_CLIP_SPOOL must not receive ClipboardSpoolReady")
                }
                _ => {}
            }
        }
    }
    None
}

#[test]
fn clipboard_spool_streams_large_payloads_and_splits_legacy_mobile_and_non_ui() {
    let env = clip_env("clip-spool-mixed", "copy-paste");
    let _daemon = env.start();

    let (spool_ui, spool_rx) = env.connect();
    let mut legacy_ui = legacy_ui_raw(&env, "e2e-legacy");

    let (mobile_tx, mobile_rx) = unbounded();
    let mobile = Client::from_stream(
        thurm_client::connect_daemon(&env.socket).unwrap(),
        "e2e-ios",
        true,
        &[CAP_MOBILE],
        move |ev| {
            let _ = mobile_tx.send(ev);
        },
        || {},
    )
    .unwrap();

    let (non_ui_tx, non_ui_rx) = unbounded();
    let non_ui = Client::from_stream(
        thurm_client::connect_daemon(&env.socket).unwrap(),
        "e2e-cli",
        false,
        &[thurm_proto::CAP_CLIP_SPOOL],
        move |ev| {
            let _ = non_ui_tx.send(ev);
        },
        || {},
    )
    .unwrap();

    let pane = create(&spool_ui, &env.dir);

    // 1. Inline copy (<= CLIP_SPOOL_INLINE_MAX).
    let inline_text = "x".repeat(thurm_proto::CLIP_SPOOL_INLINE_MAX);
    emit_osc52_via_file(&spool_ui, &env, pane, "inline.osc52", &inline_text, "INLINE_DONE");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_spool_inline = false;
    while Instant::now() < deadline {
        if let Ok(Event::ClipboardSpoolReady {
            pane: p,
            id,
            bytes,
            inline,
        }) = spool_rx.recv_timeout(Duration::from_millis(100))
            && p == pane
        {
            assert_eq!(id, 0);
            assert_eq!(bytes, inline_text.len() as u64);
            assert_eq!(inline.as_deref(), Some(inline_text.as_str()));
            got_spool_inline = true;
            break;
        }
    }
    assert!(got_spool_inline);

    let (lp, lt) = next_raw_clipboard_store(&mut legacy_ui).expect("legacy inline ClipboardStore");
    assert_eq!(lp, pane);
    assert_eq!(lt, inline_text);

    // 2. Spooled copy (> CLIP_SPOOL_INLINE_MAX) with multi-byte UTF-8 across chunk boundaries.
    let large_text = "ab🚀cd".repeat(16 * 1024); // 131_072 bytes > 49_152
    emit_osc52_via_file(&spool_ui, &env, pane, "large.osc52", &large_text, "LARGE_DONE");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut blob_id = None;
    while Instant::now() < deadline {
        if let Ok(Event::ClipboardSpoolReady {
            pane: p,
            id,
            bytes,
            inline,
        }) = spool_rx.recv_timeout(Duration::from_millis(100))
            && p == pane
        {
            assert!(id > 0);
            assert_eq!(bytes, large_text.len() as u64);
            assert!(inline.is_none());
            blob_id = Some(id);
            break;
        }
    }
    let blob_id = blob_id.expect("expected spooled ClipboardSpoolReady");

    // Legacy still gets ClipboardStore; mobile and non-UI get neither.
    let (lp, lt) = next_raw_clipboard_store(&mut legacy_ui).expect("legacy large ClipboardStore");
    assert_eq!(lp, pane);
    assert_eq!(lt, large_text);

    for rx in [&mobile_rx, &non_ui_rx] {
        while let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
            assert!(
                !matches!(
                    ev,
                    Event::ClipboardStore { .. } | Event::ClipboardSpoolReady { .. }
                ),
                "unexpected clipboard event: {ev:?}"
            );
        }
    }

    // Reassemble multi-chunk blob from desktop UI (splitting mid-UTF-8).
    let mut assembled = Vec::new();
    let mut offset = 0u64;
    loop {
        match spool_ui
            .request(Request::ClipboardReadChunk {
                pane,
                id: blob_id,
                offset,
                max_bytes: 17_001,
            })
            .unwrap()
        {
            Response::ClipboardChunk { data, eof } => {
                offset += data.len() as u64;
                assembled.extend_from_slice(&data);
                if eof {
                    break;
                }
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }
    assert_eq!(String::from_utf8(assembled).unwrap(), large_text);

    // Reject ClipboardReadChunk from non-UI, mobile, and ext::method::REQUEST.
    assert!(
        non_ui
            .request(Request::ClipboardReadChunk {
                pane,
                id: blob_id,
                offset: 0,
                max_bytes: 0,
            })
            .is_err()
    );
    assert!(
        mobile
            .request(Request::ClipboardReadChunk {
                pane,
                id: blob_id,
                offset: 0,
                max_bytes: 0,
            })
            .is_err()
    );
    let ext_err = spool_ui
        .request(Request::Ext {
            method: ext::method::REQUEST.into(),
            params: serde_json::json!({
                "request": Request::ClipboardReadChunk {
                    pane,
                    id: blob_id,
                    offset: 0,
                    max_bytes: 0,
                }
            })
            .to_string(),
        })
        .unwrap_err()
        .to_string();
    assert!(ext_err.contains("not through `request`"), "{ext_err}");

    // ClosePane clears spool immediately.
    spool_ui.request(Request::ClosePane { pane }).unwrap();
    assert!(
        spool_ui
            .request(Request::ClipboardReadChunk {
                pane,
                id: blob_id,
                offset: 0,
                max_bytes: 0,
            })
            .is_err()
    );

    // Tool RPCs still use Event::ClipboardWrite unchanged.
    let pane2 = create(&spool_ui, &env.dir);
    focus(&spool_ui, pane2);
    let copied = ask(
        &tool(&env),
        Request::ClipboardSet {
            pane: pane2,
            text: "tool-copy".into(),
        },
    );
    let (wpane, wid, wtext) = write_of(&spool_rx).expect("expected ClipboardWrite");
    assert_eq!(wpane, pane2);
    assert_eq!(wtext.as_deref(), Some("tool-copy"));
    answer(&spool_ui, wid, Some(Vec::new())).unwrap();
    assert!(copied.join().unwrap().is_ok());

    drop(legacy_ui);
    drop(mobile);
    drop(non_ui);
}

#[test]
fn copy_on_select_mouse_uses_spool_for_cap_clients_and_store_for_legacy() {
    let env = Env::new("clip-spool-mouse");
    std::fs::write(
        env.dir.join("config/config.toml"),
        "[terminal]\nshell = [\"/bin/sh\"]\ncopy_on_select = true\n",
    )
    .unwrap();
    let _daemon = env.start();

    let (spool_ui, spool_rx) = env.connect();
    let mut legacy_ui = legacy_ui_raw(&env, "e2e-legacy-mouse");

    let pane = create(&spool_ui, &env.dir);
    send_until(&spool_ui, pane, b"printf 'selectme\\n'\r", "selectme");
    let text = capture(&spool_ui, pane);
    let row = text
        .lines()
        .position(|l| l.contains("selectme"))
        .expect("row with selectme") as u16;
    let col = text
        .lines()
        .nth(row as usize)
        .unwrap()
        .find("selectme")
        .unwrap() as u16;

    let mouse_events = [
        MouseEvent {
            kind: MouseKind::Press,
            button: MouseButton::Left,
            mods: 0,
            clicks: 1,
            col,
            row,
            right_half: false,
            x: 0,
            y: 0,
        },
        MouseEvent {
            kind: MouseKind::Move,
            button: MouseButton::Left,
            mods: 0,
            clicks: 1,
            col: col + 7,
            row,
            right_half: true,
            x: 0,
            y: 0,
        },
        MouseEvent {
            kind: MouseKind::Release,
            button: MouseButton::Left,
            mods: 0,
            clicks: 1,
            col: col + 7,
            row,
            right_half: true,
            x: 0,
            y: 0,
        },
    ];

    for ev in mouse_events {
        spool_ui.request(Request::Mouse { pane, event: ev }).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_spool = false;
    while Instant::now() < deadline {
        if let Ok(Event::ClipboardSpoolReady {
            pane: p,
            id: 0,
            inline: Some(ref s),
            ..
        }) = spool_rx.recv_timeout(Duration::from_millis(100))
            && p == pane
            && s == "selectme"
        {
            got_spool = true;
            break;
        }
    }
    assert!(got_spool);

    for (idx, ev) in mouse_events.into_iter().enumerate() {
        legacy_ui
            .write_all(
                &codec::encode(&Envelope {
                    id: 10 + idx as u64,
                    request: Request::Mouse { pane, event: ev },
                })
                .unwrap(),
            )
            .unwrap();
    }
    let (lp, lt) = next_raw_clipboard_store(&mut legacy_ui).expect("legacy copy_on_select ClipboardStore");
    assert_eq!(lp, pane);
    assert_eq!(lt, "selectme");
}

#[test]
fn clipboard_spool_falls_back_to_clipboard_store_when_global_cap_exhausted() {
    let env = Env::new("clip-spool-fallback");
    std::fs::write(
        env.dir.join("config/config.toml"),
        "[terminal]\nshell = [\"/bin/sh\"]\nosc52 = \"copy-paste\"\ncopy_on_select = true\n",
    )
    .unwrap();
    let _daemon = env.start_with(&[("THURM_CLIP_SPOOL_GLOBAL_BYTES", Path::new("60000"))]);

    let (spool_ui, spool_rx) = env.connect();
    let pane1 = create(&spool_ui, &env.dir);

    // 1. First 55_000-byte copy fits inside the 60_000-byte global spool budget.
    let payload1 = "a".repeat(55_000);
    emit_osc52_via_file(&spool_ui, &env, pane1, "p1.osc52", &payload1, "P1_DONE");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_spool = false;
    while Instant::now() < deadline {
        if let Ok(Event::ClipboardSpoolReady {
            pane: p,
            id,
            bytes,
            inline,
        }) = spool_rx.recv_timeout(Duration::from_millis(100))
            && p == pane1
        {
            assert!(id > 0);
            assert_eq!(bytes, payload1.len() as u64);
            assert!(inline.is_none());
            got_spool = true;
            break;
        }
    }
    assert!(got_spool, "expected first copy to spool");

    // 2. Second pane's 55_000-byte OSC 52 copy exceeds global cap: must fall back to ClipboardStore.
    let pane2 = create(&spool_ui, &env.dir);
    let payload2 = "b".repeat(55_000);
    emit_osc52_via_file(&spool_ui, &env, pane2, "p2.osc52", &payload2, "P2_DONE");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_osc52_fallback = false;
    while Instant::now() < deadline {
        match spool_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::ClipboardStore { pane: p, text }) if p == pane2 => {
                assert_eq!(text, payload2);
                got_osc52_fallback = true;
                break;
            }
            Ok(Event::ClipboardSpoolReady { pane: p, .. }) if p == pane2 => {
                panic!("pane2 copy must not spool while global cap is exhausted");
            }
            _ => {}
        }
    }
    assert!(
        got_osc52_fallback,
        "expected OSC 52 copy to fall back to ClipboardStore"
    );

    // 3. copy_on_select Mouse sibling also falls back to ClipboardStore when global cap is full.
    let r = spool_ui
        .request(Request::CreatePane(CreatePane {
            cwd: Some(env.dir.display().to_string()),
            size: PaneSize {
                cols: 1000,
                rows: 65,
                cell_width: 8,
                cell_height: 16,
            },
            ..Default::default()
        }))
        .unwrap();
    let Response::PaneCreated { pane: pane3 } = r else {
        panic!("{r:?}")
    };
    wait_match(&spool_ui, pane3, r"\$");
    send_until(
        &spool_ui,
        pane3,
        b"set +m; i=0; while [ $i -lt 55 ]; do printf '%01000d\\n' 0 | tr 0 m; i=$((i+1)); done; printf 'SEL_%s\\n' READY\r",
        "SEL_READY",
    );
    let screen = capture(&spool_ui, pane3);
    let first_row = screen
        .lines()
        .position(|l| l.starts_with(&"m".repeat(1000)))
        .expect("row of 1000 m's") as u16;
    let last_row = first_row + 54;
    assert!(last_row < 65, "rows overflowed screen: first={first_row}");
    for ev in [
        MouseEvent {
            kind: MouseKind::Press,
            button: MouseButton::Left,
            mods: 0,
            clicks: 1,
            col: 0,
            row: first_row,
            right_half: false,
            x: 0,
            y: 0,
        },
        MouseEvent {
            kind: MouseKind::Move,
            button: MouseButton::Left,
            mods: 0,
            clicks: 1,
            col: 999,
            row: last_row,
            right_half: true,
            x: 0,
            y: 0,
        },
        MouseEvent {
            kind: MouseKind::Release,
            button: MouseButton::Left,
            mods: 0,
            clicks: 1,
            col: 999,
            row: last_row,
            right_half: true,
            x: 0,
            y: 0,
        },
    ] {
        spool_ui.request(Request::Mouse { pane: pane3, event: ev }).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_mouse_fallback = false;
    while Instant::now() < deadline {
        match spool_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::ClipboardStore { pane: p, text }) if p == pane3 => {
                assert!(
                    text.len() > thurm_proto::CLIP_SPOOL_INLINE_MAX,
                    "expected oversized selection, got {} bytes",
                    text.len()
                );
                got_mouse_fallback = true;
                break;
            }
            Ok(Event::ClipboardSpoolReady { pane: p, .. }) if p == pane3 => {
                panic!("pane3 mouse selection must not spool while global cap is exhausted");
            }
            _ => {}
        }
    }
    assert!(
        got_mouse_fallback,
        "expected copy_on_select to fall back to ClipboardStore"
    );
}

#[test]
fn legacy_desktop_ui_without_clip_caps_receives_clipboard_store() {
    let env = clip_env("clip-legacy-store", "copy-paste");
    let _daemon = env.start();

    let (spool_ui, _spool_rx) = env.connect();
    // Legacy desktop UI client advertising zero clipboard capabilities.
    let mut legacy_stream = UnixStream::connect(&env.socket).unwrap();
    legacy_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    legacy_stream
        .write_all(
            &codec::encode(&Envelope {
                id: 1,
                request: Request::Hello {
                    client: "e2e-legacy-no-caps".into(),
                    version: PROTOCOL_VERSION,
                    ui: true,
                    capabilities: Vec::new(),
                },
            })
            .unwrap(),
        )
        .unwrap();
    let frame = codec::read_frame(&mut legacy_stream).unwrap().unwrap();
    assert!(matches!(
        codec::decode(&frame).unwrap(),
        ServerMessage::Response {
            id: 1,
            result: Ok(Response::Hello { .. })
        }
    ));

    let pane = create(&spool_ui, &env.dir);
    emit_osc52_via_file(&spool_ui, &env, pane, "legacy.osc52", "legacy-ok", "LEGACY_DONE");
    let (lp, lt) = next_raw_clipboard_store(&mut legacy_stream).expect("legacy ClipboardStore");
    assert_eq!(lp, pane);
    assert_eq!(lt, "legacy-ok");
}

#[test]
fn opt_in_mobile_receives_inline_spooled_mouse_and_raw_clipboard_without_ui_flag() {
    let env = Env::new("clip-mobile-opt-in-copy");
    std::fs::write(
        env.dir.join("config/config.toml"),
        "[terminal]\nshell = [\"/bin/sh\"]\nosc52 = \"copy-paste\"\ncopy_on_select = true\n",
    )
    .unwrap();
    let _daemon = env.start();

    let (desktop, _desktop_rx) = env.connect();
    let (opt_tx, opt_rx) = unbounded();
    let opt_mobile = Client::from_stream(
        thurm_client::connect_daemon(&env.socket).unwrap(),
        "e2e-ios-opt-in",
        false,
        &[CAP_MOBILE, CAP_MOBILE_CLIPBOARD],
        move |ev| {
            let _ = opt_tx.send(ev);
        },
        || {},
    )
    .unwrap();
    assert!(opt_mobile.has_capability(CAP_MOBILE_CLIPBOARD));

    let (leg_tx, leg_rx) = unbounded();
    let legacy_mobile = Client::from_stream(
        thurm_client::connect_daemon(&env.socket).unwrap(),
        "e2e-ios-legacy",
        false,
        &[CAP_MOBILE],
        move |ev| {
            let _ = leg_tx.send(ev);
        },
        || {},
    )
    .unwrap();

    // Raw opt-in mobile without CAP_CLIP_SPOOL receives ClipboardStore.
    let mut raw_mobile = UnixStream::connect(&env.socket).unwrap();
    raw_mobile
        .write_all(
            &codec::encode(&Envelope {
                id: 1,
                request: Request::Hello {
                    client: "e2e-ios-raw-opt-in".into(),
                    version: PROTOCOL_VERSION,
                    ui: false,
                    capabilities: vec![
                        CAP_ACTIVE_SIZE.into(),
                        CAP_MOBILE.into(),
                        CAP_MOBILE_CLIPBOARD.into(),
                        CAP_CLIP_QUERY.into(),
                    ],
                },
            })
            .unwrap(),
        )
        .unwrap();
    let frame = codec::read_frame(&mut raw_mobile).unwrap().unwrap();
    assert!(matches!(
        codec::decode(&frame).unwrap(),
        ServerMessage::Response {
            id: 1,
            result: Ok(Response::Hello { .. })
        }
    ));

    let pane = create(&desktop, &env.dir);

    // 1. Inline OSC 52 copy.
    let inline_text = "mobile-inline-hello";
    emit_osc52_via_file(
        &desktop,
        &env,
        pane,
        "mob-inline.osc52",
        inline_text,
        "MOB_INLINE_DONE",
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_inline = false;
    while Instant::now() < deadline {
        if let Ok(Event::ClipboardSpoolReady {
            pane: p,
            id: 0,
            bytes,
            inline: Some(ref s),
        }) = opt_rx.recv_timeout(Duration::from_millis(100))
            && p == pane
            && s == inline_text
        {
            assert_eq!(bytes, inline_text.len() as u64);
            got_inline = true;
            break;
        }
    }
    assert!(got_inline, "opt-in mobile must receive inline ClipboardSpoolReady");
    let (rp, rt) = next_raw_clipboard_store(&mut raw_mobile).expect("raw mobile ClipboardStore");
    assert_eq!((rp, rt.as_str()), (pane, inline_text));

    // 2. Spooled OSC 52 copy (> CLIP_SPOOL_INLINE_MAX) + ClipboardReadChunk.
    let large_text = "mn🚀pq".repeat(16 * 1024);
    emit_osc52_via_file(
        &desktop,
        &env,
        pane,
        "mob-large.osc52",
        &large_text,
        "MOB_LARGE_DONE",
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut blob_id = None;
    while Instant::now() < deadline {
        if let Ok(Event::ClipboardSpoolReady {
            pane: p,
            id,
            bytes,
            inline,
        }) = opt_rx.recv_timeout(Duration::from_millis(100))
            && p == pane
            && id > 0
        {
            assert_eq!(bytes, large_text.len() as u64);
            assert!(inline.is_none());
            blob_id = Some(id);
            break;
        }
    }
    let blob_id = blob_id.expect("opt-in mobile must receive spooled ClipboardSpoolReady");
    let (rp, rt) =
        next_raw_clipboard_store(&mut raw_mobile).expect("raw mobile large ClipboardStore");
    assert_eq!((rp, rt.as_str()), (pane, large_text.as_str()));

    let mut assembled = Vec::new();
    let mut offset = 0u64;
    loop {
        match opt_mobile
            .request(Request::ClipboardReadChunk {
                pane,
                id: blob_id,
                offset,
                max_bytes: 17_001,
            })
            .unwrap()
        {
            Response::ClipboardChunk { data, eof } => {
                offset += data.len() as u64;
                assembled.extend_from_slice(&data);
                if eof {
                    break;
                }
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }
    assert_eq!(String::from_utf8(assembled).unwrap(), large_text);

    // Legacy mobile without CAP_MOBILE_CLIPBOARD cannot read chunks.
    assert!(
        legacy_mobile
            .request(Request::ClipboardReadChunk {
                pane,
                id: blob_id,
                offset: 0,
                max_bytes: 0,
            })
            .is_err()
    );

    // 3. copy_on_select via Request::Mouse from opt-in mobile delivers ClipboardSpoolReady.
    send_until(&desktop, pane, b"printf 'mobselect\\n'\r", "mobselect");
    let screen = capture(&desktop, pane);
    let row = screen
        .lines()
        .position(|l| l.contains("mobselect"))
        .expect("row with mobselect") as u16;
    let col = screen
        .lines()
        .nth(row as usize)
        .unwrap()
        .find("mobselect")
        .unwrap() as u16;
    for ev in [
        MouseEvent {
            kind: MouseKind::Press,
            button: MouseButton::Left,
            mods: 0,
            clicks: 1,
            col,
            row,
            right_half: false,
            x: 0,
            y: 0,
        },
        MouseEvent {
            kind: MouseKind::Move,
            button: MouseButton::Left,
            mods: 0,
            clicks: 1,
            col: col + 8,
            row,
            right_half: true,
            x: 0,
            y: 0,
        },
        MouseEvent {
            kind: MouseKind::Release,
            button: MouseButton::Left,
            mods: 0,
            clicks: 1,
            col: col + 8,
            row,
            right_half: true,
            x: 0,
            y: 0,
        },
    ] {
        opt_mobile
            .request(Request::Mouse { pane, event: ev })
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_mouse = false;
    while Instant::now() < deadline {
        if let Ok(Event::ClipboardSpoolReady {
            pane: p,
            id: 0,
            inline: Some(ref s),
            ..
        }) = opt_rx.recv_timeout(Duration::from_millis(100))
            && p == pane
            && s == "mobselect"
        {
            got_mouse = true;
            break;
        }
    }
    assert!(got_mouse, "opt-in mobile copy_on_select must deliver ClipboardSpoolReady");

    // Legacy mobile never received any clipboard copy events.
    while let Ok(ev) = leg_rx.recv_timeout(Duration::from_millis(200)) {
        assert!(
            !matches!(
                ev,
                Event::ClipboardStore { .. } | Event::ClipboardSpoolReady { .. }
            ),
            "legacy mobile must not receive clipboard events: {ev:?}"
        );
    }

    // 4. Opt-in mobile still cannot invoke local clipboard tool RPCs.
    for req in [
        Request::ClipboardGet {
            pane,
            mime: CLIP_TEXT.into(),
        },
        Request::ClipboardSet {
            pane,
            text: "x".into(),
        },
        Request::ClipboardClear { pane },
    ] {
        let e = opt_mobile.request(req).unwrap_err().to_string();
        assert!(e.contains("programs on this machine"), "{e}");
    }
}

#[test]
fn opt_in_mobile_receives_clipboard_request_and_desktop_regains_priority() {
    let env = clip_env("clip-mobile-osc52-read", "copy-paste");
    let _daemon = env.start();

    let (opt_tx, opt_rx) = unbounded();
    let opt_mobile = Client::from_stream(
        thurm_client::connect_daemon(&env.socket).unwrap(),
        "e2e-ios-opt-in",
        false,
        &[CAP_MOBILE, CAP_MOBILE_CLIPBOARD],
        move |ev| {
            let _ = opt_tx.send(ev);
        },
        || {},
    )
    .unwrap();

    // Opt-in mobile with ui=false still does not count as an open desktop window.
    let err = opt_mobile.request(Request::CheckUi).unwrap_err().to_string();
    assert!(err.contains("no Thurm window is open"), "{err}");

    let (desktop, desktop_rx) = env.connect();
    let pane = create(&desktop, &env.dir);

    // 1. Mobile focuses pane last -> ClipboardRequest routes to mobile, reply succeeds.
    focus(&desktop, pane);
    focus(&opt_mobile, pane);
    desktop
        .request(Request::Input {
            pane,
            data: b"printf '\\033]52;c;?\\007'\r".to_vec(),
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_mobile_req = false;
    while Instant::now() < deadline {
        if let Ok(ev) = opt_rx.recv_timeout(Duration::from_millis(100))
            && matches!(ev, Event::ClipboardRequest { pane: p } if p == pane)
        {
            got_mobile_req = true;
            break;
        }
    }
    assert!(got_mobile_req, "opt-in mobile focused last must receive ClipboardRequest");
    while let Ok(ev) = desktop_rx.recv_timeout(Duration::from_millis(150)) {
        assert!(
            !matches!(ev, Event::ClipboardRequest { .. }),
            "desktop must not receive ClipboardRequest while mobile focused last: {ev:?}"
        );
    }
    assert!(
        desktop
            .request(Request::ClipboardReply {
                pane,
                text: "wrong".into(),
            })
            .is_err()
    );
    opt_mobile
        .request(Request::ClipboardReply {
            pane,
            text: "from-mobile".into(),
        })
        .unwrap();

    // 2. Desktop focuses pane last -> desktop regains priority.
    focus(&desktop, pane);
    send_until(
        &desktop,
        pane,
        b"\x03\nprintf '\\033]52;c;?\\007ASK2\\n'\r",
        "ASK2",
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_desktop_req = false;
    while Instant::now() < deadline {
        if let Ok(ev) = desktop_rx.recv_timeout(Duration::from_millis(100))
            && matches!(ev, Event::ClipboardRequest { pane: p } if p == pane)
        {
            got_desktop_req = true;
            break;
        }
    }
    assert!(got_desktop_req, "desktop refocused last must regain ClipboardRequest");
    while let Ok(ev) = opt_rx.recv_timeout(Duration::from_millis(150)) {
        assert!(
            !matches!(ev, Event::ClipboardRequest { .. }),
            "mobile must not receive ClipboardRequest after desktop refocused: {ev:?}"
        );
    }
    assert!(
        opt_mobile
            .request(Request::ClipboardReply {
                pane,
                text: "wrong-mobile".into(),
            })
            .is_err()
    );
    desktop
        .request(Request::ClipboardReply {
            pane,
            text: "from-desktop".into(),
        })
        .unwrap();
}

#[test]
fn opt_in_mobile_answers_clipboard_query_and_write_when_focused_last() {
    let env = clip_env("clip-mobile-query-write", "copy-paste");
    let _daemon = env.start();

    let (desktop, desktop_rx) = env.connect();
    let (opt_tx, opt_rx) = unbounded();
    let opt_mobile = Client::from_stream(
        thurm_client::connect_daemon(&env.socket).unwrap(),
        "e2e-ios-opt-in",
        false,
        &[CAP_MOBILE, CAP_MOBILE_CLIPBOARD],
        move |ev| {
            let _ = opt_tx.send(ev);
        },
        || {},
    )
    .unwrap();
    let (leg_tx, leg_rx) = unbounded();
    let legacy_mobile = Client::from_stream(
        thurm_client::connect_daemon(&env.socket).unwrap(),
        "e2e-ios-legacy",
        false,
        &[CAP_MOBILE],
        move |ev| {
            let _ = leg_tx.send(ev);
        },
        || {},
    )
    .unwrap();

    let pane = create(&desktop, &env.dir);
    focus(&desktop, pane);
    focus(&opt_mobile, pane);
    // Legacy mobile focusing after opt-in mobile must not steal clipboard focus.
    focus(&legacy_mobile, pane);

    let tool_c = tool(&env);
    let paste = get(&tool_c, pane, CLIP_TEXT);
    let (qp, qid, qmime) = query(&opt_rx).expect("opt-in mobile receives ClipboardQuery");
    assert_eq!((qp, qmime.as_str()), (pane, CLIP_TEXT));
    no_query(&desktop_rx);
    answer(&opt_mobile, qid, Some(b"mobile-paste".to_vec())).unwrap();
    assert_eq!(paste.join().unwrap(), Ok(b"mobile-paste".to_vec()));

    let copied = ask(
        &tool_c,
        Request::ClipboardSet {
            pane,
            text: "to-mobile".into(),
        },
    );
    let (wp, wid, wtext) = write_of(&opt_rx).expect("opt-in mobile receives ClipboardWrite");
    assert_eq!(wp, pane);
    assert_eq!(wtext.as_deref(), Some("to-mobile"));
    answer(&opt_mobile, wid, Some(Vec::new())).unwrap();
    assert!(copied.join().unwrap().is_ok());

    nothing_asked(&leg_rx);
}

#[test]
fn untrusted_local_mobile_is_denied_clipboard_when_trust_env_is_off() {
    let env = clip_env("clip-mobile-untrusted-env0", "copy-paste");
    let _daemon = env.start_with(&[("THURM_TRUST_UI_CLIENTS", Path::new("0"))]);

    let (desktop, desktop_rx) = env.connect();
    let (mob_tx, mob_rx) = unbounded();
    let untrusted_mobile = Client::from_stream(
        thurm_client::connect_daemon(&env.socket).unwrap(),
        "e2e-local-spoofer",
        false,
        &[CAP_MOBILE, CAP_MOBILE_CLIPBOARD],
        move |ev| {
            let _ = mob_tx.send(ev);
        },
        || {},
    )
    .unwrap();

    let pane = create(&desktop, &env.dir);
    focus(&desktop, pane);
    focus(&untrusted_mobile, pane);

    emit_osc52_via_file(
        &desktop,
        &env,
        pane,
        "untrusted.osc52",
        "secret",
        "UNTRUSTED_DONE",
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_desktop = false;
    while Instant::now() < deadline {
        if let Ok(Event::ClipboardSpoolReady { pane: p, .. }) =
            desktop_rx.recv_timeout(Duration::from_millis(100))
            && p == pane
        {
            got_desktop = true;
            break;
        }
    }
    assert!(got_desktop);

    // Local non-SSH mobile client must not receive clipboard copies or requests when
    // THURM_TRUST_UI_CLIENTS=0.
    desktop
        .request(Request::Input {
            pane,
            data: b"printf '\\033]52;c;?\\007'\r".to_vec(),
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(250));
    while let Ok(ev) = mob_rx.recv_timeout(Duration::from_millis(100)) {
        assert!(
            !matches!(
                ev,
                Event::ClipboardStore { .. }
                    | Event::ClipboardSpoolReady { .. }
                    | Event::ClipboardRequest { .. }
                    | Event::ClipboardQuery { .. }
                    | Event::ClipboardWrite { .. }
            ),
            "untrusted local mobile must not receive clipboard events: {ev:?}"
        );
    }
    assert!(
        untrusted_mobile
            .request(Request::ClipboardReadChunk {
                pane,
                id: 1,
                offset: 0,
                max_bytes: 0,
            })
            .is_err()
    );
    assert!(
        untrusted_mobile
            .request(Request::ClipboardReply {
                pane,
                text: "spoofed".into(),
            })
            .is_err()
    );
}

#[test]
#[ignore]
fn tailnet_ingress_fixture() {
    use std::io::{BufRead, BufReader};
    use std::os::fd::FromRawFd;
    use std::os::unix::net::UnixListener;

    let Some(bridge_sock) = std::env::var_os("THURM_E2E_TAILNET_BRIDGE") else {
        return;
    };
    let Some(daemon_sock) = std::env::var_os("THURM_E2E_DAEMON_SOCK") else {
        return;
    };
    let mut ctl = unsafe { UnixStream::from_raw_fd(3) };
    let ctl_read = ctl.try_clone().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(ctl_read).lines().map_while(Result::ok) {
            let id = serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .and_then(|v| v["id"].as_u64());
            let Some(id) = id else { continue };
            let reply = format!(
                "{{\"id\":{id},\"error\":null,\"status\":{{\"state\":\"running\",\"hostname\":\"stub\",\"tags\":[],\"host_urls\":[],\"https\":{{\"state\":\"ready\"}}}}}}\n"
            );
            if ctl.write_all(reply.as_bytes()).is_err() {
                break;
            }
        }
        std::process::exit(0);
    });

    let listener = UnixListener::bind(&bridge_sock).unwrap();
    for conn in listener.incoming() {
        let Ok(mut client_conn) = conn else { break };
        let daemon_sock = daemon_sock.clone();
        std::thread::spawn(move || {
            let Ok(mut daemon_conn) = UnixStream::connect(&daemon_sock) else {
                return;
            };
            if thurm_proto::tailnet::write_ingress(
                &mut daemon_conn,
                &Principal {
                    kind: PrincipalKind::Tailscale,
                    display: "ios@tailnet".into(),
                    user_id: Some(7),
                    via: Some("node".into()),
                    ..Default::default()
                },
            )
            .is_err()
            {
                return;
            }
            let (mut c_r, mut d_w) = (client_conn.try_clone().unwrap(), daemon_conn.try_clone().unwrap());
            let t1 = std::thread::spawn(move || {
                let _ = std::io::copy(&mut c_r, &mut d_w);
                let _ = d_w.shutdown(std::net::Shutdown::Write);
            });
            let _ = std::io::copy(&mut daemon_conn, &mut client_conn);
            let _ = client_conn.shutdown(std::net::Shutdown::Write);
            let _ = t1.join();
        });
    }
}

#[test]
fn non_verifying_daemon_with_trust_env_off_routes_by_focus_and_rejects_spoofed_ingress() {
    use std::os::unix::fs::PermissionsExt;

    let env = clip_env("clip-nt0", "copy-paste");
    let helper = env.dir.join("thurm-tailnet");
    let bridge_sock = env.dir.join("b.sock");
    let exe = std::env::current_exe().unwrap();
    let escaped_exe = exe.display().to_string().replace('\'', "'\\''");
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\nexec '{escaped_exe}' --exact clipboard::tailnet_ingress_fixture --ignored --nocapture --test-threads=1\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let _daemon = env.start_with(&[
        ("THURM_TRUST_UI_CLIENTS", Path::new("0")),
        ("THURM_TAILNET", &helper),
        ("THURM_E2E_TAILNET_BRIDGE", &bridge_sock),
        ("THURM_E2E_DAEMON_SOCK", &env.socket),
    ]);

    let (desktop, desktop_rx) = env.connect();
    desktop
        .request_timeout(
            Request::TailscaleEnable {
                hostname: Some("stub".into()),
                allow_tailnet_members: false,
                advertise_tags: vec![],
                auth_key: None,
            },
            Some(Duration::from_secs(10)),
        )
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mobile_stream = loop {
        match UnixStream::connect(&bridge_sock) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("bridge socket did not come up: {e}"),
        }
    };
    let (mob_tx, mob_rx) = unbounded();
    let tailnet_mobile = Client::from_stream(
        mobile_stream,
        "e2e-ios-tailnet",
        false,
        &[CAP_MOBILE, CAP_MOBILE_CLIPBOARD],
        move |ev| {
            let _ = mob_tx.send(ev);
        },
        || {},
    )
    .unwrap();
    assert!(tailnet_mobile.has_capability(CAP_MOBILE_CLIPBOARD));

    let pane = create(&desktop, &env.dir);
    let tool_c = tool(&env);

    // 1. Neither focused -> ambiguity error (mobile must not evict unverified desktop).
    let err = get(&tool_c, pane, CLIP_TEXT).join().unwrap().unwrap_err();
    assert!(
        err.contains("more than one Thurm app is connected"),
        "expected multi-app ambiguity error, got: {err}"
    );

    // 2. Mobile focused first, Desktop focused last -> routes ClipboardGet and OSC 52 read to desktop.
    focus(&tailnet_mobile, pane);
    focus(&desktop, pane);
    let paste = get(&tool_c, pane, CLIP_TEXT);
    let (qp, qid, _) = query(&desktop_rx).expect("desktop focused last must receive ClipboardQuery");
    assert_eq!(qp, pane);
    no_query(&mob_rx);
    answer(&desktop, qid, Some(b"from-desktop".to_vec())).unwrap();
    assert_eq!(paste.join().unwrap(), Ok(b"from-desktop".to_vec()));

    desktop
        .request(Request::Input {
            pane,
            data: b"printf '\\033]52;c;?\\007'\r".to_vec(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_desktop_req = false;
    while Instant::now() < deadline {
        if let Ok(ev) = desktop_rx.recv_timeout(Duration::from_millis(100))
            && matches!(ev, Event::ClipboardRequest { pane: p } if p == pane)
        {
            got_desktop_req = true;
            break;
        }
    }
    assert!(got_desktop_req, "desktop focused last must receive ClipboardRequest");
    while let Ok(ev) = mob_rx.recv_timeout(Duration::from_millis(200)) {
        assert!(
            !matches!(ev, Event::ClipboardRequest { .. }),
            "mobile must not receive ClipboardRequest when desktop focused last: {ev:?}"
        );
    }
    desktop
        .request(Request::ClipboardReply {
            pane,
            text: "desktop-osc52".into(),
        })
        .unwrap();

    // 3. Mobile focused last -> routes ClipboardGet and OSC 52 read to mobile.
    focus(&tailnet_mobile, pane);
    let paste = get(&tool_c, pane, CLIP_TEXT);
    let (qp, qid, _) = query(&mob_rx).expect("mobile focused last must receive ClipboardQuery");
    assert_eq!(qp, pane);
    no_query(&desktop_rx);
    answer(&tailnet_mobile, qid, Some(b"from-mobile".to_vec())).unwrap();
    assert_eq!(paste.join().unwrap(), Ok(b"from-mobile".to_vec()));

    send_until(
        &desktop,
        pane,
        b"\x03\nprintf '\\033]52;c;?\\007ASK_MOB\\n'\r",
        "ASK_MOB",
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_mob_req = false;
    while Instant::now() < deadline {
        if let Ok(ev) = mob_rx.recv_timeout(Duration::from_millis(100))
            && matches!(ev, Event::ClipboardRequest { pane: p } if p == pane)
        {
            got_mob_req = true;
            break;
        }
    }
    assert!(got_mob_req, "mobile focused last must receive ClipboardRequest");
    while let Ok(ev) = desktop_rx.recv_timeout(Duration::from_millis(200)) {
        assert!(
            !matches!(ev, Event::ClipboardRequest { .. }),
            "desktop must not receive ClipboardRequest when mobile focused last: {ev:?}"
        );
    }
    tailnet_mobile
        .request(Request::ClipboardReply {
            pane,
            text: "mobile-osc52".into(),
        })
        .unwrap();

    // 4. Local non-SSH process spoofing INGRESS_MAGIC (PrincipalKind::Tailscale) under
    // THURM_TRUST_UI_CLIENTS=0 is rejected at ingress and cannot gain mobile_clipboard.
    let mut spoofer = UnixStream::connect(&env.socket).unwrap();
    spoofer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    thurm_proto::tailnet::write_ingress(
        &mut spoofer,
        &Principal {
            kind: PrincipalKind::Tailscale,
            display: "spoofer@tailnet".into(),
            user_id: Some(7),
            via: Some("node".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let _ = spoofer.write_all(
        &codec::encode(&Envelope {
            id: 1,
            request: Request::Hello {
                client: "e2e-ingress-spoofer".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: vec![
                    CAP_MOBILE.into(),
                    CAP_MOBILE_CLIPBOARD.into(),
                    CAP_CLIP_SPOOL.into(),
                    CAP_CLIP_QUERY.into(),
                ],
            },
        })
        .unwrap(),
    );
    assert!(
        codec::read_frame(&mut spoofer).ok().flatten().is_none(),
        "spoofed INGRESS_MAGIC from non-helper pid must be rejected under THURM_TRUST_UI_CLIENTS=0"
    );

    emit_osc52_via_file(
        &desktop,
        &env,
        pane,
        "trust0.osc52",
        "trust0-ok",
        "TRUST0_DONE",
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_mob_spool = false;
    while Instant::now() < deadline {
        if let Ok(Event::ClipboardSpoolReady {
            pane: p,
            inline: Some(ref s),
            ..
        }) = mob_rx.recv_timeout(Duration::from_millis(100))
            && p == pane
            && s == "trust0-ok"
        {
            got_mob_spool = true;
            break;
        }
    }
    assert!(got_mob_spool);
}
