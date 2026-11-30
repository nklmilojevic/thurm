//! Remote clients that say [`CAP_DEFLATE`] get their big events deflated; the others never do.

use std::io::Write as _;
use std::os::unix::net::UnixStream;

use super::*;

/// A raw connection, so the frames are seen as the daemon sent them, before a client unwraps
/// them.
struct Raw {
    stream: UnixStream,
    next_id: u64,
    /// Events that came before the answer to a request, with whether they were deflated.
    events: std::collections::VecDeque<(bool, Event)>,
}

/// How a subscriber's replay came: deflated, small and plain, or big and plain.
#[derive(Default, Debug)]
struct Seen {
    deflated: usize,
    small_plain: usize,
    big_plain: usize,
}

/// What a subscriber received while a pane's output flowed: the output events and their bytes
/// on the wire, how many of them were deflated, and the output text.
#[derive(Default)]
struct Flood {
    events: usize,
    compressed: usize,
    wire: usize,
    text: Vec<u8>,
}

impl Raw {
    fn hello(env: &Env, capabilities: &[&str]) -> Raw {
        let stream = UnixStream::connect(&env.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut raw = Raw {
            stream,
            next_id: 1,
            events: Default::default(),
        };
        let answer = raw.request(Request::Hello {
            client: "e2e-deflate".into(),
            version: PROTOCOL_VERSION,
            ui: false,
            capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
        });
        assert!(matches!(answer, Ok(Response::Hello { .. })), "{answer:?}");
        raw
    }

    fn request(&mut self, request: Request) -> Result<Response, String> {
        let id = self.next_id;
        self.next_id += 1;
        let frame = codec::encode(&Envelope { id, request }).unwrap();
        self.stream.write_all(&frame).unwrap();
        loop {
            let (frame_len, deflated, msg) = self.next_message();
            match msg {
                ServerMessage::Response { id: got, result } if got == id => return result,
                ServerMessage::Response { .. } => {}
                ServerMessage::Event(ev) => self.events.push_back((deflated, ev)),
            }
            let _ = frame_len;
        }
    }

    /// The next message from the daemon: its frame's size on the wire, whether it was deflated,
    /// and the message.
    fn next_message(&mut self) -> (usize, bool, ServerMessage) {
        let frame = codec::read_frame(&mut self.stream)
            .unwrap()
            .expect("daemon closed");
        let msg = codec::decode_message(&frame).unwrap();
        (frame.len() + 4, is_compressed(&frame), msg)
    }

    /// Subscribes to `pane` and says how the replay (`Attach`) it was sent came: the one big
    /// event a screen gives.
    fn subscribe(&mut self, pane: PaneId) -> Seen {
        self.request(Request::Subscribe { pane }).unwrap();
        loop {
            let (deflated, ev) = match self.events.pop_front() {
                Some(queued) => queued,
                None => {
                    let (_, deflated, msg) = self.next_message();
                    match msg {
                        ServerMessage::Event(ev) => (deflated, ev),
                        ServerMessage::Response { .. } => continue,
                    }
                }
            };
            let Event::Attach { state, .. } = ev else {
                continue;
            };
            let mut seen = Seen::default();
            if deflated {
                seen.deflated += 1;
            } else if state.len() < codec::DEFLATE_MIN {
                seen.small_plain += 1;
            } else {
                seen.big_plain += 1;
            }
            return seen;
        }
    }

    /// Reads `pane`'s output after a subscription until `marker` shows in it.
    fn flood(&mut self, marker: &[u8]) -> Flood {
        let mut flood = Flood::default();
        loop {
            let (wire, deflated, ev) = match self.events.pop_front() {
                Some((deflated, ev)) => (0, deflated, ev),
                None => {
                    let (wire, deflated, msg) = self.next_message();
                    match msg {
                        ServerMessage::Event(ev) => (wire, deflated, ev),
                        ServerMessage::Response { .. } => continue,
                    }
                }
            };
            let Event::Output { data, .. } = ev else {
                continue;
            };
            flood.events += 1;
            flood.compressed += usize::from(deflated);
            flood.wire += wire;
            flood.text.extend_from_slice(&data);
            if flood.text.windows(marker.len()).any(|w| w == marker) {
                return flood;
            }
        }
    }
}

/// Whether a frame is a deflated event, before it is unwrapped.
fn is_compressed(frame: &[u8]) -> bool {
    matches!(
        codec::decode::<ServerMessage>(frame),
        Ok(ServerMessage::Event(Event::Compressed { .. }))
    )
}

/// A pane whose screen holds more than a kilobyte of output, so a subscriber's replay is big.
fn filled_pane(env: &Env) -> (Arc<Client>, PaneId) {
    let (c, _rx) = env.connect();
    let pane = create(&c, &env.dir);
    wait_match(&c, pane, r"\$");
    c.request(Request::Input {
        pane,
        // Disable job control (`set +m`) so macOS `/bin/sh` (bash 3.2) does not race
        // `setpgid` on `seq` and print `sh: child setpgid: Operation not permitted` into
        // the PTY stream under parallel load, and wait for the prompt to settle before flooding.
        data: b"set +m; yes 'line of terminal output' | head -c 8192; echo marker-$((40+2))\n"
            .to_vec(),
    })
    .unwrap();
    wait_match(&c, pane, r"(?m)marker-42\n\$$");
    (c, pane)
}

#[test]
fn only_clients_that_ask_get_deflated_events() {
    let env = Env::new("deflate");
    let _daemon = env.start();
    let (c, pane) = filled_pane(&env);
    let asks = Raw::hello(&env, &[CAP_DEFLATE]).subscribe(pane);
    let plain = Raw::hello(&env, &[]).subscribe(pane);
    assert_eq!(asks.deflated, 1, "{asks:?}");
    assert_eq!(plain.deflated, 0, "{plain:?}");
    assert_eq!(plain.big_plain, 1, "{plain:?}");
    drop(c);
}

#[test]
fn a_later_hello_keeps_the_capability() {
    let env = Env::new("deflate-hello");
    let _daemon = env.start();
    let (_c, pane) = filled_pane(&env);
    // A second Hello on the connection, without the capability (a client asking for the daemon's
    // version), must not drop the first one's.
    let mut raw = Raw::hello(&env, &[CAP_DEFLATE]);
    raw.request(Request::Hello {
        client: "e2e-deflate".into(),
        version: PROTOCOL_VERSION,
        ui: false,
        capabilities: vec![],
    })
    .unwrap();
    assert_eq!(raw.subscribe(pane).deflated, 1);
}

/// `seq 1 lines` as the terminal prints it, and the marker the flood ends at.
fn seq_flood(c: &Client, pane: PaneId, lines: usize) {
    c.request(Request::Input {
        pane,
        data: format!("seq 1 {lines}; echo done-$((40+2))\n").into_bytes(),
    })
    .unwrap();
}

/// Reads the same flood on a deflate client and a plain one, concurrently, until `marker`.
fn both_floods(asks: &mut Raw, plain: &mut Raw, marker: &[u8]) -> (Flood, Flood) {
    std::thread::scope(|s| {
        let a = s.spawn(|| asks.flood(marker));
        let p = s.spawn(|| plain.flood(marker));
        (a.join().unwrap(), p.join().unwrap())
    })
}

/// A flood's text up to and including its first `marker`, with the PTY's doubled CRs collapsed.
/// macOS's PTY turns some `\n` into `\r\r\n` in a long output, with or without the daemon
/// (a plain `pty.fork` of `seq 1 20000` shows the same), so both sides are normalized alike.
fn through_marker(text: &[u8], marker: &[u8]) -> Vec<u8> {
    let end = text
        .windows(marker.len())
        .position(|w| w == marker)
        .map_or(text.len(), |at| at + marker.len());
    let text = String::from_utf8_lossy(&text[..end]);
    text.replace("\r\r\n", "\r\n").into_bytes()
}

#[test]
fn a_flood_reads_the_same_merged_as_plain() {
    let env = Env::new("deflate-flood");
    let _daemon = env.start();
    let (c, pane) = filled_pane(&env);
    let mut asks = Raw::hello(&env, &[CAP_DEFLATE]);
    let mut plain = Raw::hello(&env, &[]);
    asks.subscribe(pane);
    plain.subscribe(pane);
    seq_flood(&c, pane, 20_000);
    let (asks_flood, plain_flood) = both_floods(&mut asks, &mut plain, b"done-42");
    let asks_text = through_marker(&asks_flood.text, b"done-42");
    let plain_text = through_marker(&plain_flood.text, b"done-42");
    assert_eq!(
        asks_text, plain_text,
        "the deflate client's bytes differ from the plain client's"
    );
    // The echo of the command, the numbers, then the marker.
    let seq: String = (1..=20_000).map(|i| format!("{i}\r\n")).collect();
    let expected = format!("seq 1 20000; echo done-$((40+2))\r\n{seq}done-42");
    assert_eq!(String::from_utf8_lossy(&asks_text), expected);
    assert!(asks_flood.compressed >= 1, "{}", asks_flood.events);
    assert_eq!(plain_flood.compressed, 0);
}

/// Not a check: what a flood costs on the wire, with and without deflate. Run with
/// `cargo test -p thurm-daemon --test e2e flood_measure -- --ignored --nocapture`.
#[test]
#[ignore]
fn flood_measure() {
    let env = Env::new("deflate-measure");
    let _daemon = env.start();
    let (c, pane) = filled_pane(&env);
    let mut asks = Raw::hello(&env, &[CAP_DEFLATE]);
    let mut plain = Raw::hello(&env, &[]);
    asks.subscribe(pane);
    plain.subscribe(pane);
    seq_flood(&c, pane, 200_000);
    let (asks_flood, plain_flood) = both_floods(&mut asks, &mut plain, b"done-42");
    eprintln!(
        "FLOOD asks: events {} compressed {} wire {} text {}",
        asks_flood.events,
        asks_flood.compressed,
        asks_flood.wire,
        asks_flood.text.len()
    );
    eprintln!(
        "FLOOD plain: events {} compressed {} wire {} text {}",
        plain_flood.events,
        plain_flood.compressed,
        plain_flood.wire,
        plain_flood.text.len()
    );
}

#[test]
fn deflate_v2_compresses_large_rpc_responses_and_chunked_attach() {
    let env = Env::new("deflate-v2");
    let _daemon = env.start();
    let (c, pane) = filled_pane(&env);

    // Fill > 8 MiB of serialized scrollback within the default 10,000-row scrollback by
    // writing 5,000 rows of 80 distinct 24-bit RGB fg+bg cells (~2.5 KiB serialized per row ->
    // ~12.5 MiB total) so `Event::Attach` exceeds `MAX_INFLATED` (`8 MiB`) and `ATTACH_CHUNK_SIZE`
    // (`4 MiB`).
    let mut sgr_line = String::with_capacity(2800);
    for col in 0..80u8 {
        use std::fmt::Write as _;
        let r = col.wrapping_mul(3);
        let g = col.wrapping_mul(7);
        let b = col.wrapping_mul(11);
        let _ = write!(
            sgr_line,
            "\x1b[38;2;{r};{g};{b};48;2;{b};{r};{g}m{}",
            (b'A' + (col % 26)) as char
        );
    }
    sgr_line.push_str("\x1b[0m\n");
    let mut big_payload = String::with_capacity(sgr_line.len() * 5_500);
    for _ in 0..5_500 {
        big_payload.push_str(&sgr_line);
    }
    let script_path = env.dir.join("flood.txt");
    std::fs::write(&script_path, big_payload.as_bytes()).unwrap();
    c.request(Request::Input {
        pane,
        data: format!("cat {}; echo v2-ready-$((40+2))\n", script_path.display()).into_bytes(),
    })
    .unwrap();
    wait_match(&c, pane, "v2-ready-42");

    // 1. V2 client receives Response::Compressed on large Response::Text (`Capture` > 512 B) and
    //    chunked compressed `Event::AttachChunk`s on `Subscribe`.
    let mut v2 = Raw::hello(&env, &[CAP_DEFLATE, CAP_DEFLATE_V2]);
    let v2_capture_id = v2.next_id;
    v2.next_id += 1;
    let req_frame = codec::encode(&Envelope {
        id: v2_capture_id,
        request: Request::Capture {
            pane,
            opts: CaptureOpts {
                lines: Some(500),
                scrollback: true,
                ansi: false,
            },
        },
    })
    .unwrap();
    v2.stream.write_all(&req_frame).unwrap();
    let (v2_saw_compressed_resp, v2_text) = loop {
        let frame = codec::read_frame(&mut v2.stream).unwrap().unwrap();
        let raw_msg = codec::decode::<ServerMessage>(&frame).unwrap();
        let msg = codec::decode_message(&frame).unwrap();
        match msg {
            ServerMessage::Response {
                id,
                result: Ok(Response::Text(text)),
            } if id == v2_capture_id => {
                let compressed = matches!(
                    raw_msg,
                    ServerMessage::Response {
                        result: Ok(Response::Compressed { .. }),
                        ..
                    }
                );
                break (compressed, text);
            }
            ServerMessage::Event(ev) => v2.events.push_back((is_compressed(&frame), ev)),
            _ => {}
        }
    };
    assert!(v2_saw_compressed_resp, "expected Response::Compressed for CAP_DEFLATE_V2");

    // V1 client receives plain Response::Text for the same Capture.
    let mut v1 = Raw::hello(&env, &[CAP_DEFLATE]);
    let v1_capture_id = v1.next_id;
    v1.next_id += 1;
    let v1_req = codec::encode(&Envelope {
        id: v1_capture_id,
        request: Request::Capture {
            pane,
            opts: CaptureOpts {
                lines: Some(500),
                scrollback: true,
                ansi: false,
            },
        },
    })
    .unwrap();
    v1.stream.write_all(&v1_req).unwrap();
    let v1_text = loop {
        let frame = codec::read_frame(&mut v1.stream).unwrap().unwrap();
        let raw_msg = codec::decode::<ServerMessage>(&frame).unwrap();
        let msg = codec::decode_message(&frame).unwrap();
        match msg {
            ServerMessage::Response {
                id,
                result: Ok(Response::Text(text)),
            } if id == v1_capture_id => {
                assert!(matches!(
                    raw_msg,
                    ServerMessage::Response {
                        result: Ok(Response::Text(_)),
                        ..
                    }
                ));
                break text;
            }
            ServerMessage::Event(ev) => v1.events.push_back((is_compressed(&frame), ev)),
            _ => {}
        }
    };
    assert_eq!(v2_text, v1_text);

    // Subscribe both V2 and V1 to the > 8 MiB pane:
    // - V2 gets compressed `Event::AttachChunk`s that reassemble to the exact state V1 receives
    //   as a single plain `Event::Attach`.
    v2.request(Request::Subscribe { pane }).unwrap();
    let mut v2_chunks: Vec<(u32, u32, Vec<u8>)> = Vec::new();
    let mut v2_compressed_chunks = 0usize;
    loop {
        let (deflated, ev) = match v2.events.pop_front() {
            Some(queued) => queued,
            None => {
                let (_, deflated, msg) = v2.next_message();
                match msg {
                    ServerMessage::Event(ev) => (deflated, ev),
                    ServerMessage::Response { .. } => continue,
                }
            }
        };
        match ev {
            Event::AttachChunk {
                seq, total, data, ..
            } => {
                if deflated {
                    v2_compressed_chunks += 1;
                }
                v2_chunks.push((seq, total, data));
                if seq + 1 == total {
                    break;
                }
            }
            Event::Attach { state, .. } => {
                panic!(
                    "expected Event::AttachChunk for large state, got single Event::Attach ({} bytes)",
                    state.len()
                );
            }
            _ => {}
        }
    }
    assert!(v2_chunks.len() >= 2, "expected multi-chunk attach: {}", v2_chunks.len());
    assert_eq!(v2_compressed_chunks, v2_chunks.len());
    let mut reassembled = Vec::new();
    for (i, (seq, total, data)) in v2_chunks.into_iter().enumerate() {
        assert_eq!(seq, i as u32);
        assert!(total >= 2);
        reassembled.extend_from_slice(&data);
    }

    v1.request(Request::Subscribe { pane }).unwrap();
    let v1_state = loop {
        let (deflated, ev) = match v1.events.pop_front() {
            Some(queued) => queued,
            None => {
                let (_, deflated, msg) = v1.next_message();
                match msg {
                    ServerMessage::Event(ev) => (deflated, ev),
                    ServerMessage::Response { .. } => continue,
                }
            }
        };
        if let Event::Attach { state, .. } = ev {
            assert!(!deflated, "V1 cannot compress > MAX_INFLATED Attach");
            break state;
        }
    };
    assert_eq!(reassembled, v1_state);
}
