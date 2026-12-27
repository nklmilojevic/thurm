use super::*;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("thurm-ios-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn open(&self) -> IosBuilds {
        IosBuilds::open(&self.0, &config())
    }

    /// An IPA whose content is `len` bytes that differ from place to place.
    fn ipa(&self, len: usize) -> (PathBuf, Vec<u8>) {
        let mut data = b"PK\x03\x04".to_vec();
        data.extend((4..len).map(|i| (i % 251) as u8));
        let path = self.0.join("source.ipa");
        std::fs::write(&path, &data).unwrap();
        (path, data)
    }

    fn kept(&self) -> usize {
        std::fs::read_dir(self.0.join("ios-builds"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "ipa"))
            .count()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config() -> IosConfig {
    IosConfig {
        manifest_url: "https://install.example.com/ios/manifest.plist".into(),
        // Any free port: tests run side by side.
        port: 0,
    }
}

fn app(bundle_id: &str) -> IosApp {
    IosApp {
        bundle_id: bundle_id.into(),
        name: "Example".into(),
        version: "1.2".into(),
        build: "7".into(),
        note: None,
        source: None,
    }
}

struct Reply {
    status: u16,
    head: String,
    body: Vec<u8>,
}

fn split(url: &str) -> (String, String) {
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_once('/').unwrap();
    (host.to_owned(), format!("/{path}"))
}

fn send(url: &str, method: &str, host: &str, extra: &str) -> Reply {
    let (at, path) = split(url);
    let port: u16 = at.split_once(':').unwrap().1.parse().unwrap();
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n").as_bytes())
        .unwrap();
    let mut all = Vec::new();
    s.read_to_end(&mut all).unwrap();
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(all[..end].to_vec()).unwrap();
    Reply {
        status: head.split(' ').nth(1).unwrap().parse().unwrap(),
        head,
        body: all[end + 4..].to_vec(),
    }
}

/// The install page of the newest build.
fn link(list: &IosBuildList) -> String {
    list.builds[0].url.clone().unwrap()
}

fn get(url: &str) -> Reply {
    send(url, "GET", "localhost", "")
}

fn text(reply: &Reply) -> &str {
    std::str::from_utf8(&reply.body).unwrap()
}

#[test]
fn a_published_build_is_served_whole_and_in_parts() {
    let dir = Dir::new("serve");
    let builds = dir.open();
    let (ipa, data) = dir.ipa(200_000);
    let list = builds.publish(&ipa, app("com.example.app")).unwrap();
    let url = &link(&list);
    assert_eq!(list.builds[0].size, data.len() as u64);

    let page = get(url);
    assert_eq!(page.status, 200);
    assert!(text(&page).contains(r#"data-bundle="com.example.app""#));
    assert!(
        page.head
            .contains("Content-Security-Policy: default-src 'none'")
    );

    let file = format!("{url}app.ipa");
    // iOS asks for the head first.
    let head = send(&file, "HEAD", "127.0.0.1", "");
    assert_eq!((head.status, head.body.len()), (200, 0));
    assert!(
        head.head
            .contains(&format!("Content-Length: {}", data.len()))
    );

    let state = format!("{url}state");
    assert!(text(&get(&state)).contains(r#""sent":0"#));
    // The end alone is not the app.
    send(&file, "GET", "localhost", "Range: bytes=-1000\r\n");
    assert_eq!(
        text(&get(&state)),
        r#"{"transfer":0,"sent":0,"size":200000}"#
    );
    // Two parts that meet are.
    send(&file, "GET", "localhost", "Range: bytes=0-99999\r\n");
    assert_eq!(
        text(&get(&state)),
        r#"{"transfer":1,"sent":100000,"size":200000}"#
    );
    send(&file, "GET", "localhost", "Range: bytes=100000-\r\n");
    assert_eq!(
        text(&get(&state)),
        r#"{"transfer":1,"sent":200000,"size":200000}"#
    );
    // A second install counts as a new one.
    let whole = get(&file);
    assert_eq!(whole.body, data);
    assert_eq!(
        text(&get(&state)),
        r#"{"transfer":2,"sent":200000,"size":200000}"#
    );

    let part = send(&file, "GET", "localhost", "Range: bytes=1000-1999\r\n");
    assert_eq!(part.status, 206);
    assert!(part.head.contains("Content-Range: bytes 1000-1999/200000"));
    assert_eq!(part.body, data[1000..2000]);
    let rest = send(&file, "GET", "localhost", "Range: bytes=150000-\r\n");
    assert_eq!(rest.body, data[150_000..]);
    let past = send(&file, "GET", "localhost", "Range: bytes=200000-\r\n");
    assert_eq!(past.status, 416);
}

#[test]
fn ranges_follow_the_http_rules() {
    assert_eq!(parse_range(None, 100), Ok(None));
    assert_eq!(parse_range(Some("bytes=0-9"), 100), Ok(Some((0, 9))));
    assert_eq!(parse_range(Some("bytes=90-500"), 100), Ok(Some((90, 99))));
    assert_eq!(parse_range(Some("bytes=-10"), 100), Ok(Some((90, 99))));
    assert_eq!(parse_range(Some("bytes=-500"), 100), Ok(Some((0, 99))));
    assert_eq!(parse_range(Some("bytes=100-"), 100), Err(()));
    assert_eq!(parse_range(Some("bytes=-0"), 100), Err(()));
    for ignored in [
        "bytes=5-2",
        "bytes=0-1,4-5",
        "items=0-1",
        "bytes=a-b",
        "bytes=-",
    ] {
        assert_eq!(parse_range(Some(ignored), 100), Ok(None), "{ignored}");
    }
}

#[test]
fn only_a_loopback_host_with_the_right_token_gets_an_answer() {
    let dir = Dir::new("guard");
    let builds = dir.open();
    let (ipa, _) = dir.ipa(100);
    let list = builds.publish(&ipa, app("com.example.app")).unwrap();
    let url = &link(&list);

    // A name that a web page made resolve to 127.0.0.1.
    for host in [
        "evil.example",
        "localhost.evil.example",
        "10.0.0.1",
        "127.0.0.1@evil",
        "",
    ] {
        assert_eq!(send(url, "GET", host, "").status, 403, "{host}");
    }
    for host in ["localhost:5000", "127.0.0.1", "[::1]:80", "LOCALHOST"] {
        assert_eq!(send(url, "GET", host, "").status, 200, "{host}");
    }
    assert_eq!(send(url, "GET", "localhost", "Host: evil\r\n").status, 400);
    assert_eq!(send(url, "POST", "localhost", "").status, 405);

    let root = url.split("/b/").next().unwrap();
    let wrong = "0".repeat(32);
    for path in [
        "".to_owned(),
        "l/".to_owned(),
        format!("l/{wrong}/"),
        format!("b/{wrong}/"),
        format!("b/{wrong}/app.ipa"),
        "b/../index.json".to_owned(),
        "b/%2e%2e/index.json".to_owned(),
    ] {
        assert_eq!(get(&format!("{root}/{path}")).status, 404, "{path}");
    }
    assert_eq!(get(&format!("{url}../../index.json")).status, 404);
    assert_eq!(get(&format!("{url}index.json")).status, 404);
}

#[test]
fn a_new_build_replaces_the_old_one_of_the_same_app_only() {
    let dir = Dir::new("replace");
    let builds = dir.open();
    let (ipa, _) = dir.ipa(100);
    let first = builds.publish(&ipa, app("com.example.app")).unwrap();
    builds.publish(&ipa, app("com.example.other")).unwrap();
    let list = builds.publish(&ipa, app("com.example.app")).unwrap();

    let ids: Vec<&str> = list
        .builds
        .iter()
        .map(|b| b.app.bundle_id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["com.example.app", "com.example.other"],
        "newest first"
    );
    assert_eq!(dir.kept(), 2);
    let old = &link(&first);
    assert_eq!(get(old).status, 404);
    assert_eq!(get(&format!("{old}app.ipa")).status, 404);

    let page = get(list.url.as_ref().unwrap());
    assert_eq!(text(&page).matches(r#"class="row""#).count(), 2);

    let left = builds.remove("com.example.app").unwrap();
    assert_eq!((left.builds.len(), dir.kept()), (1, 1));
    assert!(builds.remove("com.example.app").is_err());
    let none = builds.remove("com.example.other").unwrap();
    assert_eq!((none.url, none.builds.len()), (None, 0));
}

#[test]
fn a_link_outlives_a_restart_also_on_a_port_that_was_a_second_choice() {
    let dir = Dir::new("restart");
    let (ipa, data) = dir.ipa(5000);
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = taken.local_addr().unwrap().port();
    let cfg = IosConfig { port, ..config() };

    let builds = IosBuilds::open(&dir.0, &cfg);
    let url = link(&builds.publish(&ipa, app("com.example.app")).unwrap());
    assert!(!url.contains(&format!(":{port}/")));
    std::fs::write(
        dir.0
            .join("ios-builds")
            .join(format!("{}.ipa", "a".repeat(32))),
        "left by a crash",
    )
    .unwrap();
    drop(builds);
    let (at, _) = split(&url);
    assert!(
        TcpStream::connect(&at).is_err(),
        "the server stops with its store"
    );

    drop(taken);
    let builds = IosBuilds::open(&dir.0, &cfg);
    assert_eq!(get(&format!("{url}app.ipa")).body, data);
    assert_eq!(dir.kept(), 1);

    // Another port in the config is a wish for other links.
    builds.configure(&config());
    assert!(TcpStream::connect(&at).is_err());
    assert_eq!(get(&link(&builds.list())).status, 200);
}

#[test]
fn turning_installs_off_stops_every_link_and_keeps_the_builds() {
    let dir = Dir::new("off");
    let builds = dir.open();
    let (ipa, _) = dir.ipa(100);
    let url = link(&builds.publish(&ipa, app("com.example.app")).unwrap());

    builds.configure(&IosConfig::default());
    assert!(TcpStream::connect(split(&url).0).is_err());
    let off = builds.list();
    assert!(off.problem.unwrap().contains("manifest_url"));
    assert_eq!((off.url, off.builds.len()), (None, 1));
    assert_eq!(off.builds[0].url, None);
    drop(builds);
    let builds = IosBuilds::open(&dir.0, &IosConfig::default());
    assert_eq!(builds.list().builds[0].url, None);

    builds.configure(&config());
    assert_eq!(get(&link(&builds.list())).status, 200);
}

#[test]
fn a_damaged_index_leaves_the_builds_alone() {
    let dir = Dir::new("damaged");
    let (ipa, _) = dir.ipa(100);
    dir.open().publish(&ipa, app("com.example.app")).unwrap();
    let index = dir.0.join("ios-builds/index.json");
    let good = std::fs::read(&index).unwrap();
    std::fs::write(&index, "{").unwrap();

    let builds = dir.open();
    assert!(builds.list().problem.unwrap().contains("index.json"));
    assert!(builds.publish(&ipa, app("com.example.other")).is_err());
    assert!(builds.remove("com.example.app").is_err());
    assert_eq!(
        (dir.kept(), std::fs::read(&index).unwrap()),
        (1, b"{".to_vec())
    );

    // Repaired, it works without a restart.
    std::fs::write(&index, good).unwrap();
    assert_eq!(get(&link(&builds.list())).status, 200);
}

#[test]
fn a_restart_deletes_unfinished_copies_and_forgets_missing_files() {
    let dir = Dir::new("unfinished");
    let store = dir.0.join("ios-builds");
    std::fs::create_dir(&store).unwrap();
    let token = "a".repeat(32);
    for name in [
        &format!("{token}.partial"),
        &format!("{token}.ipa"),
        "my-own.ipa",
    ] {
        std::fs::write(store.join(name), "half").unwrap();
    }
    let builds = dir.open();
    let mut left: Vec<_> = std::fs::read_dir(&store)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["lock", "my-own.ipa"]);

    let (ipa, _) = dir.ipa(100);
    let url = link(&builds.publish(&ipa, app("com.example.app")).unwrap());
    let token = url
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    drop(builds);
    std::fs::remove_file(store.join(format!("{token}.ipa"))).unwrap();
    assert!(dir.open().list().builds.is_empty());
}

#[test]
fn a_link_to_another_folder_is_never_cleaned_up() {
    let dir = Dir::new("symlink");
    let archive = dir.0.join("archive");
    std::fs::create_dir(&archive).unwrap();
    let ipa = archive.join(format!("{}.ipa", "a".repeat(32)));
    std::fs::write(&ipa, "mine").unwrap();
    std::os::unix::fs::symlink(&archive, dir.0.join("ios-builds")).unwrap();

    let builds = dir.open();
    let (source, _) = dir.ipa(100);
    assert!(builds.publish(&source, app("com.example.app")).is_err());
    assert!(builds.list().problem.is_some());
    assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 1);
}

#[test]
fn a_second_daemon_leaves_the_builds_to_the_first() {
    let dir = Dir::new("two");
    let first = dir.open();
    let (ipa, _) = dir.ipa(100);
    let url = link(&first.publish(&ipa, app("com.example.app")).unwrap());

    let second = dir.open();
    assert!(
        second
            .list()
            .problem
            .unwrap()
            .contains("another Thurm daemon")
    );
    assert!(second.publish(&ipa, app("com.example.other")).is_err());
    assert_eq!((dir.kept(), get(&url).status), (1, 200));

    drop(first);
    assert_eq!(get(&link(&second.list())).status, 200);
}

#[test]
fn turning_installs_off_ends_a_running_download() {
    let dir = Dir::new("cut");
    let builds = dir.open();
    // More than the socket buffers hold.
    let (ipa, data) = dir.ipa(30_000_000);
    let url = link(&builds.publish(&ipa, app("com.example.app")).unwrap());
    let (at, path) = split(&url);
    let mut s = TcpStream::connect(at).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(s, "GET {path}app.ipa HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    s.read_exact(&mut [0u8; 1000]).unwrap();
    // Off and on again while the phone was not reading.
    builds.configure(&IosConfig::default());
    builds.configure(&config());
    // The write that waits for the phone ends too, long before its own timeout.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !builds.shared.connections.lock().open.is_empty() {
        assert!(Instant::now() < deadline, "the download still runs");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut rest = Vec::new();
    let _ = s.read_to_end(&mut rest);
    assert!(rest.len() < data.len() - 1000, "{}", rest.len());
}

#[test]
fn a_stopped_server_takes_no_connection_it_had_already_accepted() {
    let dir = Dir::new("late");
    let builds = dir.open();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let _phone = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (accepted, _) = listener.accept().unwrap();
    let stop = AtomicBool::new(false);
    assert!(Connection::admit(&builds.shared, &accepted, &stop).is_some());
    stop.store(true, Ordering::Release);
    assert!(Connection::admit(&builds.shared, &accepted, &stop).is_none());
    assert!(builds.shared.connections.lock().open.is_empty());
}

#[test]
fn the_oldest_app_goes_when_there_are_too_many() {
    let dir = Dir::new("cap");
    let builds = dir.open();
    let (ipa, _) = dir.ipa(100);
    let mut list = builds.list();
    for i in 0..=MAX_APPS {
        list = builds
            .publish(&ipa, app(&format!("com.example.a{i}")))
            .unwrap();
    }
    assert_eq!((list.builds.len(), dir.kept()), (MAX_APPS, MAX_APPS));
    assert!(
        list.builds
            .iter()
            .all(|b| b.app.bundle_id != "com.example.a0")
    );
}

#[test]
fn a_publish_that_cannot_work_is_refused_and_leaves_nothing() {
    let dir = Dir::new("refuse");
    let builds = dir.open();
    let (ipa, _) = dir.ipa(100);
    builds.publish(&ipa, app("com.example.app")).unwrap();

    for id in [
        "",
        "app",
        "com.exa mple",
        "com.example/..",
        "com..app",
        "com.<b>",
    ] {
        assert!(builds.publish(&ipa, app(id)).is_err(), "{id}");
    }
    let text = dir.0.join("text.ipa");
    std::fs::write(&text, "not a zip").unwrap();
    let link = dir.0.join("link.ipa");
    std::os::unix::fs::symlink(&ipa, &link).unwrap();
    for path in [&text, &link, &dir.0, Path::new("source.ipa")] {
        assert!(
            builds.publish(path, app("com.example.b")).is_err(),
            "{path:?}"
        );
    }
    builds.configure(&IosConfig::default());
    let unset = builds.publish(&ipa, app("com.example.b")).unwrap_err();
    assert!(unset.contains("manifest_url"), "{unset}");
    assert_eq!((builds.list().builds.len(), dir.kept()), (1, 1));
}

#[test]
fn text_from_an_app_cannot_become_markup() {
    let dir = Dir::new("escape");
    let builds = dir.open();
    let (ipa, _) = dir.ipa(100);
    let mut evil = app("com.example.app");
    evil.name = r#""><script>alert(1)</script>"#.into();
    evil.version = "1.0-beta".into();
    evil.note = Some("<img src=x onerror=alert(1)>\n'".into());
    let list = builds.publish(&ipa, evil).unwrap();
    for url in [&link(&list), list.url.as_ref().unwrap()] {
        let page = get(url);
        assert!(!text(&page).contains("<script>alert"), "{url}");
        assert!(!text(&page).contains("<img"), "{url}");
    }
    // The manifest takes numbers only.
    assert!(text(&get(&link(&list))).contains(r#"data-version="1.0""#));
}
