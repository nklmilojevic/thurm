use std::time::{Duration, Instant};

use ocb3::aead::{Aead, KeyInit};

use crate::bootstrap::{self, BootstrapError, Connect, Options};
use crate::crypto::{Crypto, NO_TIMESTAMP, Packet, TO_CLIENT, parse_key};
use crate::fragment::{Assembly, MAX_FRAGMENT, OVERHEAD, split};
use crate::ssp::{ACK_DELAY, Apply, Engine, HEARTBEAT, MIN_RTO, SHUTDOWN};
use crate::wire::{self, HostEvent, Instruction, UserEvent};
use crate::{Error, MoshEvent, MoshSession, Status};

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn ocb_matches_rfc_7253() {
    // RFC 7253 appendix A, the first two samples (AES-128, 96-bit nonce, 128-bit tag).
    let key: [u8; 16] = hex("000102030405060708090A0B0C0D0E0F").try_into().unwrap();
    let cipher = ocb3::Ocb3::<aes::Aes128>::new(&key.into());
    let nonce: [u8; 12] = hex("BBAA99887766554433221100").try_into().unwrap();
    let out = cipher.encrypt(&nonce.into(), b"".as_slice()).unwrap();
    assert_eq!(out, hex("785407BFFFC8AD9EDCC5520AC9111EE6"));
}

fn packet(seq: u64, payload: &[u8]) -> Packet {
    Packet {
        seq,
        timestamp: 1234,
        timestamp_reply: NO_TIMESTAMP,
        payload: payload.to_vec(),
    }
}

#[test]
fn datagrams_round_trip_and_check_their_direction() {
    let c = Crypto::new(&[9; 16]);
    let d = c.seal(TO_CLIENT, &packet(42, b"hello"));
    assert_eq!(&d[..8], &(TO_CLIENT | 42).to_be_bytes());
    assert_eq!(c.open(TO_CLIENT, &d).unwrap(), packet(42, b"hello"));
    assert_eq!(c.open(0, &d), Err(Error::Packet("wrong direction")));
    let mut tampered = d.clone();
    *tampered.last_mut().unwrap() ^= 1;
    assert_eq!(
        c.open(TO_CLIENT, &tampered),
        Err(Error::Packet("does not decrypt"))
    );
    assert!(Crypto::new(&[8; 16]).open(TO_CLIENT, &d).is_err());
    assert_eq!(c.open(0, &d[..10]), Err(Error::Packet("too short")));
}

#[test]
fn session_keys_are_unpadded_base64() {
    assert_eq!(parse_key("AAAAAAAAAAAAAAAAAAAAAA").unwrap(), [0; 16]);
    assert_eq!(parse_key("/////////////////////w").unwrap(), [0xff; 16]);
    assert!(parse_key("AAAA").is_err());
    assert!(parse_key("not base64 at all!!!!!").is_err());
}

#[test]
fn fragments_reassemble_in_any_order() {
    let data: Vec<u8> = (0..MAX_FRAGMENT * 2 + 7).map(|i| i as u8).collect();
    let frags = split(5, &data);
    assert_eq!(frags.len(), 3);
    assert_eq!(&frags[2][8..10], &(0x8002u16).to_be_bytes());
    let mut a = Assembly::default();
    assert_eq!(a.add(&frags[2]).unwrap(), None);
    assert_eq!(a.add(&frags[0]).unwrap(), None);
    assert_eq!(a.add(&frags[0]).unwrap(), None);
    assert_eq!(a.add(&frags[1]).unwrap(), Some(data));
    // A newer instruction drops a partial older one.
    let older = split(6, &[1; MAX_FRAGMENT + 1]);
    let newer = split(7, b"x");
    assert_eq!(a.add(&older[0]).unwrap(), None);
    assert_eq!(a.add(&newer[0]).unwrap(), Some(b"x".to_vec()));
    assert_eq!(split(8, b"")[0], [0, 0, 0, 0, 0, 0, 0, 8, 0x80, 0]);
}

#[test]
fn late_fragments_of_an_older_instruction_are_dropped() {
    let older = split(6, &[1; MAX_FRAGMENT + 1]);
    let newer: Vec<u8> = (0..MAX_FRAGMENT + 5).map(|i| i as u8).collect();
    let parts = split(7, &newer);
    let mut a = Assembly::default();
    assert_eq!(a.add(&parts[0]).unwrap(), None);
    // Reordered: a part of instruction 6 between the two of instruction 7.
    assert_eq!(a.add(&older[1]).unwrap(), None);
    assert_eq!(a.add(&parts[1]).unwrap(), Some(newer));
}

#[test]
fn datagrams_fit_the_ipv6_minimum_mtu() {
    let full = split(1, &[7; MAX_FRAGMENT]).remove(0);
    let datagram = Crypto::new(&[1; 16]).seal(0, &packet(1, &full));
    assert_eq!(datagram.len(), MAX_FRAGMENT + OVERHEAD);
    // IPv6 and UDP headers, and room for extension headers and tunnels.
    assert!(datagram.len() + 48 + 128 <= 1280, "{}", datagram.len());
}

