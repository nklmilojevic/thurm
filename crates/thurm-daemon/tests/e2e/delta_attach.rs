//! End-to-end tests for `CAP_DELTA_ATTACH`: `OutputRing`, `Request::SubscribeSince`,
//! `Event::AttachDelta`, resize replay, ring-eviction/reset/upgrade fallbacks, and deflate.

use std::collections::VecDeque;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;

use thurm_term::{EngineConfig, Terminal};

use super::*;

struct RawDelta {
    stream: UnixStream,
    next_id: u64,
    events: VecDeque<(bool, Event)>,
}

impl RawDelta {
    fn hello(env: &Env, caps: &[&str]) -> Self {
        let stream = UnixStream::connect(&env.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut raw = Self {
            stream,
            next_id: 1,
            events: VecDeque::new(),
        };
        let resp = raw.request(Request::Hello {
            client: "e2e-delta".into(),
            version: PROTOCOL_VERSION,
            ui: false,
            capabilities: caps.iter().map(|c| (*c).to_owned()).collect(),
        });
        assert!(matches!(resp, Ok(Response::Hello { .. })), "{resp:?}");
        raw
    }

    fn request(&mut self, request: Request) -> Result<Response, String> {
        let id = self.next_id;
        self.next_id += 1;
        let frame = codec::encode(&Envelope { id, request }).unwrap();
        self.stream.write_all(&frame).unwrap();
        loop {
            let (deflated, msg) = self.next_message();
            match msg {
                ServerMessage::Response { id: got, result } if got == id => return result,
                ServerMessage::Response { .. } => {}
                ServerMessage::Event(ev) => self.events.push_back((deflated, ev)),
            }
        }
    }

    fn next_message(&mut self) -> (bool, ServerMessage) {
        let frame = codec::read_frame(&mut self.stream)
            .unwrap()
            .expect("daemon closed");
        let compressed = is_compressed(&frame);
        let msg = codec::decode_message(&frame).unwrap();
        (compressed, msg)
    }

    fn next_event_until(&mut self, deadline: Instant) -> Option<(bool, Event)> {
        if let Some(ev) = self.events.pop_front() {
            return Some(ev);
        }
        loop {
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let remaining_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(500) as libc::c_int;
            let mut pfd = libc::pollfd {
                fd: self.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("poll failed: {err}");
            }
            if rc == 0 {
                continue;
            }
            let (deflated, msg) = self.next_message();
            if let ServerMessage::Event(ev) = msg {
                return Some((deflated, ev));
            }
        }
    }
}

fn is_compressed(frame: &[u8]) -> bool {
    matches!(
        codec::decode::<ServerMessage>(frame),
        Ok(ServerMessage::Event(Event::Compressed { .. }))
    )
}

struct TrackedTerm {
    term: Terminal,
    seq: Option<u64>,
    saw_attach: usize,
    saw_attach_chunk: usize,
    saw_delta: usize,
    saw_deflated_delta: usize,
    saw_resize: usize,
    chunks: Vec<u8>,
}

impl TrackedTerm {
    fn new(size: PaneSize) -> Self {
        let mut term = Terminal::new(size, EngineConfig::default());
        term.set_reads_media(false);
        Self {
            term,
            seq: None,
            saw_attach: 0,
            saw_attach_chunk: 0,
            saw_delta: 0,
            saw_deflated_delta: 0,
            saw_resize: 0,
            chunks: Vec::new(),
        }
    }

