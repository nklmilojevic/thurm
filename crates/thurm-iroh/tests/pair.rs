//! Loopback tests of the pairing endpoint: every way a phone can come, wait, and leave.

use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use thurm_iroh::pair::{
    HostMessage, HostProgress, HostState, PAIR_ALPN, PairClosed, PairEnd, PairHost, PairHostConfig,
    PairHostEvent, PairPhone, PairPhoneEvent, PairRequest, PairSecret, PairTicket,
};
use thurm_iroh::{IrohClient, IrohClientConfig, PeerId, generate_secret_key};

const WAIT: Duration = Duration::from_secs(10);
const QUIET: Duration = Duration::from_millis(700);

fn config() -> PairHostConfig {
    PairHostConfig {
        disable_relay: true,
        ..Default::default()
    }
}

fn host(cfg: PairHostConfig) -> (PairHost, Receiver<PairHostEvent>, PairTicket) {
    let (host, events) = PairHost::start(cfg).unwrap();
    let ticket = code(&events);
    (host, events, ticket)
}

fn code(events: &Receiver<PairHostEvent>) -> PairTicket {
    match events.recv_timeout(WAIT).unwrap() {
        PairHostEvent::Code { ticket, .. } => ticket,
        other => panic!("expected a code, got {other:?}"),
    }
}

fn phone() -> IrohClient {
    IrohClient::start_with_config(IrohClientConfig {
        secret_key: generate_secret_key(),
        relay_url: None,
        discovery: false,
        disable_relay: true,
    })
    .unwrap()
}

fn dial(
    client: &IrohClient,
    host: &PairHost,
    ticket: &PairTicket,
) -> (PairPhone, Receiver<PairPhoneEvent>) {
    PairPhone::connect(client, ticket, host.local_addrs(), WAIT).unwrap()
}

fn says(events: &Receiver<PairPhoneEvent>, message: HostMessage) {
    assert_eq!(
        events.recv_timeout(WAIT).unwrap(),
        PairPhoneEvent::Message(message)
    );
}

fn closes(events: &Receiver<PairPhoneEvent>, why: PairClosed) {
    assert_eq!(
        events.recv_timeout(WAIT).unwrap(),
        PairPhoneEvent::Closed(why)
    );
}

fn connected(events: &Receiver<PairHostEvent>) {
    let event = events.recv_timeout(WAIT).unwrap();
    assert!(
        matches!(event, PairHostEvent::Connected { .. }),
        "{event:?}"
    );
}

fn disconnected(events: &Receiver<PairHostEvent>) {
    let event = events.recv_timeout(WAIT).unwrap();
    assert!(matches!(event, PairHostEvent::Disconnected), "{event:?}");
}

fn second_device(events: &Receiver<PairHostEvent>) {
    let event = events.recv_timeout(WAIT).unwrap();
    assert!(matches!(event, PairHostEvent::SecondDevice), "{event:?}");
}

fn request(events: &Receiver<PairHostEvent>) -> PairRequest {
    match events.recv_timeout(WAIT).unwrap() {
        PairHostEvent::Request(request) => request,
        other => panic!("expected a request, got {other:?}"),
    }
}

fn line(client: &IrohClient, name: &str) -> String {
    format!("thurm-iroh:{} {name}", client.endpoint_id())
}

fn added(host: &str) -> HostProgress {
    HostProgress {
        host: host.into(),
        state: HostState::Added,
        message: None,
    }
}

#[test]
fn a_phone_is_added_after_the_host_approves() {
    let (host, events, ticket) = host(config());
    let client = phone();
    let (phone, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);

    assert!(phone.register(line(&client, "iPhone"), false));
    let asked = request(&events);
    assert_eq!(asked.registration, line(&client, "iPhone"));
    assert_eq!(asked.endpoint_id, client.endpoint_id());
    assert!(!asked.replace);

    assert!(host.ask(asked.id));
    says(&heard, HostMessage::WaitingForApproval);
    assert!(host.approve(asked.id));
    assert!(!host.approve(asked.id), "an approval works once");
    host.progress(asked.id, added("mac"));
    says(&heard, HostMessage::Progress(added("mac")));
    host.done(asked.id, vec![added("mac")]);
    says(
        &heard,
        HostMessage::Done {
            hosts: vec![added("mac")],
        },
    );
    closes(&heard, PairClosed::Finished);
}