#[test]
fn a_host_ending_the_session_is_acknowledged_at_once() {
    let t0 = Instant::now();
    let mut e = Engine::new(t0);
    e.poll(t0);
    e.receive(t0, host(0, 1, 0, 0, b"screen")).unwrap();
    assert!(!e.shut_down());
    e.receive(t0, host(1, SHUTDOWN, 0, 0, b""))
        .unwrap()
        .unwrap();
    assert!(e.shut_down());
    assert_eq!(e.next_deadline(t0), t0);
    assert_eq!(e.poll(t0).unwrap().ack_num, SHUTDOWN);
}

#[test]
fn instructions_encode_as_protobuf() {
    let i = Instruction {
        protocol_version: 2,
        old_num: 1,
        new_num: 300,
        ack_num: 4,
        throwaway_num: 1,
        diff: b"hi".to_vec(),
    };
    let bytes = i.encode();
    assert_eq!(
        bytes,
        [
            0x08, 2, 0x10, 1, 0x18, 0xac, 0x02, 0x20, 4, 0x28, 1, 0x32, 2, b'h', b'i'
        ]
    );
    assert_eq!(Instruction::decode(&bytes).unwrap(), i);
    // Unknown fields (chaff, 7) are skipped.
    let mut with_chaff = bytes.clone();
    with_chaff.extend([0x3a, 3, 1, 2, 3]);
    assert_eq!(Instruction::decode(&with_chaff).unwrap(), i);
    assert!(Instruction::decode(&[0x32, 5, 1]).is_err());
}

#[test]
fn user_messages_carry_keys_and_resizes() {
    assert_eq!(
        wire::encode_user(&[UserEvent::Keys(b"a".to_vec())]),
        [0x0a, 5, 0x12, 3, 0x22, 1, b'a']
    );
    assert_eq!(
        wire::encode_user(&[UserEvent::Resize {
            width: 80,
            height: 24
        }]),
        [0x0a, 6, 0x1a, 4, 0x28, 80, 0x30, 24]
    );
}

#[test]
fn host_messages_carry_bytes_and_echo_acks() {
    let msg = [
        0x0a, 7, 0x12, 5, 0x22, 3, b'a', b'b', b'c', //
        0x0a, 4, 0x3a, 2, 0x40, 7, //
        0x0a, 6, 0x1a, 4, 0x28, 100, 0x30, 30,
    ];
    assert_eq!(
        wire::decode_host(&msg).unwrap(),
        [
            HostEvent::Bytes(b"abc".to_vec()),
            HostEvent::EchoAck(7),
            HostEvent::Resize {
                width: 100,
                height: 30
            }
        ]
    );
}

#[test]
fn instructions_are_zlib_compressed() {
    let data = vec![b'z'; 10_000];
    let packed = wire::compress(&data);
    assert!(packed.len() < 200);
    assert_eq!(packed[0], 0x78, "a zlib header");
    assert_eq!(wire::decompress(&packed).unwrap(), data);
    assert!(wire::decompress(b"not zlib").is_err());
}

fn host(old: u64, new: u64, ack: u64, throwaway: u64, diff: &[u8]) -> Instruction {
    Instruction {
        protocol_version: 2,
        old_num: old,
        new_num: new,
        ack_num: ack,
        throwaway_num: throwaway,
        diff: diff.to_vec(),
    }
}

fn keys(diff: &[u8]) -> Vec<UserEvent> {
    // Decode a user message back, for the assertions.
    let mut events = Vec::new();
    let mut rest = diff;
    while !rest.is_empty() {
        let len = rest[1] as usize;
        let inner = &rest[2..2 + len];
        match inner[0] {
            0x12 => events.push(UserEvent::Keys(inner[4..].to_vec())),
            0x1a => events.push(UserEvent::Resize {
                width: inner[3] as u16,
                height: inner[5] as u16,
            }),
            _ => panic!("{inner:?}"),
        }
        rest = &rest[2 + len..];
    }
    events
}

#[test]
fn sends_input_and_resends_it_until_acknowledged() {
    let t0 = Instant::now();
    let mut e = Engine::new(t0);
    e.push(UserEvent::Resize {
        width: 80,
        height: 24,
    });
    let first = e.poll(t0).unwrap();
    assert_eq!((first.old_num, first.new_num, first.ack_num), (0, 1, 0));
    assert_eq!(
        keys(&first.diff),
        [UserEvent::Resize {
            width: 80,
            height: 24
        }]
    );
    assert_eq!(e.poll(t0), None);
    assert_eq!(e.next_deadline(t0), t0 + MIN_RTO);
    // Not acknowledged: sent again, as a new state from the same base.
    let again = e.poll(t0 + MIN_RTO).unwrap();
    assert_eq!((again.old_num, again.new_num), (0, 2));
    assert_eq!(again.diff, first.diff);
    // Backs off.
    assert_eq!(e.poll(t0 + MIN_RTO * 2), None);
    // The host acknowledges state 2: new input diffs from there.
    e.receive(t0 + MIN_RTO * 2, host(0, 0, 2, 0, b"")).unwrap();
    e.push(UserEvent::Keys(b"l".to_vec()));
    e.push(UserEvent::Keys(b"s".to_vec()));
    let next = e.poll(t0 + MIN_RTO * 2).unwrap();
    assert_eq!((next.old_num, next.new_num, next.throwaway_num), (2, 3, 2));
    assert_eq!(keys(&next.diff), [UserEvent::Keys(b"ls".to_vec())]);
}

