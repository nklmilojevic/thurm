//! Integration tests for `thurm-mosh` anti-replay across `Session::resocket()` transitions.

use std::net::{SocketAddr, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use thurm_mosh::crypto::{Crypto, NO_TIMESTAMP, Packet, TO_CLIENT};
use thurm_mosh::fragment::{self, Assembly};
use thurm_mosh::wire::{self, Instruction};
use thurm_mosh::{MoshEvent, MoshSession};

fn host_inst(old_num: u64, new_num: u64, ack_num: u64, diff: &[u8]) -> Instruction {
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

fn seal_server_datagram(
    crypto: &Crypto,
    packet_seq: u64,
    instruction_id: u64,
    timestamp: u16,
    inst: &Instruction,
) -> Vec<u8> {
    let frag = fragment::try_split(instruction_id, &wire::compress(&inst.encode()))
        .expect("instruction fits in one fragment")
        .remove(0);
    crypto.seal(
        TO_CLIENT,
        &Packet {
            seq: packet_seq,
            timestamp,
            timestamp_reply: NO_TIMESTAMP,
            payload: frag,
        },
    )
}

fn recv_client_hello(server: &UdpSocket, crypto: &Crypto) -> (SocketAddr, u64) {
    let mut buf = [0u8; 4096];
    let (n, client_addr) = server.recv_from(&mut buf).expect("client hello datagram");
    let pkt = crypto.open(0, &buf[..n]).expect("valid client hello");
    let mut asm = Assembly::default();
    let raw = asm.add(&pkt.payload).unwrap().unwrap();
    let inst = Instruction::decode(&wire::decompress(&raw).unwrap()).unwrap();
    (client_addr, inst.new_num)
}

fn wait_for_resocket(
    server: &UdpSocket,
    crypto: &Crypto,
    prev_addr: SocketAddr,
) -> (SocketAddr, Packet) {
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for resocket from {prev_addr}"
        );
        let (n, src) = server.recv_from(&mut buf).expect("recv after resocket");
        let pkt = crypto.open(0, &buf[..n]).expect("decrypt client packet");
        if src != prev_addr {
            return (src, pkt);
        }
    }
}

fn wait_screen(rx: &mpsc::Receiver<MoshEvent>, expected_num: u64, expected_bytes: &[u8]) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left).expect("expected MoshEvent::Screen") {
            MoshEvent::Screen {
                new_num, bytes, ..
            } if new_num == expected_num => {
                assert_eq!(bytes, expected_bytes);
                return;
            }
            _ => {}
        }
    }
}