    fn apply(&mut self, pane: PaneId, deflated: bool, ev: Event) {
        match ev {
            Event::Attach {
                pane: p,
                size,
                state,
            } if p == pane => {
                self.saw_attach += 1;
                self.term = Terminal::new(size, EngineConfig::default());
                self.term.set_reads_media(false);
                self.term.replay(&state);
                let _ = self.term.drain_events();
                self.seq = None;
            }
            Event::AttachChunk {
                pane: p,
                size,
                seq,
                total,
                data,
            } if p == pane => {
                self.saw_attach_chunk += 1;
                if seq == 0 {
                    self.chunks.clear();
                }
                self.chunks.extend_from_slice(&data);
                if seq + 1 == total {
                    let state = std::mem::take(&mut self.chunks);
                    self.term = Terminal::new(size, EngineConfig::default());
                    self.term.set_reads_media(false);
                    self.term.replay(&state);
                    let _ = self.term.drain_events();
                    self.seq = None;
                }
            }
            Event::AttachDelta {
                pane: p,
                seq,
                data,
            } if p == pane => {
                self.saw_delta += 1;
                if deflated {
                    self.saw_deflated_delta += 1;
                }
                if self.seq.is_none() && data.is_empty() {
                    self.seq = Some(seq);
                } else {
                    let prev = self.seq.expect("seq initialized before AttachDelta");
                    assert_eq!(
                        prev.checked_add(data.len() as u64),
                        Some(seq),
                        "AttachDelta seq mismatch: prev={prev} len={} seq={seq}",
                        data.len()
                    );
                    self.term.advance(&data);
                    let _ = self.term.drain_events();
                    self.seq = Some(seq);
                }
            }
            Event::Output { pane: p, data } if p == pane => {
                self.term.advance(&data);
                let _ = self.term.drain_events();
                if let Some(s) = self.seq {
                    self.seq = Some(s + data.len() as u64);
                }
            }
            Event::Resized { pane: p, size } if p == pane => {
                self.saw_resize += 1;
                self.term.resize(size);
                if let Some(s) = self.seq {
                    self.seq = Some(s + 1);
                }
            }
            _ => {}
        }
    }