#[test]
fn heartbeats_are_new_empty_states() {
    let t0 = Instant::now();
    let mut e = Engine::new(t0);
    let hello = e.poll(t0).unwrap();
    assert_eq!((hello.old_num, hello.new_num, hello.diff.len()), (0, 1, 0));
    e.receive(t0, host(0, 0, 1, 0, b"")).unwrap();
    assert_eq!(e.poll(t0 + HEARTBEAT / 2), None);
    let beat = e.poll(t0 + HEARTBEAT).unwrap();
    assert_eq!((beat.old_num, beat.new_num, beat.diff.len()), (1, 2, 0));
}

#[test]
fn applies_host_diffs_and_acknowledges_them() {
    let t0 = Instant::now();
    let mut e = Engine::new(t0);
    e.poll(t0);
    let a = e.receive(t0, host(0, 1, 0, 0, b"screen")).unwrap();
    assert_eq!(
        a,
        Some(Apply {
            old_num: 0,
            new_num: 1,
            diff: b"screen".to_vec(),
            oldest: 0
        })
    );
    // A duplicate, and one based on a state never received, change nothing.
    assert_eq!(e.receive(t0, host(0, 1, 0, 0, b"screen")).unwrap(), None);
    assert_eq!(e.receive(t0, host(5, 6, 0, 0, b"x")).unwrap(), None);
    // The ack goes out shortly, carrying the newest state.
    assert_eq!(e.next_deadline(t0), t0 + ACK_DELAY);
    let ack = e.poll(t0 + ACK_DELAY).unwrap();
    assert_eq!(ack.ack_num, 1);
    assert_eq!(e.take_snapshot_due(), Some(1));
    assert_eq!(e.take_snapshot_due(), None);
    // The host may diff from an older state we acknowledged: applied, from its snapshot.
    e.receive(t0, host(1, 2, 0, 0, b"two")).unwrap();
    let b = e.receive(t0, host(1, 3, 0, 1, b"three")).unwrap().unwrap();
    assert_eq!((b.old_num, b.new_num, b.oldest), (1, 3, 1));
    // Not from one shown but never acknowledged (no snapshot of it).
    e.receive(t0, host(3, 4, 0, 1, b"four")).unwrap();
    assert_eq!(e.receive(t0, host(3, 5, 0, 1, b"five")).unwrap(), None);
    // An older state than shown is dropped.
    assert_eq!(e.receive(t0, host(1, 2, 0, 1, b"two")).unwrap(), None);
    assert!(
        e.receive(
            t0,
            Instruction {
                protocol_version: 3,
                ..host(3, 4, 0, 0, b"")
            }
        )
        .is_err()
    );
}

#[test]
fn bootstrap_reads_mosh_connect() {
    let exec = |line: &str| {
        assert!(
            line.starts_with(
                "\"$SHELL\" -lc \"env MOSH_SERVER_NETWORK_TMOUT=259200 mosh-server new -s -c 256 "
            ),
            "{line}"
        );
        assert!(line.ends_with(" -p 60001:60010\""), "{line}");
        Ok((
            Some(0),
            "\r\nMOSH CONNECT 60004 AAAAAAAAAAAAAAAAAAAAAA\r\n\nmosh-server (mosh 1.4.0)\n\
             [mosh-server detached, pid = 4242]\n"
                .into(),
        ))
    };
    let opts = Options {
        server: None,
        ports: Some("60001:60010".into()),
    };
    assert_eq!(
        bootstrap::start(&exec, &opts).unwrap(),
        Connect {
            port: 60004,
            key: [0; 16],
            pid: Some(4242)
        }
    );
}

#[test]
fn bootstrap_tries_the_usual_places_then_says_how_to_install() {
    let tried = std::sync::Mutex::new(Vec::new());
    let exec = |line: &str| {
        tried.lock().unwrap().push(line.to_owned());
        if line.starts_with("uname") {
            return Ok((
                Some(0),
                "Linux\nNAME=\"Ubuntu\"\nID=ubuntu\nID_LIKE=debian\n".into(),
            ));
        }
        Ok((Some(127), "sh: mosh-server: command not found".into()))
    };
    let err = bootstrap::start(&exec, &Options::default()).unwrap_err();
    assert_eq!(
        err,
        BootstrapError::NotFound {
            hint: Some("sudo apt install mosh".into())
        }
    );
    let tried = tried.into_inner().unwrap();
    assert!(
        tried[1].contains("/opt/homebrew/bin/mosh-server new"),
        "{tried:?}"
    );
    assert_eq!(tried.len(), 7, "{tried:?}");
}