fn assert_no_screen(rx: &mpsc::Receiver<MoshEvent>, wait: Duration) {
    let deadline = Instant::now() + wait;
    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
        if rem.is_zero() {
            break;
        }
        match rx.recv_timeout(rem) {
            Ok(ev @ MoshEvent::Screen { .. }) => {
                panic!("unexpected MoshEvent::Screen from replayed/stale packet: {ev:?}");
            }
            Ok(_) => continue,
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[test]
fn replay_of_pre_resocket_packets_is_dropped_across_multiple_resockets() {
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let key = [42u8; 16];
    let crypto = Crypto::new(&key);

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (tx, rx) = mpsc::channel();
    let session = MoshSession::start(
        rt.handle(),
        server.local_addr().unwrap(),
        key,
        (80, 24),
        move |ev| {
            let _ = tx.send(ev);
        },
    )
    .unwrap();

    let (addr0, client_state) = recv_client_hello(&server, &crypto);

    // Deliver seq=1, 2, 3 before any resocket.
    let d1 = seal_server_datagram(&crypto, 1, 1, 1111, &host_inst(0, 1, client_state, b"p1"));
    let d2 = seal_server_datagram(&crypto, 2, 2, 2222, &host_inst(1, 2, client_state, b"p2"));
    let d3 = seal_server_datagram(&crypto, 3, 3, 3333, &host_inst(2, 3, client_state, b"p3"));
    server.send_to(&d1, addr0).unwrap();
    wait_screen(&rx, 1, b"p1");
    server.send_to(&d2, addr0).unwrap();
    wait_screen(&rx, 2, b"p2");
    server.send_to(&d3, addr0).unwrap();
    wait_screen(&rx, 3, b"p3");

    // Resocket #1.
    session.wake();
    let (addr1, pkt1) = wait_for_resocket(&server, &crypto, addr0);
    assert!(
        pkt1.timestamp_reply.wrapping_sub(3333) < 1000,
        "timestamp_reply should track seq=3 before replay: {}",
        pkt1.timestamp_reply
    );

    // Replay all pre-resocket packets (seq=1, 2, 3) onto the newly bound socket.
    server.send_to(&d1, addr1).unwrap();
    server.send_to(&d2, addr1).unwrap();
    server.send_to(&d3, addr1).unwrap();
    assert_no_screen(&rx, Duration::from_millis(80));

    // Confirm server_timestamp was not reverted to 1111 or 2222 by the replayed packets.
    session.send_keys(b"k");
    let mut buf = [0u8; 4096];
    let (n, src) = server.recv_from(&mut buf).unwrap();
    assert_eq!(src, addr1);
    let reply_pkt = crypto.open(0, &buf[..n]).unwrap();
    assert!(
        reply_pkt.timestamp_reply.wrapping_sub(3333) < 1000,
        "replayed packet corrupted timestamp_reply: {}",
        reply_pkt.timestamp_reply
    );

    // Resocket #2: replay must still be rejected on subsequent sockets.
    session.wake();
    let (addr2, _) = wait_for_resocket(&server, &crypto, addr1);
    server.send_to(&d1, addr2).unwrap();
    server.send_to(&d2, addr2).unwrap();
    server.send_to(&d3, addr2).unwrap();
    assert_no_screen(&rx, Duration::from_millis(80));

    // Fresh monotonically increasing packet seq=4 succeeds on addr2.
    let d4 = seal_server_datagram(&crypto, 4, 4, 4444, &host_inst(3, 4, client_state, b"p4"));
    server.send_to(&d4, addr2).unwrap();
    wait_screen(&rx, 4, b"p4");

    session.close();
}

#[test]
fn window_advance_over_64_across_resockets_drops_stale_and_accepts_bounded_out_of_order() {
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let key = [77u8; 16];
    let crypto = Crypto::new(&key);

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (tx, rx) = mpsc::channel();
    let session = MoshSession::start(
        rt.handle(),
        server.local_addr().unwrap(),
        key,
        (80, 24),
        move |ev| {
            let _ = tx.send(ev);
        },
    )
    .unwrap();

    let (addr0, client_state) = recv_client_hello(&server, &crypto);

    // Initial packets seq=1 and seq=10 before resocket.
    let d1 = seal_server_datagram(&crypto, 1, 1, 1000, &host_inst(0, 1, client_state, b"init"));
    let d10 = seal_server_datagram(&crypto, 10, 2, 1010, &host_inst(1, 2, client_state, b"ten"));
    server.send_to(&d1, addr0).unwrap();
    wait_screen(&rx, 1, b"init");
    server.send_to(&d10, addr0).unwrap();
    wait_screen(&rx, 2, b"ten");

    // Resocket #1.
    session.wake();
    let (addr1, _) = wait_for_resocket(&server, &crypto, addr0);

    // Advance max_seq by > 64 packets (10 -> 120) after resocket #1.
    let d120 = seal_server_datagram(
        &crypto,
        120,
        3,
        2000,
        &host_inst(2, 3, client_state, b"jump120"),
    );
    server.send_to(&d120, addr1).unwrap();
    wait_screen(&rx, 3, b"jump120");

    // Resocket #2.
    session.wake();
    let (addr2, _) = wait_for_resocket(&server, &crypto, addr1);

    // Stale packets:
    // - pre-resocket seq=1 and seq=10
    // - unseen seq=56 (diff = 120 - 56 = 64 -> outside 64-bit window)
    let d56_stale = seal_server_datagram(
        &crypto,
        56,
        99,
        2056,
        &host_inst(3, 4, client_state, b"stale56"),
    );
    server.send_to(&d1, addr2).unwrap();
    server.send_to(&d10, addr2).unwrap();
    server.send_to(&d56_stale, addr2).unwrap();
    assert_no_screen(&rx, Duration::from_millis(80));

    // Bounded out-of-order unseen packets inside 64-bit window:
    // - seq=57 (diff = 120 - 57 = 63 -> exact inner boundary)
    // - seq=118 (diff = 2)
    let d57_ooo = seal_server_datagram(
        &crypto,
        57,
        4,
        2057,
        &host_inst(3, 4, client_state, b"ooo57"),
    );
    server.send_to(&d57_ooo, addr2).unwrap();
    wait_screen(&rx, 4, b"ooo57");

    let d118_ooo = seal_server_datagram(
        &crypto,
        118,
        5,
        2118,
        &host_inst(4, 5, client_state, b"ooo118"),
    );
    server.send_to(&d118_ooo, addr2).unwrap();
    wait_screen(&rx, 5, b"ooo118");

    // Resocket #3: replaying seq=57, 118, or 120 must be dropped; fresh seq=121 is accepted.
    session.wake();
    let (addr3, _) = wait_for_resocket(&server, &crypto, addr2);
    server.send_to(&d57_ooo, addr3).unwrap();
    server.send_to(&d118_ooo, addr3).unwrap();
    server.send_to(&d120, addr3).unwrap();
    assert_no_screen(&rx, Duration::from_millis(80));

    let d121 = seal_server_datagram(
        &crypto,
        121,
        6,
        2121,
        &host_inst(5, 6, client_state, b"fresh121"),
    );
    server.send_to(&d121, addr3).unwrap();
    wait_screen(&rx, 6, b"fresh121");

    session.close();
}
