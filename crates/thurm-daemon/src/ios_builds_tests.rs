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
    let url = &list.builds[0].url;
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
    let whole = get(&file);
    assert_eq!(whole.body, data);
    assert!(text(&get(&state)).contains(r#""done":true"#));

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
    let url = &list.builds[0].url;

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
    let old = &first.builds[0].url;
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
fn builds_and_their_tokens_outlive_a_restart() {
    let dir = Dir::new("restart");
    let (ipa, data) = dir.ipa(5000);
    let path_of = |list: &IosBuildList| split(&list.builds[0].url).1;
    let before = dir.open().publish(&ipa, app("com.example.app")).unwrap();
    std::fs::write(dir.0.join("ios-builds/stray.ipa"), "left by a crash").unwrap();

    let after = dir.open().list();
    assert_eq!(path_of(&after), path_of(&before));
    assert_eq!(get(&format!("{}app.ipa", after.builds[0].url)).body, data);
    assert_eq!(dir.kept(), 1);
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
fn the_manifest_address_must_be_plain_https() {
    assert!(check_manifest_url("https://a.example:8443/m.plist").is_ok());
    for bad in [
        "",
        "http://a.example/m.plist",
        "https://",
        "https:///m",
        "https://a.example/m?x=1",
        "https://a.example/m#x",
        "https://user@a.example/m",
        "https://a.example/m m",
    ] {
        assert!(check_manifest_url(bad).is_err(), "{bad}");
    }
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
    for url in [&list.builds[0].url, list.url.as_ref().unwrap()] {
        let page = get(url);
        assert!(!text(&page).contains("<script>alert"), "{url}");
        assert!(!text(&page).contains("<img"), "{url}");
    }
    // The manifest takes numbers only.
    assert!(text(&get(&list.builds[0].url)).contains(r#"data-version="1.0""#));
}
