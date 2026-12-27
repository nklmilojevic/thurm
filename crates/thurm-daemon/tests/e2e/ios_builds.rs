use std::io::{Read, Write};

use super::*;

fn request(client: &Client, req: IosBuildsRequest) -> IosBuildList {
    match client.request(Request::IosBuilds(req)).unwrap() {
        Response::IosBuilds(list) => list,
        other => panic!("unexpected response: {other:?}"),
    }
}

fn get(url: &str) -> Vec<u8> {
    let (host, path) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    let port: u16 = host.split_once(':').unwrap().1.parse().unwrap();
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(s, "GET /{path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
    let mut all = Vec::new();
    s.read_to_end(&mut all).unwrap();
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    all[end + 4..].to_vec()
}

#[test]
fn a_build_is_announced_in_its_pane_and_served_again_after_a_restart() {
    let env = Env::new("ios-builds");
    let config = env.dir.join("config/config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("\n[ios]\nmanifest_url = \"https://install.example.com/m.plist\"\nport = 0\n");
    std::fs::write(&config, text).unwrap();
    let ipa = env.dir.join("app.ipa");
    let content = b"PK\x03\x04 an app".to_vec();
    std::fs::write(&ipa, &content).unwrap();

    let daemon = env.start();
    let (client, events) = env.connect();
    assert!(client.has_capability(CAP_IOS_BUILDS));
    let pane = create(&client, &env.dir);
    let list = request(
        &client,
        IosBuildsRequest::Publish {
            ipa: ipa.display().to_string(),
            app: IosApp {
                bundle_id: "com.example.app".into(),
                name: "Example".into(),
                version: "1.0".into(),
                build: "1".into(),
                note: Some("New button".into()),
                source: None,
            },
            pane: Some(pane),
        },
    );
    let url = list.builds[0].url.clone().unwrap();
    assert_eq!(get(&format!("{url}app.ipa")), content);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left).expect("a notification") {
            Event::Notify {
                pane: p,
                title,
                body,
                ..
            } => {
                assert_eq!(p, pane);
                assert_eq!(title, "Example is ready to install");
                assert_eq!(body, "New button");
                break;
            }
            _ => continue,
        }
    }

    drop(client);
    drop(daemon);
    let _daemon = env.start();
    let (client, _) = env.connect();
    let again = request(&client, IosBuildsRequest::List);
    assert_eq!(again.builds.len(), 1);
    // The link the phone already has.
    assert_eq!(again.builds[0].url.as_deref(), Some(url.as_str()));
    assert_eq!(get(&format!("{url}app.ipa")), content);
}
