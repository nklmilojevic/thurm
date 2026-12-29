//! `thurm ios`: build an iOS app, or take a built one, and let a phone install it from anywhere
//! (`CAP_IOS_BUILDS`).

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand};
use serde_json::Value;
use thurm_client::Client;
use thurm_proto::{
    CAP_IOS_BUILDS, IosApp, IosBuildList, IosBuildsRequest, PaneId, Request, Response,
};

/// What a Nix dev shell sets for its own compiler. Xcode's build breaks on it. Outside such a
/// shell these are the user's own choice, such as which Xcode to use.
const NIX_COMPILER_VARS: &[&str] = &[
    "LD",
    "CC",
    "CXX",
    "AR",
    "SDKROOT",
    "DEVELOPER_DIR",
    "NIX_LDFLAGS",
    "NIX_CFLAGS_COMPILE",
];

#[derive(Subcommand, Debug)]
pub enum IosCmd {
    /// Build the Xcode project in this folder and publish the app for your phone to install.
    ///
    /// Xcode may create or update signing certificates and profiles in your developer account, as
    /// it does when you run an app from its window.
    Run(RunArgs),
    /// Publish an app that is already built and signed (`Some.app`).
    Publish {
        app: PathBuf,
        /// What changed, shown on the install page.
        #[arg(long, allow_hyphen_values = true)]
        note: Option<String>,
    },
    /// List the kept builds and their install pages.
    List,
    /// Remove the kept build of an app.
    Remove { bundle_id: String },
}

#[derive(Args, Debug)]
pub struct RunArgs {
    /// The scheme to build (needed when the project has several).
    #[arg(long)]
    pub scheme: Option<String>,
    #[arg(long, conflicts_with = "workspace")]
    pub project: Option<PathBuf>,
    #[arg(long)]
    pub workspace: Option<PathBuf>,
    #[arg(long, default_value = "Debug")]
    pub configuration: String,
    /// What changed, shown on the install page.
    #[arg(long, allow_hyphen_values = true)]
    pub note: Option<String>,
    /// More flags for xcodebuild.
    #[arg(last = true)]
    pub xcodebuild: Vec<String>,
}