#[test]
fn bootstrap_retries_with_another_locale() {
    let exec = |line: &str| {
        if line.contains("LANG=en_US.UTF-8") {
            Ok((Some(1), "mosh-server needs a UTF-8 native locale to run.\nUnfortunately, the local environment ([no charset variables]) specifies\nthe character set \"US-ASCII\",".into()))
        } else {
            Ok((Some(0), "MOSH CONNECT 60001 AAAAAAAAAAAAAAAAAAAAAA".into()))
        }
    };
    assert_eq!(
        bootstrap::start(&exec, &Options::default()).unwrap().port,
        60001
    );
}

#[test]
fn bootstrap_refuses_what_the_command_line_cant_carry() {
    let exec = |_: &str| -> bootstrap::ExecResult { panic!("ran") };
    for opts in [
        Options {
            server: Some("/opt/mosh server".into()),
            ports: None,
        },
        Options {
            server: Some("mosh-server; rm -rf ~".into()),
            ports: None,
        },
        Options {
            server: None,
            ports: Some("60000-61000 $(x)".into()),
        },
    ] {
        assert!(matches!(
            bootstrap::start(&exec, &opts),
            Err(BootstrapError::Invalid(_))
        ));
    }
}

#[test]
fn install_hints_follow_the_system() {
    assert_eq!(
        bootstrap::install_hint("Darwin", "").as_deref(),
        Some("brew install mosh")
    );
    assert_eq!(
        bootstrap::install_hint("Linux", "ID=\"rocky\"\nID_LIKE=\"rhel centos fedora\"").as_deref(),
        Some("sudo dnf install mosh")
    );
    assert_eq!(
        bootstrap::install_hint("Linux", "ID=arch").as_deref(),
        Some("sudo pacman -S mosh")
    );
    assert_eq!(bootstrap::install_hint("Plan9", ""), None);
}

/// Against the real `mosh-server` on this machine, when there is one.
#[test]
fn talks_to_a_real_mosh_server() {
    use std::process::Command;
    let Ok(out) = Command::new("mosh-server")
        .args([
            "new",
            "-i",
            "127.0.0.1",
            "-c",
            "256",
            "-l",
            "LANG=en_US.UTF-8",
            "--",
            "/bin/sh",
        ])
        .env("LANG", "en_US.UTF-8")
        .output()
    else {
        eprintln!("no mosh-server here; skipped");
        return;
    };
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let connect = bootstrap::parse_connect(&text)
        .unwrap_or_else(|| panic!("no MOSH CONNECT in: {text}"))
        .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let session = MoshSession::start(
        rt.handle(),
        format!("127.0.0.1:{}", connect.port).parse().unwrap(),
        connect.key,
        (80, 24),
        move |ev| {
            let _ = tx.send(ev);
        },
    )
    .unwrap();
    session.send_keys(b"echo thurm-$((6*7))\r");
    let deadline = Instant::now() + Duration::from_secs(10);
    let (mut screen, mut connected, mut num) = (Vec::new(), false, 0);
    while !String::from_utf8_lossy(&screen).contains("thurm-42") {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(MoshEvent::Status(Status::Connected)) => connected = true,
            Ok(MoshEvent::Status(_) | MoshEvent::Snapshot { .. }) => {}
            Ok(MoshEvent::Ended) => panic!("ended early"),
            Ok(MoshEvent::Screen {
                old_num,
                new_num,
                bytes,
                ..
            }) => {
                assert!(
                    new_num > num && old_num <= num,
                    "{old_num} -> {new_num} after {num}"
                );
                num = new_num;
                screen.extend(bytes);
            }
            Err(_) => panic!(
                "no thurm-42 on the screen: {:?}",
                String::from_utf8_lossy(&screen)
            ),
        }
    }
    assert!(connected);
    // Survives a move to another socket.
    session.wake();
    session.send_keys(b"echo moved-$((2*3))\r");
    let mut after = Vec::new();
    while !String::from_utf8_lossy(&after).contains("moved-6") {
        let left = deadline.saturating_duration_since(Instant::now()) + Duration::from_secs(5);
        if let MoshEvent::Screen { bytes, .. } =
            rx.recv_timeout(left).expect("nothing after the move")
        {
            after.extend(bytes);
        }
    }
    // The shell exits: the server says so, and goes once acknowledged.
    session.send_keys(b"exit\r");
    loop {
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(MoshEvent::Ended) => break,
            Ok(_) => {}
            Err(_) => panic!("no end after exit"),
        }
    }
}