#[test]
fn a_wrong_secret_is_refused_and_leaves_the_code_working() {
    let (host, events, ticket) = host(config());
    let guess = PairTicket {
        secret: PairSecret::decode("AAAAAAAAAAAAAAAAAAAAAA").unwrap(),
        ..ticket.clone()
    };
    let (_stranger, heard) = dial(&phone(), &host, &guess);
    closes(&heard, PairClosed::BadCode);
    assert!(
        events.recv_timeout(QUIET).is_err(),
        "the host hears nothing"
    );

    let client = phone();
    let (_phone, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
}

#[test]
fn a_second_device_with_the_code_ends_the_pairing_for_both() {
    let (host, events, ticket) = host(config());
    let first = phone();
    let (phone_a, heard_a) = dial(&first, &host, &ticket);
    says(&heard_a, HostMessage::Ready { payload: None });
    connected(&events);
    assert!(phone_a.register(line(&first, "iPhone"), false));
    let asked = request(&events);

    let (_phone_b, heard_b) = dial(&phone(), &host, &ticket);
    closes(&heard_b, PairClosed::TwoDevices);
    closes(&heard_a, PairClosed::TwoDevices);
    let event = events.recv_timeout(WAIT).unwrap();
    assert!(
        matches!(event, PairHostEvent::Ended(PairEnd::TwoDevices)),
        "{event:?}"
    );
    assert!(!host.approve(asked.id), "nothing can be approved any more");

    host.new_code();
    let fresh = code(&events);
    let (_again, heard) = dial(&first, &host, &fresh);
    says(&heard, HostMessage::Ready { payload: None });
}

#[test]
fn a_second_device_is_caught_even_while_the_first_is_away() {
    let (host, events, ticket) = host(config());
    let first = phone();
    let (phone_a, heard) = dial(&first, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    phone_a.close();
    disconnected(&events);
    code(&events);

    let (_other, heard) = dial(&phone(), &host, &ticket);
    closes(&heard, PairClosed::TwoDevices);
    let event = events.recv_timeout(WAIT).unwrap();
    assert!(
        matches!(event, PairHostEvent::Ended(PairEnd::TwoDevices)),
        "{event:?}"
    );
}

#[test]
fn leaving_voids_the_request_and_the_same_phone_can_return() {
    let (host, events, ticket) = host(config());
    let client = phone();
    let (first, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    assert!(first.register(line(&client, "iPhone"), false));
    let stale = request(&events);
    first.close();
    disconnected(&events);
    let fresh = code(&events);
    assert!(!host.approve(stale.id));

    let (again, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    assert!(again.register(line(&client, "iPhone"), false));
    let asked = request(&events);
    assert!(!host.approve(stale.id));

    assert!(host.approve(asked.id));

    // Someone else holds the code that was shown meanwhile: too late to stop it, but not silent.
    for _ in 0..2 {
        let (_other, refused) = dial(&phone(), &host, &fresh);
        closes(&refused, PairClosed::TwoDevices);
    }
    second_device(&events);
    assert!(events.recv_timeout(QUIET).is_err(), "warned once");
}

#[test]
fn an_approved_phone_that_lost_its_link_hears_the_outcome() {
    let (host, events, ticket) = host(config());
    let client = phone();
    let (first, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    assert!(first.register(line(&client, "iPhone"), false));
    let asked = request(&events);
    assert!(host.approve(asked.id));
    first.close();
    host.done(asked.id, vec![added("mac")]);

    let (_again, heard) = dial(&client, &host, &ticket);
    // `Done` may have been queued behind the reconnect.
    loop {
        match heard.recv_timeout(WAIT).unwrap() {
            PairPhoneEvent::Message(HostMessage::Done { hosts }) => {
                assert_eq!(hosts, vec![added("mac")]);
                break;
            }
            PairPhoneEvent::Message(HostMessage::WaitingForApproval) => {}
            other => panic!("{other:?}"),
        }
    }

    let (_late, heard) = dial(&phone(), &host, &ticket);
    closes(&heard, PairClosed::TwoDevices);
    second_device(&events);
}

#[test]
fn a_taken_name_is_asked_again() {
    let (host, events, ticket) = host(config());
    let client = phone();
    let (phone, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    assert!(phone.register(line(&client, "iPhone"), false));
    let first = request(&events);
    assert!(host.name_taken(first.id, "iPhone-2".into()));
    says(
        &heard,
        HostMessage::NameTaken {
            suggested: "iPhone-2".into(),
        },
    );
    assert!(
        !host.approve(first.id),
        "the refused name cannot be approved"
    );

    assert!(phone.register(line(&client, "iPhone"), true));
    let second = request(&events);
    assert!(second.replace);
    assert!(host.approve(second.id));
}

#[test]
fn declining_tells_the_phone_and_spends_the_code() {
    let (host, events, ticket) = host(config());
    let client = phone();
    let (phone, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    assert!(phone.register(line(&client, "iPhone"), false));
    let asked = request(&events);
    assert!(host.decline(asked.id));
    says(&heard, HostMessage::Declined);
    closes(&heard, PairClosed::Finished);
    assert!(!host.approve(asked.id));

    let (_again, heard) = dial(&client, &host, &ticket);
    closes(&heard, PairClosed::BadCode);
}

#[test]
fn a_phone_cannot_register_another_endpoint() {
    let (host, events, ticket) = host(config());
    let client = phone();
    let (phone_a, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    assert!(phone_a.register(line(&phone(), "iPhone"), false));
    closes(&heard, PairClosed::Refused);
    disconnected(&events);
}

#[test]
fn a_shown_code_is_renewed_and_the_last_one_works_until_it_expires() {
    let (host, events, first) = host(PairHostConfig {
        renew_after: Duration::from_secs(2),
        valid_for: Duration::from_secs(5),
        ..config()
    });
    let _second = code(&events);
    let client = phone();
    let (just_in_time, heard) = dial(&client, &host, &first);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    // Held by a phone: neither renewed nor expired under it.
    assert!(events.recv_timeout(Duration::from_secs(6)).is_err());
    assert!(just_in_time.register(line(&client, "iPhone"), false));
    assert!(host.approve(request(&events).id));
}

#[test]
fn an_expired_code_is_refused() {
    let (host, events, first) = host(PairHostConfig {
        renew_after: Duration::from_secs(1),
        valid_for: Duration::from_secs(1),
        ..config()
    });
    code(&events);
    code(&events);
    let (_late, heard) = dial(&phone(), &host, &first);
    closes(&heard, PairClosed::BadCode);
}

#[test]
fn stopping_ends_every_phase_and_the_events() {
    for phase in 0..4 {
        let (host, events, ticket) = host(config());
        let client = phone();
        let mut heard = None;
        if phase > 0 {
            let (phone, rx) = dial(&client, &host, &ticket);
            says(&rx, HostMessage::Ready { payload: None });
            connected(&events);
            if phase > 1 {
                assert!(phone.register(line(&client, "iPhone"), false));
                let asked = request(&events);
                if phase > 2 {
                    assert!(host.approve(asked.id));
                }
            }
            heard = Some((phone, rx));
        }
        host.stop();
        host.stop();
        assert_eq!(
            events.recv_timeout(WAIT).err(),
            Some(RecvTimeoutError::Disconnected),
            "phase {phase}"
        );
        assert!(!host.approve(1));
        if let Some((_phone, rx)) = heard {
            assert!(
                matches!(rx.recv_timeout(WAIT).unwrap(), PairPhoneEvent::Closed(_)),
                "phase {phase}"
            );
        }
    }
}

#[test]
fn oversized_and_malformed_frames_close_only_that_connection() {
    let (host, events, ticket) = host(config());
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        for bytes in [
            u32::MAX.to_be_bytes().to_vec(),
            [&2u32.to_be_bytes()[..], b"{}"].concat(),
        ] {
            let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .relay_mode(iroh::RelayMode::Disabled)
                .bind()
                .await
                .unwrap();
            let mut addr = iroh::EndpointAddr::new(ticket.endpoint_id.into_inner());
            for ip in host.local_addrs() {
                addr = addr.with_ip_addr(ip);
            }
            let conn = endpoint.connect(addr, PAIR_ALPN).await.unwrap();
            let (mut send, _recv) = conn.open_bi().await.unwrap();
            send.write_all(&bytes).await.unwrap();
            tokio::time::timeout(WAIT, conn.closed()).await.unwrap();
        }
    });
    assert!(events.recv_timeout(QUIET).is_err());
    let (_phone, heard) = dial(&phone(), &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
}

#[test]
fn a_host_that_is_gone_is_unreachable() {
    let (host, _events, ticket) = host(config());
    let addrs = host.local_addrs();
    drop(host);
    let (_phone, heard) =
        PairPhone::connect(&phone(), &ticket, addrs, Duration::from_secs(2)).unwrap();
    closes(&heard, PairClosed::Unreachable);
}

#[test]
fn secrets_round_trip_and_stay_out_of_debug() {
    let (_host, _events, ticket) = host(config());
    let text = ticket.secret.encode();
    assert_eq!(text.len(), 22);
    assert_eq!(*PairSecret::decode(&text).unwrap().encode(), *text);
    assert!(!format!("{ticket:?}").contains(text.as_str()));
    for bad in ["", "AAAA", "not base64 at all!!!!!"] {
        assert!(PairSecret::decode(bad).is_none(), "{bad}");
    }
}

#[test]
fn tickets_travel_as_json_and_bad_ones_are_refused() {
    let (_host, _events, mut ticket) = host(config());
    ticket.relay_url = Some("https://relay.example.com/".into());
    let json = serde_json::to_value(&ticket).unwrap();
    assert_eq!(json["id"], ticket.endpoint_id.to_string());
    assert_eq!(json["relay"], "https://relay.example.com/");
    assert_eq!(
        serde_json::from_value::<PairTicket>(json.clone()).unwrap(),
        ticket
    );
    for (key, bad) in [
        ("id", "abc"),
        ("relay", "http://relay.example.com"),
        ("secret", "short"),
    ] {
        let mut broken = json.clone();
        broken[key] = bad.into();
        assert!(
            serde_json::from_value::<PairTicket>(broken).is_err(),
            "{key}"
        );
    }
}

async fn stranger() -> iroh::Endpoint {
    iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .relay_mode(iroh::RelayMode::Disabled)
        .bind()
        .await
        .unwrap()
}

fn address(host: &PairHost, ticket: &PairTicket) -> iroh::EndpointAddr {
    host.local_addrs().into_iter().fold(
        iroh::EndpointAddr::new(ticket.endpoint_id.into_inner()),
        |addr, ip| addr.with_ip_addr(ip),
    )
}

fn frame(message: &serde_json::Value) -> Vec<u8> {
    let body = serde_json::to_vec(message).unwrap();
    [&u32::try_from(body.len()).unwrap().to_be_bytes()[..], &body].concat()
}

#[test]
fn silent_strangers_cannot_keep_the_phone_out() {
    let (host, _events, ticket) = host(config());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _held = rt.block_on(async {
        let endpoint = stranger().await;
        let mut held = Vec::new();
        for _ in 0..40 {
            held.push(endpoint.connect(address(&host, &ticket), PAIR_ALPN).await);
        }
        (endpoint, held)
    });
    let (_phone, heard) = dial(&phone(), &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
}

#[test]
fn a_new_code_moves_to_a_new_endpoint() {
    let (host, events, ticket) = host(config());
    host.new_code();
    assert_ne!(code(&events).endpoint_id, ticket.endpoint_id);
}

#[test]
fn a_phone_that_floods_requests_is_dropped() {
    let (host, events, ticket) = host(config());
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let endpoint = stranger().await;
        let conn = endpoint
            .connect(address(&host, &ticket), PAIR_ALPN)
            .await
            .unwrap();
        let (mut send, _recv) = conn.open_bi().await.unwrap();
        let hello = serde_json::json!({"type": "hello", "v": 1, "secret": *ticket.secret.encode()});
        send.write_all(&frame(&hello)).await.unwrap();
        let register = frame(&serde_json::json!({"type": "register", "registration": "x"}));
        while send.write_all(&register).await.is_ok() {}
    });
    connected(&events);
    let asked = request(&events);
    disconnected(&events);
    assert!(!host.approve(asked.id));
}

#[test]
fn the_last_word_arrives_even_when_the_host_stops_at_once() {
    for approve in [true, false].repeat(5) {
        let (host, events, ticket) = host(config());
        let client = phone();
        let (phone, heard) = dial(&client, &host, &ticket);
        says(&heard, HostMessage::Ready { payload: None });
        connected(&events);
        assert!(phone.register(line(&client, "iPhone"), false));
        let asked = request(&events);
        let last = if approve {
            assert!(host.approve(asked.id));
            host.done(asked.id, vec![added("mac")]);
            HostMessage::Done {
                hosts: vec![added("mac")],
            }
        } else {
            assert!(host.decline(asked.id));
            HostMessage::Declined
        };
        host.stop();
        says(&heard, last);
        closes(&heard, PairClosed::Finished);
    }
}

#[test]
fn closing_does_not_wait_for_a_host_that_stopped_reading() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let endpoint = rt.block_on(async {
        let transport = iroh::endpoint::QuicTransportConfig::builder()
            .stream_receive_window(1024u32.into())
            .build();
        iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(iroh::RelayMode::Disabled)
            .alpns(vec![PAIR_ALPN.to_vec()])
            .transport_config(transport)
            .bind()
            .await
            .unwrap()
    });
    let ticket = PairTicket {
        endpoint_id: PeerId::from_inner(endpoint.id()),
        relay_url: None,
        secret: PairSecret::generate().unwrap(),
    };
    let addrs = endpoint.addr().ip_addrs().copied().collect();
    let accepted = rt.spawn(async move {
        let conn = endpoint.accept().await.unwrap().await.unwrap();
        let streams = conn.accept_bi().await.unwrap();
        (endpoint, conn, streams)
    });
    let (phone, heard) = PairPhone::connect(&phone(), &ticket, addrs, WAIT).unwrap();
    let _held = rt.block_on(accepted).unwrap();
    assert!(phone.register("x".repeat(4096), false));
    std::thread::sleep(Duration::from_millis(300));
    phone.close();
    assert_eq!(
        heard.recv_timeout(Duration::from_secs(3)),
        Err(RecvTimeoutError::Disconnected)
    );
}

#[test]
fn a_presented_code_expires_once_its_phone_left() {
    let (host, events, ticket) = host(PairHostConfig {
        renew_after: Duration::from_secs(1),
        valid_for: Duration::from_secs(1),
        ..config()
    });
    let (first, heard) = dial(&phone(), &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    first.close();
    disconnected(&events);
    std::thread::sleep(Duration::from_secs(3));
    let (_late, heard) = dial(&phone(), &host, &ticket);
    closes(&heard, PairClosed::BadCode);
    assert!(
        !events
            .try_iter()
            .any(|e| matches!(e, PairHostEvent::Ended(_)))
    );
}

#[test]
fn two_devices_with_overlapping_codes_end_the_pairing() {
    let (host, events, older) = host(PairHostConfig {
        renew_after: Duration::from_secs(2),
        ..config()
    });
    let newer = code(&events);
    let first = phone();
    let (stranger, heard) = dial(&first, &host, &older);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    assert!(stranger.register(line(&first, "iPhone"), false));
    let asked = request(&events);
    let (_mine, mine) = dial(&phone(), &host, &newer);
    closes(&mine, PairClosed::TwoDevices);
    let event = events.recv_timeout(WAIT).unwrap();
    assert!(
        matches!(event, PairHostEvent::Ended(PairEnd::TwoDevices)),
        "{event:?}"
    );
    assert!(!host.approve(asked.id));
}

#[test]
fn a_reconnect_reports_that_the_request_is_void() {
    let (host, events, ticket) = host(config());
    let client = phone();
    let (first, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    assert!(first.register(line(&client, "iPhone"), false));
    let asked = request(&events);
    let (_again, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    disconnected(&events);
    connected(&events);
    assert!(!host.approve(asked.id));
}

#[test]
fn commands_and_stop_do_not_wait_for_the_relay() {
    let (host, events) = PairHost::start(PairHostConfig {
        relay_url: Some("https://127.0.0.1:1/".into()),
        online_timeout: Duration::from_secs(30),
        ..Default::default()
    })
    .unwrap();
    let started = Instant::now();
    assert!(!host.approve(1));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    host.stop();
    assert_eq!(
        events.recv_timeout(Duration::from_secs(1)).err(),
        Some(RecvTimeoutError::Disconnected)
    );
}

#[test]
fn no_relay_means_offline() {
    let (_host, events) = PairHost::start(PairHostConfig {
        relay_url: Some("https://127.0.0.1:1/".into()),
        online_timeout: Duration::from_millis(500),
        ..Default::default()
    })
    .unwrap();
    let event = events.recv_timeout(WAIT).unwrap();
    assert!(
        matches!(event, PairHostEvent::Ended(PairEnd::Offline)),
        "{event:?}"
    );
}

/// Needs the network: `cargo test -p thurm-iroh --test pair -- --ignored --nocapture`.
#[test]
#[ignore = "uses n0's public relays"]
fn a_phone_pairs_through_a_public_relay() {
    let started = Instant::now();
    let (host, events, ticket) = host(PairHostConfig {
        online_timeout: WAIT,
        ..Default::default()
    });
    println!(
        "code after {:?} via {:?}",
        started.elapsed(),
        ticket.relay_url
    );
    assert!(
        host.local_addrs().is_empty(),
        "reachable through the relay only"
    );
    let client = IrohClient::start(generate_secret_key(), None, true).unwrap();
    let dialed = Instant::now();
    let (phone, heard) = PairPhone::connect(&client, &ticket, Vec::new(), WAIT).unwrap();
    says(&heard, HostMessage::Ready { payload: None });
    println!("connected after {:?}", dialed.elapsed());
    connected(&events);
    assert!(phone.register(line(&client, "iPhone"), false));
    let asked = request(&events);
    assert!(host.approve(asked.id));
    host.done(asked.id, vec![added("mac")]);
    host.stop();
    says(
        &heard,
        HostMessage::Done {
            hosts: vec![added("mac")],
        },
    );
    closes(&heard, PairClosed::Finished);
}

#[test]
fn a_late_outcome_does_not_reach_the_next_phone() {
    let (host, events, ticket) = host(config());
    let client = phone();
    let (first, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    assert!(first.register(line(&client, "iPhone"), false));
    let old = request(&events);
    assert!(host.approve(old.id));

    host.new_code();
    let ticket = code(&events);
    let client = phone();
    let (second, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    assert!(second.register(line(&client, "iPad"), false));
    let asked = request(&events);
    host.fail(old.id, "late".into());
    assert!(host.approve(asked.id));
    host.progress(old.id, added("late"));
    host.done(old.id, vec![added("late")]);
    host.done(asked.id, vec![added("mac")]);
    says(
        &heard,
        HostMessage::Done {
            hosts: vec![added("mac")],
        },
    );
}

#[test]
fn a_registration_that_cannot_be_sent_says_so() {
    let (host, events, ticket) = host(config());
    let client = phone();
    let (phone, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready { payload: None });
    connected(&events);
    assert!(!phone.register("x".repeat(9 * 1024), false));
    host.stop();
    while heard.recv_timeout(WAIT).is_ok() {}
    assert!(!phone.register(line(&client, "iPhone"), false));
}

#[test]
fn a_connecting_phone_gets_the_latest_offer() {
    let (host, events, ticket) = host(config());
    assert!(host.offer(1, serde_json::json!({"name": "old"})));
    let payload = serde_json::json!({"name": "mac", "remotes": ["devbox"]});
    assert!(host.offer(2, payload.clone()));
    assert!(
        !host.offer(3, "x".repeat(64 * 1024).into()),
        "too long to send"
    );
    let (_phone, heard) = dial(&phone(), &host, &ticket);
    says(
        &heard,
        HostMessage::Ready {
            payload: Some(payload),
        },
    );
    let event = events.recv_timeout(WAIT).unwrap();
    assert!(
        matches!(event, PairHostEvent::Connected { offer: Some(2) }),
        "{event:?}"
    );
}