pub fn run(c: &Client, cmd: IosCmd, pane: Option<PaneId>, json: bool) -> super::R {
    if !c.has_capability(CAP_IOS_BUILDS) {
        return Err("the running daemon is too old for `thurm ios`; update Thurm".into());
    }
    match cmd {
        IosCmd::Run(args) => {
            needs_mac()?;
            can_publish(c)?;
            let app = build(&args)?;
            publish(c, &app, args.note, pane, json)
        }
        IosCmd::Publish { app, note } => {
            needs_mac()?;
            can_publish(c)?;
            publish(c, &app, note, pane, json)
        }
        IosCmd::List => {
            let list = request(c, IosBuildsRequest::List)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
                return Ok(ExitCode::SUCCESS);
            }
            if let Some(problem) = &list.problem {
                eprintln!("{problem}");
            }
            if list.builds.is_empty() {
                println!("no builds");
            }
            for b in &list.builds {
                println!(
                    "{}  {}  {}\n  {}",
                    super::sanitize(&b.app.name),
                    super::sanitize(&b.app.version),
                    super::sanitize(&b.app.bundle_id),
                    b.url.as_deref().unwrap_or("not served now")
                );
            }
            if let Some(url) = &list.url {
                println!("\nAll builds:\n{url}");
            }
            Ok(ExitCode::SUCCESS)
        }
        IosCmd::Remove { bundle_id } => {
            let list = request(c, IosBuildsRequest::Remove { bundle_id })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn needs_mac() -> Result<(), String> {
    if cfg!(target_os = "macos") {
        Ok(())
    } else {
        Err("building and publishing iOS apps needs a Mac with Xcode".into())
    }
}

fn request(c: &Client, req: IosBuildsRequest) -> Result<IosBuildList, Box<dyn std::error::Error>> {
    match c.request(Request::IosBuilds(req))? {
        Response::IosBuilds(list) => Ok(list),
        _ => Err("unexpected response".into()),
    }
}

/// Fails before a long build when the daemon would refuse it.
fn can_publish(c: &Client) -> Result<(), Box<dyn std::error::Error>> {
    match request(c, IosBuildsRequest::List)?.problem {
        Some(problem) => Err(problem.into()),
        None => Ok(()),
    }
}

/// `xcodebuild` without the Nix dev shell's compiler settings, and with Xcode's own tools first.
fn xcodebuild() -> Command {
    let mut cmd = Command::new("/usr/bin/xcodebuild");
    if ["IN_NIX_SHELL", "NIX_CC", "NIX_LDFLAGS"]
        .iter()
        .any(|v| std::env::var_os(v).is_some())
    {
        for var in NIX_COMPILER_VARS {
            cmd.env_remove(var);
        }
    }
    let path = std::env::var("PATH").unwrap_or_default();
    cmd.env("PATH", format!("/usr/bin:{path}"));
    cmd
}

/// Runs `cmd` and returns its stdout, or an error that ends with what it said.
fn output(cmd: &mut Command, what: &str) -> Result<Vec<u8>, String> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {what}: {e}"))?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let tail: Vec<&str> = said.lines().rev().take(3).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    Err(format!("{what} failed: {}", tail.join("\n")))
}

/// Builds the app and returns the path of its `.app`.
fn build(args: &RunArgs) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let container = match (&args.workspace, &args.project) {
        (Some(w), _) => vec!["-workspace".into(), w.display().to_string()],
        (_, Some(p)) => vec!["-project".into(), p.display().to_string()],
        _ => {
            let names = std::fs::read_dir(".")?
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect::<Vec<_>>();
            find_container(&names)?
        }
    };
    let scheme = match &args.scheme {
        Some(s) => s.clone(),
        None => {
            let list = output(
                xcodebuild().args(["-list", "-json"]).args(&container),
                "xcodebuild -list",
            )?;
            only_scheme(&list)?
        }
    };
    let mut flags = container;
    flags.extend(
        [
            "-scheme",
            &scheme,
            "-configuration",
            &args.configuration,
            "-destination",
            "generic/platform=iOS",
            "-allowProvisioningUpdates",
        ]
        .map(str::to_owned),
    );
    flags.extend(args.xcodebuild.iter().cloned());

    eprintln!("Building {scheme}…");
    // stdout carries only the result (`--json`), so the build talks on stderr.
    let status = xcodebuild()
        .args(["-quiet", "build"])
        .args(&flags)
        .stdin(Stdio::null())
        .stdout(std::io::stderr())
        .status()?;
    if !status.success() {
        return Err("the build failed".into());
    }
    let settings = output(
        xcodebuild()
            .args(["-showBuildSettings", "-json"])
            .args(&flags),
        "xcodebuild -showBuildSettings",
    )?;
    Ok(app_path(&settings)?)
}

/// The `xcodebuild` flags for the only workspace or project among the names in a folder.
fn find_container(names: &[String]) -> Result<Vec<String>, String> {
    let with = |ext: &str| -> Vec<&String> { names.iter().filter(|n| n.ends_with(ext)).collect() };
    let (workspaces, projects) = (with(".xcworkspace"), with(".xcodeproj"));
    match (workspaces.as_slice(), projects.as_slice()) {
        ([w], _) => Ok(vec!["-workspace".into(), (*w).clone()]),
        ([], [p]) => Ok(vec!["-project".into(), (*p).clone()]),
        ([], []) => Err("no Xcode project in this folder; pass --project or --workspace".into()),
        _ => Err("several Xcode projects in this folder; pass --project or --workspace".into()),
    }
}

