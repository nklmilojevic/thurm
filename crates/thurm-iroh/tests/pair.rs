//! Loopback tests of the pairing endpoint: every way a phone can come, wait, and leave.

use std::time::Duration;

use crossbeam_channel::Receiver;
use thurm_iroh::pair::{
    HostMessage, HostProgress, HostState, PAIR_ALPN, PairClosed, PairEnd, PairHost, PairHostConfig,
    PairHostEvent, PairPhone, PairPhoneEvent, PairRequest, PairSecret, PairTicket,
};
use thurm_iroh::{IrohClient, IrohClientConfig, generate_secret_key};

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
    assert!(matches!(event, PairHostEvent::Connected), "{event:?}");
}

fn disconnected(events: &Receiver<PairHostEvent>) {
    let event = events.recv_timeout(WAIT).unwrap();
    assert!(matches!(event, PairHostEvent::Disconnected), "{event:?}");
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
    says(&heard, HostMessage::Ready);
    connected(&events);

    phone.register(line(&client, "iPhone"), false);
    let asked = request(&events);
    assert_eq!(asked.registration, line(&client, "iPhone"));
    assert_eq!(asked.endpoint_id, client.endpoint_id());
    assert!(!asked.replace);

    assert!(host.ask(asked.id));
    says(&heard, HostMessage::WaitingForApproval);
    assert!(host.approve(asked.id));
    host.progress(added("mac"));
    says(&heard, HostMessage::Progress(added("mac")));
    host.done(vec![added("mac")]);
    says(
        &heard,
        HostMessage::Done {
            hosts: vec![added("mac")],
        },
    );
    closes(&heard, PairClosed::Finished);
    assert!(!host.approve(asked.id), "an approval works once");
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
    says(&heard, HostMessage::Ready);
}

#[test]
fn a_second_device_with_the_code_ends_the_pairing_for_both() {
    let (host, events, ticket) = host(config());
    let first = phone();
    let (phone_a, heard_a) = dial(&first, &host, &ticket);
    says(&heard_a, HostMessage::Ready);
    connected(&events);
    phone_a.register(line(&first, "iPhone"), false);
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
    let (_again, heard) = dial(&first, &host, &ticket);
    closes(&heard, PairClosed::BadCode);
    let (_again, heard) = dial(&first, &host, &fresh);
    says(&heard, HostMessage::Ready);
}

#[test]
fn a_second_device_is_caught_even_while_the_first_is_away() {
    let (host, events, ticket) = host(config());
    let first = phone();
    let (phone_a, heard) = dial(&first, &host, &ticket);
    says(&heard, HostMessage::Ready);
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
    says(&heard, HostMessage::Ready);
    connected(&events);
    first.register(line(&client, "iPhone"), false);
    let stale = request(&events);
    first.close();
    disconnected(&events);
    let fresh = code(&events);
    assert!(!host.approve(stale.id));

    let (again, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready);
    connected(&events);
    again.register(line(&client, "iPhone"), false);
    let asked = request(&events);
    assert!(!host.approve(stale.id));

    // The code shown meanwhile went with the phone's return.
    let (_other, refused) = dial(&phone(), &host, &fresh);
    closes(&refused, PairClosed::BadCode);
    assert!(host.approve(asked.id));
}

#[test]
fn an_approved_phone_that_lost_its_link_hears_the_outcome() {
    let (host, events, ticket) = host(config());
    let client = phone();
    let (first, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready);
    connected(&events);
    first.register(line(&client, "iPhone"), false);
    let asked = request(&events);
    assert!(host.approve(asked.id));
    first.close();
    host.done(vec![added("mac")]);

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
    assert!(
        events.recv_timeout(QUIET).is_err(),
        "a latecomer changes nothing"
    );
}

#[test]
fn a_taken_name_is_asked_again() {
    let (host, events, ticket) = host(config());
    let client = phone();
    let (phone, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready);
    connected(&events);
    phone.register(line(&client, "iPhone"), false);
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

    phone.register(line(&client, "iPhone"), true);
    let second = request(&events);
    assert!(second.replace);
    assert!(host.approve(second.id));
}

#[test]
fn declining_tells_the_phone_and_spends_the_code() {
    let (host, events, ticket) = host(config());
    let client = phone();
    let (phone, heard) = dial(&client, &host, &ticket);
    says(&heard, HostMessage::Ready);
    connected(&events);
    phone.register(line(&client, "iPhone"), false);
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
    says(&heard, HostMessage::Ready);
    connected(&events);
    phone_a.register(line(&phone(), "iPhone"), false);
    closes(&heard, PairClosed::Lost);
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
    says(&heard, HostMessage::Ready);
    connected(&events);
    // Held by a phone: neither renewed nor expired under it.
    assert!(events.recv_timeout(Duration::from_secs(6)).is_err());
    just_in_time.register(line(&client, "iPhone"), false);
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
            says(&rx, HostMessage::Ready);
            connected(&events);
            if phase > 1 {
                phone.register(line(&client, "iPhone"), false);
                let asked = request(&events);
                if phase > 2 {
                    assert!(host.approve(asked.id));
                }
            }
            heard = Some((phone, rx));
        }
        host.stop();
        host.stop();
        assert!(events.recv_timeout(WAIT).is_err(), "phase {phase}");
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
    says(&heard, HostMessage::Ready);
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