    fn drain_until(&mut self, raw: &mut RawDelta, pane: PaneId, pred: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !pred(self) {
            let Some((deflated, ev)) = raw.next_event_until(deadline) else {
                panic!(
                    "timed out waiting on pane {pane}; screen:\n{}",
                    self.term.screen_text()
                );
            };
            self.apply(pane, deflated, ev);
        }
    }
}

fn sync_pair_until(
    ctrl: &mut RawDelta,
    ctrl_term: &mut TrackedTerm,
    peer: &mut RawDelta,
    peer_term: &mut TrackedTerm,
    pane: PaneId,
    pred: impl Fn(&TrackedTerm) -> bool,
) {
    ctrl_term.drain_until(ctrl, pane, &pred);
    peer_term.drain_until(peer, pane, |t| pred(t) && t.seq >= ctrl_term.seq);
    while ctrl_term.seq != peer_term.seq {
        if ctrl_term.seq < peer_term.seq {
            let target = peer_term.seq;
            ctrl_term.drain_until(ctrl, pane, |t| t.seq >= target);
        } else {
            let target = ctrl_term.seq;
            peer_term.drain_until(peer, pane, |t| t.seq >= target);
        }
    }
}

#[test]
fn delta_attach_replays_live_pty_output_and_matches_control_client() {
    let env = Env::new("delta-live");
    let _daemon = env.start();
    let (ctrl_client, _) = env.connect();
    let pane = create(&ctrl_client, &env.dir);
    wait_match(&ctrl_client, pane, r"\$");

    let size = PaneSize {
        cols: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    };

    let mut ctrl = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    ctrl.request(Request::Subscribe { pane }).unwrap();
    let mut ctrl_term = TrackedTerm::new(size);
    ctrl_term.drain_until(&mut ctrl, pane, |t| t.saw_attach == 1 && t.seq.is_some());

    let mut c1 = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    c1.request(Request::Subscribe { pane }).unwrap();
    let mut c1_term = TrackedTerm::new(size);
    c1_term.drain_until(&mut c1, pane, |t| t.saw_attach == 1 && t.seq.is_some());

    ctrl.request(Request::Input {
        pane,
        data: b"printf 'BEFORE_%s\\n' DISC\r".to_vec(),
    })
    .unwrap();
    sync_pair_until(
        &mut ctrl,
        &mut ctrl_term,
        &mut c1,
        &mut c1_term,
        pane,
        |t| t.term.screen_text().contains("BEFORE_DISC"),
    );
    let saved_seq = c1_term.seq.unwrap();

    // Disconnect client 1 while PTY produces ANSI colors + multi-byte UTF-8 output.
    drop(c1);
    ctrl.request(Request::Input {
        pane,
        data: b"printf '\\033[32mgreen\\033[0m utf8:\\303\\244\\342\\234\\223 WHILE_%s\\n' AWAY\r"
            .to_vec(),
    })
    .unwrap();
    ctrl_term.drain_until(&mut ctrl, pane, |t| {
        t.term.screen_text().contains("WHILE_AWAY")
    });

    // Reconnect client 1 with SubscribeSince (must NOT receive Event::Attach).
    let mut c1_re = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    c1_term.saw_attach = 0;
    c1_term.saw_delta = 0;
    c1_re
        .request(Request::SubscribeSince {
            pane,
            since_seq: saved_seq,
        })
        .unwrap();
    sync_pair_until(
        &mut ctrl,
        &mut ctrl_term,
        &mut c1_re,
        &mut c1_term,
        pane,
        |t| t.term.screen_text().contains("WHILE_AWAY"),
    );
    assert_eq!(c1_term.saw_attach, 0, "delta reconnect must not full-attach");
    assert!(c1_term.saw_delta >= 1);

    // Subsequent live Event::Output must seamlessly append without duplicates or gaps.
    ctrl.request(Request::Input {
        pane,
        data: b"printf 'LIVE_AFTER_%s\\n' DELTA\r".to_vec(),
    })
    .unwrap();
    sync_pair_until(
        &mut ctrl,
        &mut ctrl_term,
        &mut c1_re,
        &mut c1_term,
        pane,
        |t| t.term.screen_text().contains("LIVE_AFTER_DELTA"),
    );
    assert_eq!(c1_term.term.screen_text(), ctrl_term.term.screen_text());
    assert_eq!(
        c1_term.term.serialize_state(),
        ctrl_term.term.serialize_state()
    );
}

#[test]
fn delta_attach_replays_resize_while_disconnected() {
    let env = Env::new("delta-resize");
    let _daemon = env.start();
    let (ctrl_client, _) = env.connect();
    let pane = create(&ctrl_client, &env.dir);
    wait_match(&ctrl_client, pane, r"\$");

    let size = PaneSize {
        cols: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    };
    let mut ctrl = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    ctrl.request(Request::Subscribe { pane }).unwrap();
    let mut ctrl_term = TrackedTerm::new(size);
    ctrl_term.drain_until(&mut ctrl, pane, |t| t.saw_attach == 1 && t.seq.is_some());

    let mut c1 = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    c1.request(Request::Subscribe { pane }).unwrap();
    let mut c1_term = TrackedTerm::new(size);
    c1_term.drain_until(&mut c1, pane, |t| t.saw_attach == 1 && t.seq.is_some());
    let saved_seq = c1_term.seq.unwrap();
    drop(c1);

    // Resize while disconnected, then print after resize.
    let new_size = PaneSize {
        cols: 120,
        rows: 40,
        cell_width: 8,
        cell_height: 16,
    };
    ctrl.request(Request::Resize {
        pane,
        size: new_size,
    })
    .unwrap();
    ctrl.request(Request::Input {
        pane,
        data: b"printf 'AFTER_%s\\n' RESIZE\r".to_vec(),
    })
    .unwrap();
    ctrl_term.drain_until(&mut ctrl, pane, |t| {
        t.term.size() == new_size && t.term.screen_text().contains("AFTER_RESIZE")
    });

    let mut c1_re = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    c1_term.saw_attach = 0;
    c1_term.saw_resize = 0;
    c1_re
        .request(Request::SubscribeSince {
            pane,
            since_seq: saved_seq,
        })
        .unwrap();
    sync_pair_until(
        &mut ctrl,
        &mut ctrl_term,
        &mut c1_re,
        &mut c1_term,
        pane,
        |t| t.term.size() == new_size && t.term.screen_text().contains("AFTER_RESIZE"),
    );
    assert_eq!(c1_term.saw_attach, 0);
    assert_eq!(c1_term.saw_resize, 1);
    assert_eq!(c1_term.term.screen_text(), ctrl_term.term.screen_text());
}

#[test]
fn delta_attach_resize_only_without_pty_output_and_live_follow_up() {
    let env = Env::new("delta-resize-only");
    let _daemon = env.start();
    let (ctrl_client, _) = env.connect();

    let size = PaneSize {
        cols: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    };
    let pane = match ctrl_client
        .request(Request::CreatePane(CreatePane {
            cwd: Some(env.dir.display().to_string()),
            command: Some(vec![
                "sh".into(),
                "-c".into(),
                "stty -echo && printf 'READY\\n' && exec cat".into(),
            ]),
            size,
            ..Default::default()
        }))
        .unwrap()
    {
        Response::PaneCreated { pane } => pane,
        other => panic!("{other:?}"),
    };

    let mut ctrl = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    ctrl.request(Request::Subscribe { pane }).unwrap();
    let mut ctrl_term = TrackedTerm::new(size);
    ctrl_term.drain_until(&mut ctrl, pane, |t| {
        t.saw_attach == 1 && t.seq.is_some() && t.term.screen_text().contains("READY")
    });

    let mut c1 = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    c1.request(Request::Subscribe { pane }).unwrap();
    let mut c1_term = TrackedTerm::new(size);
    c1_term.drain_until(&mut c1, pane, |t| {
        t.saw_attach == 1 && t.seq.is_some() && t.term.screen_text().contains("READY")
    });
    c1_term.drain_until(&mut c1, pane, |t| t.seq == ctrl_term.seq);

    ctrl.request(Request::Input {
        pane,
        data: b"SEED_TEXT\r".to_vec(),
    })
    .unwrap();
    ctrl_term.drain_until(&mut ctrl, pane, |t| t.term.screen_text().contains("SEED_TEXT"));
    c1_term.drain_until(&mut c1, pane, |t| t.term.screen_text().contains("SEED_TEXT"));
    c1_term.drain_until(&mut c1, pane, |t| t.seq == ctrl_term.seq);
    let saved_seq = c1_term.seq.unwrap();
    drop(c1);

    // Resize cat pane while client 1 is disconnected with ZERO PTY output afterward.
    let new_size = PaneSize {
        cols: 100,
        rows: 30,
        cell_width: 8,
        cell_height: 16,
    };
    ctrl.request(Request::Resize {
        pane,
        size: new_size,
    })
    .unwrap();
    ctrl_term.drain_until(&mut ctrl, pane, |t| {
        t.term.size() == new_size && t.seq == Some(saved_seq + 1)
    });

    // Reconnect client 2 via SubscribeSince: must receive Event::Resized AND trailing empty
    // anchor Event::AttachDelta at saved_seq + 1 without falling back to Event::Attach.
    let mut c2 = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    c1_term.saw_attach = 0;
    c1_term.saw_delta = 0;
    c1_term.saw_resize = 0;
    c2.request(Request::SubscribeSince {
        pane,
        since_seq: saved_seq,
    })
    .unwrap();
    c1_term.drain_until(&mut c2, pane, |t| {
        t.term.size() == new_size && t.saw_resize == 1 && t.saw_delta >= 1
    });
    assert_eq!(c1_term.saw_attach, 0);
    assert_eq!(c1_term.seq, Some(saved_seq + 1));

    // Subsequent live PTY input must flow cleanly to client 2.
    ctrl.request(Request::Input {
        pane,
        data: b"AFTER_RESIZE\r".to_vec(),
    })
    .unwrap();
    ctrl_term.drain_until(&mut ctrl, pane, |t| {
        t.term.screen_text().contains("AFTER_RESIZE")
    });
    c1_term.drain_until(&mut c2, pane, |t| {
        t.term.screen_text().contains("AFTER_RESIZE") && t.seq == ctrl_term.seq
    });
    assert_eq!(c1_term.term.screen_text(), ctrl_term.term.screen_text());
}

#[test]
fn delta_attach_falls_back_on_ring_eviction_and_clear_reset() {
    let env = Env::new("delta-fallback");
    let _daemon = env.start();
    let (ctrl_client, _) = env.connect();
    let pane = create(&ctrl_client, &env.dir);
    wait_match(&ctrl_client, pane, r"\$");

    let size = PaneSize {
        cols: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    };
    let mut c1 = RawDelta::hello(&env, &[CAP_DELTA_ATTACH, CAP_DEFLATE, CAP_DEFLATE_V2]);
    c1.request(Request::Subscribe { pane }).unwrap();
    let mut c1_term = TrackedTerm::new(size);
    c1_term.drain_until(&mut c1, pane, |t| t.saw_attach == 1 && t.seq.is_some());
    let seq_before_evict = c1_term.seq.unwrap();
    drop(c1);

    // Emit > 4.5 MiB into PTY to evict seq_before_evict from the 4 MiB OutputRing.
    ctrl_client
        .request(Request::Input {
            pane,
            data: b"yes 0123456789abcdefghijklmnopqrstuvwxyz | head -n 130000; printf 'RING_%s\\n' EVICTED\r"
                .to_vec(),
        })
        .unwrap();
    wait_match(&ctrl_client, pane, "RING_EVICTED");

    let mut c1_evicted = RawDelta::hello(&env, &[CAP_DELTA_ATTACH, CAP_DEFLATE, CAP_DEFLATE_V2]);
    c1_evicted
        .request(Request::SubscribeSince {
            pane,
            since_seq: seq_before_evict,
        })
        .unwrap();
    let mut evict_term = TrackedTerm::new(size);
    evict_term.drain_until(&mut c1_evicted, pane, |t| {
        (t.saw_attach >= 1 || t.saw_attach_chunk >= 1) && t.seq.is_some()
    });
    assert!(
        evict_term.term.screen_text().contains("RING_EVICTED"),
        "fallback Attach must reflect current pane contents"
    );
    let seq_before_reset = evict_term.seq.unwrap();
    drop(c1_evicted);

    // Reset while disconnected must also force fallback to Event::Attach.
    ctrl_client.request(Request::Reset { pane }).unwrap();
    let mut c1_reset = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    c1_reset
        .request(Request::SubscribeSince {
            pane,
            since_seq: seq_before_reset,
        })
        .unwrap();
    let mut reset_term = TrackedTerm::new(size);
    reset_term.drain_until(&mut c1_reset, pane, |t| {
        t.saw_attach >= 1 && t.seq.is_some()
    });
}

#[test]
fn delta_attach_falls_back_after_sigusr2_upgrade() {
    let env = Env::new("delta-upgrade");
    let daemon = env.start();
    let (client, _) = env.connect();
    let pane = create(&client, &env.dir);
    wait_match(&client, pane, r"\$");

    let size = PaneSize {
        cols: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    };
    let mut c1 = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    c1.request(Request::Subscribe { pane }).unwrap();
    let mut term = TrackedTerm::new(size);
    term.drain_until(&mut c1, pane, |t| t.saw_attach == 1 && t.seq.is_some());
    let pre_upgrade_seq = term.seq.unwrap();
    drop(c1);

    let upgraded = super::workflows_upgrade::upgrade(&env, &daemon, &client);
    wait_match(&upgraded, pane, r"\$");

    let mut c2 = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    c2.request(Request::SubscribeSince {
        pane,
        since_seq: pre_upgrade_seq,
    })
    .unwrap();
    let mut post_term = TrackedTerm::new(size);
    post_term.drain_until(&mut c2, pane, |t| t.saw_attach >= 1 && t.seq.is_some());
}

#[test]
fn delta_attach_works_with_deflate_v1_and_v2() {
    let env = Env::new("delta-deflate");
    let _daemon = env.start();
    let (ctrl_client, _) = env.connect();
    let pane = create(&ctrl_client, &env.dir);
    wait_match(&ctrl_client, pane, r"\$");

    let size = PaneSize {
        cols: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    };
    let mut c1 = RawDelta::hello(&env, &[CAP_DELTA_ATTACH, CAP_DEFLATE, CAP_DEFLATE_V2]);
    c1.request(Request::Subscribe { pane }).unwrap();
    let mut term = TrackedTerm::new(size);
    term.drain_until(&mut c1, pane, |t| t.saw_attach == 1 && t.seq.is_some());
    let saved_seq = term.seq.unwrap();
    drop(c1);

    ctrl_client
        .request(Request::Input {
            pane,
            data: b"yes compressible-delta-line | head -n 120; printf 'DEFLATE_%s\\n' DONE\r"
                .to_vec(),
        })
        .unwrap();
    wait_match(&ctrl_client, pane, "DEFLATE_DONE");

    let mut c2 = RawDelta::hello(&env, &[CAP_DELTA_ATTACH, CAP_DEFLATE, CAP_DEFLATE_V2]);
    term.saw_attach = 0;
    term.saw_delta = 0;
    term.saw_deflated_delta = 0;
    c2.request(Request::SubscribeSince {
        pane,
        since_seq: saved_seq,
    })
    .unwrap();
    term.drain_until(&mut c2, pane, |t| {
        t.term.screen_text().contains("DEFLATE_DONE")
    });
    assert_eq!(term.saw_attach, 0);
    assert!(term.saw_deflated_delta >= 1, "expected deflated AttachDelta");
}

#[test]
fn subscribe_since_without_cap_delta_attach_falls_back_to_full_attach() {
    let env = Env::new("delta-no-cap");
    let _daemon = env.start();
    let (ctrl_client, _) = env.connect();
    let pane = create(&ctrl_client, &env.dir);
    wait_match(&ctrl_client, pane, r"\$");

    let size = PaneSize {
        cols: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    };

    // Obtain a valid retained ring sequence via a CAP_DELTA_ATTACH client.
    let mut ctrl = RawDelta::hello(&env, &[CAP_DELTA_ATTACH]);
    ctrl.request(Request::Subscribe { pane }).unwrap();
    let mut ctrl_term = TrackedTerm::new(size);
    ctrl_term.drain_until(&mut ctrl, pane, |t| t.saw_attach == 1 && t.seq.is_some());
    let saved_seq = ctrl_term.seq.unwrap();

    // Emit output so st.ring.delta_since(saved_seq) would succeed if capability were ignored.
    ctrl.request(Request::Input {
        pane,
        data: b"printf 'NO_CAP_%s\\n' OUTPUT\r".to_vec(),
    })
    .unwrap();
    ctrl_term.drain_until(&mut ctrl, pane, |t| {
        t.term.screen_text().contains("NO_CAP_OUTPUT")
    });

    // A client that did NOT negotiate CAP_DELTA_ATTACH sending SubscribeSince
    // must receive Event::Attach and zero Event::AttachDelta frames.
    let mut legacy = RawDelta::hello(&env, &[]);
    legacy
        .request(Request::SubscribeSince {
            pane,
            since_seq: saved_seq,
        })
        .unwrap();

    let mut saw_attach = 0usize;
    let mut legacy_term = Terminal::new(size, EngineConfig::default());
    legacy_term.set_reads_media(false);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(saw_attach >= 1 && legacy_term.screen_text().contains("NO_CAP_OUTPUT")) {
        let (_, ev) = legacy
            .next_event_until(deadline)
            .expect("timed out waiting for Attach");
        match ev {
            Event::Attach {
                pane: p,
                size: sz,
                state,
            } if p == pane => {
                saw_attach += 1;
                legacy_term = Terminal::new(sz, EngineConfig::default());
                legacy_term.set_reads_media(false);
                legacy_term.replay(&state);
            }
            Event::AttachDelta { pane: p, .. } if p == pane => {
                panic!("client without CAP_DELTA_ATTACH received Event::AttachDelta");
            }
            Event::Output { pane: p, data } if p == pane => {
                legacy_term.advance(&data);
            }
            _ => {}
        }
    }

    // Verify subsequent live output emits no Event::AttachDelta either.
    ctrl.request(Request::Input {
        pane,
        data: b"printf 'NO_CAP_%s\\n' LIVE\r".to_vec(),
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !legacy_term.screen_text().contains("NO_CAP_LIVE") {
        let (_, ev) = legacy
            .next_event_until(deadline)
            .expect("timed out waiting for live output");
        match ev {
            Event::AttachDelta { pane: p, .. } if p == pane => {
                panic!("client without CAP_DELTA_ATTACH received Event::AttachDelta");
            }
            Event::Output { pane: p, data } if p == pane => {
                legacy_term.advance(&data);
            }
            _ => {}
        }
    }

    assert_eq!(saw_attach, 1, "expected full Event::Attach fallback");
}