fn only_scheme(list: &[u8]) -> Result<String, String> {
    let list: Value = serde_json::from_slice(list)
        .map_err(|e| format!("xcodebuild -list gave an unknown answer: {e}"))?;
    let schemes: Vec<&str> = ["workspace", "project"]
        .iter()
        .find_map(|k| list[k]["schemes"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    match schemes.as_slice() {
        [one] => Ok((*one).to_owned()),
        [] => Err("the project has no shared scheme".into()),
        many => Err(format!(
            "the project has several schemes; pass --scheme with one of: {}",
            many.join(", ")
        )),
    }
}

fn app_path(settings: &[u8]) -> Result<PathBuf, String> {
    let targets: Vec<Value> = serde_json::from_slice(settings)
        .map_err(|e| format!("xcodebuild -showBuildSettings gave an unknown answer: {e}"))?;
    let mut apps: Vec<PathBuf> = targets
        .iter()
        .map(|t| &t["buildSettings"])
        .filter(|s| {
            s["PRODUCT_TYPE"] == "com.apple.product-type.application"
                && s["PLATFORM_NAME"] == "iphoneos"
        })
        .filter_map(|s| {
            let dir = s["TARGET_BUILD_DIR"].as_str()?;
            Some(Path::new(dir).join(s["FULL_PRODUCT_NAME"].as_str()?))
        })
        .collect();
    apps.sort();
    apps.dedup();
    match apps.as_slice() {
        [] => Err("this scheme does not build an iOS app".into()),
        [app] => Ok(app.clone()),
        many => {
            let list: Vec<String> = many.iter().map(|p| p.display().to_string()).collect();
            Err(format!(
                "this scheme builds several iOS apps; publish one with `thurm ios publish`:\n{}",
                list.join("\n")
            ))
        }
    }
}

/// A key of a property list, as text; `None` when it is missing.
fn plist_value(plist: &Path, key: &str) -> Option<String> {
    let out = Command::new("/usr/bin/plutil")
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(plist)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim();
    (out.status.success() && !text.is_empty()).then(|| text.to_owned())
}

/// Whether a phone can install a build signed with this profile. `expires` and `now` are ISO 8601
/// times in UTC, which sort as text.
fn check_profile(expires: Option<&str>, installs_directly: bool, now: &str) -> Result<(), String> {
    match expires {
        None => Err("the provisioning profile of this build cannot be read".into()),
        Some(at) if at <= now => Err(format!(
            "the provisioning profile of this build expired on {at}; build again"
        )),
        Some(_) if !installs_directly => Err(
            "this build is signed for the App Store, and a phone cannot install it directly; \
             sign it for development or ad hoc"
                .into(),
        ),
        Some(_) => Ok(()),
    }
}

/// A private folder that is deleted with this value. A command that was interrupted leaves its
/// folder behind, and the next one deletes it.
struct Scratch(PathBuf);

const SCRATCH: &str = "thurm-ios-";

impl Scratch {
    fn new() -> std::io::Result<Scratch> {
        Scratch::new_in(&std::env::temp_dir())
    }

    fn new_in(parent: &Path) -> std::io::Result<Scratch> {
        use std::os::unix::fs::DirBuilderExt;
        remove_abandoned(parent);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = parent.join(format!("{SCRATCH}{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Scratch(dir))
    }
}

/// Deletes the user's scratch folders in `parent` whose process is gone.
fn remove_abandoned(parent: &Path) {
    use std::os::unix::fs::MetadataExt;
    for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some((pid, nanos)) = name
            .to_str()
            .and_then(|n| n.strip_prefix(SCRATCH))
            .and_then(|n| n.split_once('-'))
        else {
            continue;
        };
        let Some(pid) = pid.parse::<i32>().ok().filter(|p| *p > 0) else {
            continue;
        };
        let ours = !nanos.is_empty()
            && nanos.bytes().all(|b| b.is_ascii_digit())
            && entry
                .metadata()
                .is_ok_and(|m| m.is_dir() && m.uid() == unsafe { libc::geteuid() });
        let gone = unsafe { libc::kill(pid, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if ours && gone {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn publish(
    c: &Client,
    app: &Path,
    note: Option<String>,
    pane: Option<PaneId>,
    json: bool,
) -> super::R {
    let app = app
        .canonicalize()
        .map_err(|e| format!("cannot open {}: {e}", app.display()))?;
    if plist_value(&app.join("Info.plist"), "CFBundleIdentifier").is_none() {
        return Err(format!("{} is not a built iOS app", app.display()).into());
    }
    let scratch = Scratch::new()?;
    // From here on only the copy counts: Xcode may build over the original meanwhile.
    let app = stage(&app, &scratch.0)?;
    let info = app.join("Info.plist");
    let bundle_id = plist_value(&info, "CFBundleIdentifier").ok_or("the app has no bundle ID")?;

    let signed = app.join("embedded.mobileprovision");
    if !signed.is_file() {
        return Err(
            "this build is not signed for a device; set a signing team and build again".into(),
        );
    }
    let profile = scratch.0.join("profile.plist");
    let decoded = output(
        Command::new("/usr/bin/security")
            .args(["cms", "-D", "-i"])
            .arg(&signed),
        "reading the provisioning profile",
    )?;
    std::fs::write(&profile, decoded)?;
    let now = output(
        Command::new("/bin/date").args(["-u", "+%Y-%m-%dT%H:%M:%SZ"]),
        "date",
    )?;
    check_profile(
        plist_value(&profile, "ExpirationDate").as_deref(),
        plist_value(&profile, "ProvisionedDevices").is_some()
            || plist_value(&profile, "ProvisionsAllDevices").as_deref() == Some("true"),
        String::from_utf8_lossy(&now).trim(),
    )?;

    // Publishing replaces the build before, so one that iOS would refuse must not get there.
    output(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&app),
        "checking the app's signature",
    )?;

    eprintln!("Packaging…");
    let ipa = pack(&scratch.0)?;
    let value = |key| plist_value(&info, key);
    let list = request(
        c,
        IosBuildsRequest::Publish {
            ipa: ipa.display().to_string(),
            app: IosApp {
                name: value("CFBundleDisplayName")
                    .or_else(|| value("CFBundleName"))
                    .unwrap_or_else(|| bundle_id.clone()),
                version: value("CFBundleShortVersionString").unwrap_or_default(),
                build: value("CFBundleVersion").unwrap_or_default(),
                note,
                source: git_source(),
                bundle_id,
            },
            pane,
        },
    )?;
    let build = list.builds.first().ok_or("the daemon kept no build")?;
    if json {
        println!("{}", serde_json::to_string_pretty(build)?);
    } else {
        let url = build
            .url
            .as_deref()
            .ok_or("the daemon does not serve the build")?;
        println!(
            "{} is ready. Open this in Thurm on your phone and tap Install:\n{url}",
            super::sanitize(&build.app.name),
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `ditto` without extended attributes: it would store them as extra `._name` files, which break
/// the signature on the phone.
fn ditto() -> Command {
    let mut cmd = Command::new("/usr/bin/ditto");
    cmd.args(["--norsrc", "--noextattr", "--noqtn", "--noacl"]);
    cmd
}

/// Copies the app to where an IPA has it, under `Payload`, and returns the copy.
fn stage(app: &Path, dir: &Path) -> Result<PathBuf, String> {
    let copy = dir
        .join("Payload")
        .join(app.file_name().ok_or("the app has no name")?);
    output(ditto().arg(app).arg(&copy), "copying the app")?;
    Ok(copy)
}

/// Packs the staged app as an IPA, which is a zip of `Payload`.
fn pack(dir: &Path) -> Result<PathBuf, String> {
    let ipa = dir.join("app.ipa");
    output(
        ditto()
            .args(["-c", "-k", "--keepParent"])
            .arg(dir.join("Payload"))
            .arg(&ipa),
        "packing the app",
    )?;
    Ok(ipa)
}

/// The branch and commit of the current folder, such as `main · 1a2b3c4`.
fn git_source() -> Option<String> {
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        (out.status.success() && !text.is_empty()).then_some(text)
    };
    let branch = git(&["rev-parse", "--abbrev-ref", "HEAD"])?;
    let commit = git(&["rev-parse", "--short", "HEAD"])?;
    Some(format!("{branch} · {commit}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn picks_the_only_project_and_prefers_a_workspace() {
        let flags = |n: &[&str]| find_container(&names(n));
        assert_eq!(
            flags(&["App.xcodeproj", "README.md"]).unwrap(),
            ["-project", "App.xcodeproj"]
        );
        assert_eq!(
            flags(&["App.xcodeproj", "App.xcworkspace"]).unwrap(),
            ["-workspace", "App.xcworkspace"]
        );
        assert!(flags(&["src"]).unwrap_err().contains("no Xcode project"));
        assert!(flags(&["A.xcodeproj", "B.xcodeproj"]).is_err());
    }

    #[test]
    fn asks_for_a_scheme_only_when_there_are_several() {
        let one = br#"{"project":{"schemes":["App"]}}"#;
        assert_eq!(only_scheme(one).unwrap(), "App");
        let two = br#"{"workspace":{"schemes":["App","Kit"]}}"#;
        assert!(only_scheme(two).unwrap_err().contains("App, Kit"));
        assert!(only_scheme(br#"{"project":{}}"#).is_err());
    }

    #[test]
    fn finds_the_app_among_the_targets() {
        let settings = br#"[
            {"buildSettings":{"PRODUCT_TYPE":"com.apple.product-type.app-extension",
                "PLATFORM_NAME":"iphoneos","TARGET_BUILD_DIR":"/b","FULL_PRODUCT_NAME":"W.appex"}},
            {"buildSettings":{"PRODUCT_TYPE":"com.apple.product-type.application",
                "PLATFORM_NAME":"iphoneos","TARGET_BUILD_DIR":"/b","FULL_PRODUCT_NAME":"App.app"}}]"#;
        assert_eq!(app_path(settings).unwrap(), Path::new("/b/App.app"));
        let mac = br#"[{"buildSettings":{"PRODUCT_TYPE":"com.apple.product-type.application",
            "PLATFORM_NAME":"macosx","TARGET_BUILD_DIR":"/b","FULL_PRODUCT_NAME":"App.app"}}]"#;
        assert!(app_path(mac).is_err());

        let two = String::from_utf8(settings.to_vec())
            .unwrap()
            .replace("app-extension", "application");
        let refused = app_path(two.as_bytes()).unwrap_err();
        assert!(
            refused.contains("/b/App.app") && refused.contains("/b/W.appex"),
            "{refused}"
        );
    }

    #[test]
    fn refuses_a_profile_a_phone_would_refuse() {
        let now = "2026-12-27T12:00:00Z";
        assert!(check_profile(Some("2027-12-27T09:08:56Z"), true, now).is_ok());
        assert!(
            check_profile(Some("2026-12-27T11:59:59Z"), true, now)
                .unwrap_err()
                .contains("expired")
        );
        assert!(
            check_profile(Some("2027-12-27T09:08:56Z"), false, now)
                .unwrap_err()
                .contains("App Store")
        );
        assert!(check_profile(None, true, now).is_err());
    }

    #[test]
    fn the_next_run_deletes_what_an_interrupted_one_left() {
        let parent = Scratch::new().unwrap();
        // A process that has ended.
        let mut child = Command::new("true").spawn().unwrap();
        let ended = child.id();
        child.wait().unwrap();
        let left = parent.0.join(format!("{SCRATCH}{ended}-1"));
        let running = parent.0.join(format!("{SCRATCH}{}-1", std::process::id()));
        let other = parent.0.join(format!("{SCRATCH}{ended}-notes"));
        for dir in [&left, &running, &other] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("app.ipa"), "x").unwrap();
        }
        let _new = Scratch::new_in(&parent.0).unwrap();
        assert!(!left.exists());
        assert!(running.exists() && other.exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_ipa_holds_the_app_and_no_attribute_files() {
        let scratch = Scratch::new().unwrap();
        let app = scratch.0.join("My App.app");
        std::fs::create_dir(&app).unwrap();
        std::fs::write(app.join("Info.plist"), "x").unwrap();
        let tagged = Command::new("/usr/bin/xattr")
            .args(["-w", "com.example.note", "hello"])
            .arg(app.join("Info.plist"))
            .status()
            .unwrap();
        assert!(tagged.success());

        stage(&app, &scratch.0).unwrap();
        let ipa = pack(&scratch.0).unwrap();
        let listed = output(Command::new("/usr/bin/unzip").arg("-Z1").arg(&ipa), "unzip").unwrap();
        let listed = String::from_utf8(listed).unwrap();
        let mut files: Vec<&str> = listed.lines().filter(|l| !l.ends_with('/')).collect();
        files.sort_unstable();
        assert_eq!(files, ["Payload/My App.app/Info.plist"]);

        let dir = scratch.0.clone();
        drop(scratch);
        assert!(!dir.exists());
    }
}