/// A fake server on a local socket: what the client shows for what it sends.
#[test]
fn only_a_valid_instruction_counts_as_connected() {
    let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let key = [3u8; 16];
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let _session = MoshSession::start(
        rt.handle(),
        server.local_addr().unwrap(),
        key,
        (80, 24),
        move |ev| {
            let _ = tx.send(ev);
        },
    )
    .unwrap();
    let mut buf = [0u8; 2048];
    let (_, client) = server.recv_from(&mut buf).unwrap();
    let crypto = Crypto::new(&key);
    let send = |seq: u64, payload: &[u8]| {
        let frag = split(seq, payload).remove(0);
        server
            .send_to(&crypto.seal(TO_CLIENT, &packet(seq, &frag)), client)
            .unwrap();
    };
    let connected = |within: Duration| {
        let deadline = Instant::now() + within;
        while let Ok(ev) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            if ev == MoshEvent::Status(Status::Connected) {
                return true;
            }
        }
        false
    };
    // Authenticated, but not zlib.
    send(1, b"not an instruction");
    assert!(!connected(Duration::from_millis(400)));
    let inst = host(0, 1, 0, 0, b"");
    send(2, &wire::compress(&inst.encode()));
    assert!(connected(Duration::from_secs(5)));
}

#[test]
fn a_client_ending_the_session_resends_shutdown_until_acknowledged() {
    let t0 = Instant::now();
    let mut e = Engine::new(t0);
    e.poll(t0);
    e.receive(t0, host(0, 1, 1, 0, b"screen")).unwrap();
    e.push(UserEvent::Keys(b"q".to_vec()));
    e.start_shutdown();
    assert_eq!(e.next_deadline(t0), t0);
    let bye = e.poll(t0).unwrap();
    assert_eq!((bye.old_num, bye.new_num, bye.ack_num), (1, SHUTDOWN, 1));
    assert_eq!(keys(&bye.diff), [UserEvent::Keys(b"q".to_vec())]);
    assert!(!e.shutdown_acked());
    // Not acknowledged: resent on the retransmission timer, not just the heartbeat.
    assert_eq!(e.poll(t0), None);
    assert_eq!(e.next_deadline(t0), t0 + MIN_RTO);
    let again = e.poll(t0 + MIN_RTO).unwrap();
    assert_eq!((again.old_num, again.new_num), (1, SHUTDOWN));
    // The host acknowledges it (and exits).
    e.receive(t0 + MIN_RTO, host(1, 1, SHUTDOWN, 0, b""))
        .unwrap();
    assert!(e.shutdown_acked());
}

/// What a fake host gets from the client, decoded.
fn client_instruction(crypto: &Crypto, datagram: &[u8]) -> Instruction {
    let packet = crypto.open(0, datagram).unwrap();
    let mut assembly = Assembly::default();
    let whole = assembly.add(&packet.payload).unwrap().unwrap();
    Instruction::decode(&wire::decompress(&whole).unwrap()).unwrap()
}

/// Closing asks the host to end; the session's driver goes once the host acknowledges, and
/// gives up after `CLOSE_WAIT` when it never does.
#[test]
fn closing_ends_the_host_side_then_the_driver() {
    for acknowledge in [true, false] {
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let key = [5u8; 16];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let session =
            MoshSession::start(rt.handle(), server.local_addr().unwrap(), key, (80, 24), |_| {})
                .unwrap();
        let crypto = Crypto::new(&key);
        let mut buf = [0u8; 2048];
        let (n, client) = server.recv_from(&mut buf).unwrap();
        let hello = client_instruction(&crypto, &buf[..n]);
        let reply = |seq: u64, inst: &Instruction| {
            let frag = split(seq, &wire::compress(&inst.encode())).remove(0);
            server
                .send_to(&crypto.seal(TO_CLIENT, &packet(seq, &frag)), client)
                .unwrap();
        };
        reply(1, &host(0, 1, hello.new_num, 0, b"screen"));
        // The client has the screen once it acknowledges it.
        loop {
            let (n, _) = server.recv_from(&mut buf).expect("an ack of the screen");
            if client_instruction(&crypto, &buf[..n]).ack_num == 1 {
                break;
            }
        }

        let closed = Instant::now();
        session.close();
        let bye = loop {
            let (n, _) = server.recv_from(&mut buf).expect("a shutdown state");
            let inst = client_instruction(&crypto, &buf[..n]);
            if inst.new_num == SHUTDOWN {
                break inst;
            }
        };
        assert_eq!(bye.ack_num, 1);
        if acknowledge {
            reply(2, &host(1, 1, SHUTDOWN, 0, b""));
        }
        let deadline = Instant::now() + crate::session::CLOSE_WAIT + Duration::from_secs(2);
        while rt.metrics().num_alive_tasks() > 0 {
            assert!(Instant::now() < deadline, "the driver outlived the close");
            std::thread::sleep(Duration::from_millis(10));
        }
        let took = closed.elapsed();
        if acknowledge {
            assert!(took < crate::session::CLOSE_WAIT, "{took:?}");
        } else {
            assert!(took >= crate::session::CLOSE_WAIT, "{took:?}");
        }
    }
}

/// Against the real `mosh-server`, when there is one: closing the session ends the server (and
/// its shell) without anything else signalling it.
#[test]
fn closing_ends_a_real_mosh_server() {
    use std::process::Command;
    let Ok(out) = Command::new("mosh-server")
        .args(["new", "-i", "127.0.0.1", "-c", "256", "-l", "LANG=en_US.UTF-8", "--", "/bin/sh"])
        .env("LANG", "en_US.UTF-8")
        .output()
    else {
        eprintln!("no mosh-server here; skipped");
        return;
    };
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let connect = bootstrap::parse_connect(&text)
        .unwrap_or_else(|| panic!("no MOSH CONNECT in: {text}"))
        .unwrap();
    let pid: u32 = text
        .split("pid = ")
        .nth(1)
        .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no pid in: {text}"));
    let alive = || {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|s| s.success())
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let session = MoshSession::start(
        rt.handle(),
        format!("127.0.0.1:{}", connect.port).parse().unwrap(),
        connect.key,
        (80, 24),
        move |ev| {
            let _ = tx.send(ev);
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(MoshEvent::Status(Status::Connected)) => break,
            Ok(_) => {}
            Err(_) => panic!("never connected"),
        }
    }
    assert!(alive());
    session.close();
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive() {
        assert!(Instant::now() < deadline, "mosh-server {pid} still runs after close");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn make_wg_server_and_client(
) -> (
    std::sync::Arc<thurm_wg::WgServer>,
    std::sync::Arc<thurm_wg::WgTunnel>,
    thurm_wg::SecretKey,
) {
    use thurm_wg::{
        IpCidr, SecretKey, WgConfig, WgEndpoint, WgListenConfig, WgListenPeerConfig, WgPeerConfig,
        WgServer, WgTunnel,
    };

    let srv_key = SecretKey::generate();
    let srv_pub = srv_key.public_key();
    let c1_key = SecretKey::generate();
    let c1_pub = c1_key.public_key();
    let c2_key = SecretKey::generate();
    let c2_pub = c2_key.public_key();

    let probe = std::net::UdpSocket::bind("127.0.0.1:0").expect("probe udp port");
    let listen_addr = probe.local_addr().unwrap();
    drop(probe);

    let server = std::sync::Arc::new(
        WgServer::listen(WgListenConfig {
            private_key: srv_key,
            addresses: vec!["10.66.66.1/24".parse::<IpCidr>().unwrap()],
            listen_addr,
            mtu: 1280,
            peers: vec![
                WgListenPeerConfig {
                    name: Some("peer-1".into()),
                    public_key: c1_pub,
                    preshared_key: None,
                    allowed_ips: vec!["10.66.66.2/32".parse::<IpCidr>().unwrap()],
                },
                WgListenPeerConfig {
                    name: Some("peer-2".into()),
                    public_key: c2_pub,
                    preshared_key: None,
                    allowed_ips: vec!["10.66.66.3/32".parse::<IpCidr>().unwrap()],
                },
            ],
        })
        .expect("start WgServer"),
    );

    let client_1 = std::sync::Arc::new(
        WgTunnel::connect(WgConfig {
            private_key: c1_key,
            addresses: vec!["10.66.66.2/24".parse::<IpCidr>().unwrap()],
            mtu: 1280,
            dns: vec![],
            peer: WgPeerConfig {
                public_key: srv_pub,
                preshared_key: None,
                endpoint: WgEndpoint::Ip(server.local_udp_addr()),
                allowed_ips: vec!["10.66.66.1/32".parse::<IpCidr>().unwrap()],
                persistent_keepalive: None,
            },
        })
        .expect("connect WgTunnel 1"),
    );

    (server, client_1, c2_key)
}

fn wg_host_inst(old_num: u64, new_num: u64, ack_num: u64, diff: &[u8]) -> Instruction {
    let mut host_bytes = Vec::new();
    if !diff.is_empty() {
        assert!(diff.len() < 120);
        let inner_len = 2 + diff.len() as u8;
        let outer_len = 2 + inner_len;
        host_bytes.extend_from_slice(&[
            0x0a,
            outer_len,
            0x12,
            inner_len,
            0x22,
            diff.len() as u8,
        ]);
        host_bytes.extend_from_slice(diff);
    }
    Instruction {
        protocol_version: wire::PROTOCOL_VERSION,
        old_num,
        new_num,
        ack_num,
        throwaway_num: 0,
        diff: host_bytes,
    }
}

#[test]
fn start_wg_rejects_disallowed_ip_and_closed_tunnel() {
    let (_server, client_1, _c2_key) = make_wg_server_and_client();
    let rt = tokio::runtime::Runtime::new().unwrap();

    // Outside AllowedIPs fails closed immediately.
    let err = MoshSession::start_wg(
        rt.handle(),
        std::sync::Arc::clone(&client_1),
        "8.8.8.8:60001".parse().unwrap(),
        [1u8; 16],
        (80, 24),
        |_| {},
    )
    .err()
    .expect("disallowed IP must fail closed");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    // Closed tunnel fails closed.
    client_1.shutdown();
    let deadline = Instant::now() + Duration::from_secs(2);
    while client_1.is_alive() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!client_1.is_alive());
    assert!(
        MoshSession::start_wg(
            rt.handle(),
            client_1,
            "10.66.66.1:60001".parse().unwrap(),
            [1u8; 16],
            (80, 24),
            |_| {},
        )
        .is_err()
    );
}

#[test]
fn start_wg_wake_and_wake_wg_preserve_replay_window_and_ssp_state() {
    use thurm_wg::{IpCidr, WgConfig, WgEndpoint, WgPeerConfig, WgTunnel};

    let (server, client_1, c2_key) = make_wg_server_and_client();
    let srv_pub = server.config().private_key.public_key();
    let server_udp = server.bind_udp().expect("bind server udp");
    let server_addr = std::net::SocketAddr::new(
        "10.66.66.1".parse().unwrap(),
        server_udp.local_addr().unwrap().port(),
    );

    let key = [17u8; 16];
    let crypto = Crypto::new(&key);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (ev_tx, ev_rx) = std::sync::mpsc::channel();
    let session = MoshSession::start_wg(
        rt.handle(),
        std::sync::Arc::clone(&client_1),
        server_addr,
        key,
        (80, 24),
        move |ev| {
            let _ = ev_tx.send(ev);
        },
    )
    .expect("start_wg");

    let recv_timeout = |sock: &thurm_wg::WgUdpSocket| -> (Vec<u8>, std::net::SocketAddr) {
        rt.block_on(async {
            let mut buf = [0u8; 4096];
            let (n, src) = tokio::time::timeout(Duration::from_secs(5), sock.recv_from(&mut buf))
                .await
                .expect("timed out waiting for WG UDP datagram")
                .expect("recv_from");
            (buf[..n].to_vec(), src)
        })
    };
    let send_to = |sock: &thurm_wg::WgUdpSocket, data: &[u8], dst: std::net::SocketAddr| {
        rt.block_on(async {
            sock.send_to(data, dst).await.expect("send_to");
        });
    };

    let (hello_bytes, client_addr_1) = recv_timeout(&server_udp);
    assert_eq!(client_addr_1.ip(), "10.66.66.2".parse::<std::net::IpAddr>().unwrap());
    let hello = client_instruction(&crypto, &hello_bytes);

    let mk_dgram = |seq: u64, ts: u16, inst: &Instruction| -> Vec<u8> {
        let frag = split(seq, &wire::compress(&inst.encode())).remove(0);
        crypto.seal(
            TO_CLIENT,
            &Packet {
                seq,
                timestamp: ts,
                timestamp_reply: NO_TIMESTAMP,
                payload: frag,
            },
        )
    };

    // seq=1, ts=4242 -> Screen(0 -> 1, "wg-one")
    let d1 = mk_dgram(1, 4242, &wg_host_inst(0, 1, hello.new_num, b"wg-one"));
    send_to(&server_udp, &d1, client_addr_1);
    loop {
        if let MoshEvent::Screen { new_num: 1, bytes, .. } =
            ev_rx.recv_timeout(Duration::from_secs(3)).unwrap()
        {
            assert_eq!(bytes, b"wg-one");
            break;
        }
    }

    // seq=2, ts=5555 -> Screen(1 -> 2, "wg-two")
    let d2 = mk_dgram(2, 5555, &wg_host_inst(1, 2, hello.new_num, b"wg-two"));
    send_to(&server_udp, &d2, client_addr_1);
    loop {
        if let MoshEvent::Screen { new_num: 2, bytes, .. } =
            ev_rx.recv_timeout(Duration::from_secs(3)).unwrap()
        {
            assert_eq!(bytes, b"wg-two");
            break;
        }
    }

    // 1. session.wake() opens a fresh WgUdpSocket (new ephemeral port inside smoltcp) on client_1.
    session.wake();
    let client_addr_2 = loop {
        let (pkt_bytes, src) = recv_timeout(&server_udp);
        let pkt = crypto.open(0, &pkt_bytes).unwrap();
        if src != client_addr_1 {
            assert_eq!(src.ip(), client_addr_1.ip());
            assert_ne!(pkt.timestamp_reply, NO_TIMESTAMP);
            assert!(
                pkt.timestamp_reply.wrapping_sub(5555) < 2000,
                "unexpected ts reply after wake(): {}",
                pkt.timestamp_reply
            );
            break src;
        }
    };

    // Replay d1 and d2 to the new WgUdpSocket: both must be dropped without touching ts or emitting Screen!
    send_to(&server_udp, &d1, client_addr_2);
    send_to(&server_udp, &d2, client_addr_2);
    std::thread::sleep(Duration::from_millis(50));

    // wake_at with a disallowed IP must fail closed and keep peer_ip() == 10.66.66.1.
    session.wake_at("8.8.8.8".parse().unwrap());
    session.send_keys(b"a");
    loop {
        let (pkt_bytes, src) = recv_timeout(&server_udp);
        if src == client_addr_2 || src.ip() == client_addr_2.ip() {
            let pkt = crypto.open(0, &pkt_bytes).unwrap();
            assert_ne!(pkt.timestamp_reply, NO_TIMESTAMP);
            assert!(
                pkt.timestamp_reply.wrapping_sub(5555) < 2000,
                "replayed packet overwrote server_timestamp: {}",
                pkt.timestamp_reply
            );
            break;
        }
    }
    assert_eq!(session.peer_ip(), "10.66.66.1".parse::<std::net::IpAddr>().unwrap());
    while let Ok(ev) = ev_rx.try_recv() {
        assert!(
            !matches!(ev, MoshEvent::Screen { .. }),
            "replayed datagram emitted screen event: {ev:?}"
        );
    }

    // 2. session.wake_wg(client_2) switches to a brand-new WgTunnel (10.66.66.3) while preserving
    //    ReplayWindow, seq, server_timestamp, and SSP state.
    let client_2 = std::sync::Arc::new(
        WgTunnel::connect(WgConfig {
            private_key: c2_key,
            addresses: vec!["10.66.66.3/24".parse::<IpCidr>().unwrap()],
            mtu: 1280,
            dns: vec![],
            peer: WgPeerConfig {
                public_key: srv_pub,
                preshared_key: None,
                endpoint: WgEndpoint::Ip(server.local_udp_addr()),
                allowed_ips: vec!["10.66.66.1/32".parse::<IpCidr>().unwrap()],
                persistent_keepalive: None,
            },
        })
        .expect("connect WgTunnel 2"),
    );

    session.wake_wg(std::sync::Arc::clone(&client_2));
    let client_addr_3 = loop {
        let (pkt_bytes, src) = recv_timeout(&server_udp);
        let pkt = crypto.open(0, &pkt_bytes).unwrap();
        if src.ip() == "10.66.66.3".parse::<std::net::IpAddr>().unwrap() {
            assert_ne!(pkt.timestamp_reply, NO_TIMESTAMP);
            assert!(
                pkt.timestamp_reply.wrapping_sub(5555) < 2000,
                "unexpected ts reply after wake_wg(): {}",
                pkt.timestamp_reply
            );
            break src;
        }
    };

    // Replay d1 and d2 to client_2's WgUdpSocket: strictly dropped!
    send_to(&server_udp, &d1, client_addr_3);
    send_to(&server_udp, &d2, client_addr_3);
    std::thread::sleep(Duration::from_millis(50));
    session.send_keys(b"b");
    loop {
        let (pkt_bytes, src) = recv_timeout(&server_udp);
        if src == client_addr_3 {
            let pkt = crypto.open(0, &pkt_bytes).unwrap();
            assert_ne!(pkt.timestamp_reply, NO_TIMESTAMP);
            assert!(
                pkt.timestamp_reply.wrapping_sub(5555) < 2000,
                "replayed packet overwrote server_timestamp after wake_wg: {}",
                pkt.timestamp_reply
            );
            break;
        }
    }
    while let Ok(ev) = ev_rx.try_recv() {
        assert!(
            !matches!(ev, MoshEvent::Screen { .. }),
            "replayed datagram emitted screen event after wake_wg: {ev:?}"
        );
    }

    // Genuine new seq=3 over client_2 succeeds cleanly.
    let d3 = mk_dgram(3, 7777, &wg_host_inst(2, 3, hello.new_num, b"wg-three"));
    send_to(&server_udp, &d3, client_addr_3);
    loop {
        if let MoshEvent::Screen {
            old_num: 2,
            new_num: 3,
            bytes,
            ..
        } = ev_rx.recv_timeout(Duration::from_secs(3)).unwrap()
        {
            assert_eq!(bytes, b"wg-three");
            break;
        }
    }

    // Clean shutdown over WG UDP.
    session.close();
    let bye = loop {
        let (pkt_bytes, src) = recv_timeout(&server_udp);
        if src == client_addr_3 {
            let inst = client_instruction(&crypto, &pkt_bytes);
            if inst.new_num == SHUTDOWN {
                break inst;
            }
        }
    };
    assert_eq!(bye.ack_num, 3);
    let ack_bye = mk_dgram(4, 8888, &wg_host_inst(3, 3, SHUTDOWN, b""));
    send_to(&server_udp, &ack_bye, client_addr_3);
    let deadline = Instant::now() + Duration::from_secs(3);
    while rt.metrics().num_alive_tasks() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(rt.metrics().num_alive_tasks(), 0);
}
