//! Installing the app's exact build on a remote host, and replacing the host's daemon in
//! place. Always on the user's say-so: background reconnects only report "upgrade needed".
//!
//! - Mac to Mac (Apple silicon): the app's own `thurm` and `thurmd` are copied over.
//! - Linux: the static musl build of the same `BUILD` is downloaded from the release the app
//!   came from and checked against the SHA-256 compiled into the app.
//! - Hosts with Nix: `nix profile install` of the flake's `thurm` at the app's commit.
//!
//! Files land in `~/.local/share/thurm/bin`, and `thurm` is linked into `~/.local/bin` when
//! that directory exists (and holds no other `thurm`), like the local install.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ssh::{Ssh, SshError};
use crate::{HostInfo, ThurmInfo};

/// Where the release this build came from publishes its assets (a GitHub release), set by
/// the release workflow.
pub const DOWNLOAD_BASE: Option<&str> = option_env!("THURM_DOWNLOAD_BASE");
/// The commit this build was made from (for the Nix install).
pub const COMMIT: Option<&str> = option_env!("THURM_COMMIT");
/// SHA-256 of the Linux archives built alongside this app.
const SHA256_X86_64: Option<&str> = option_env!("THURM_SHA256_X86_64_UNKNOWN_LINUX_MUSL");
const SHA256_AARCH64: Option<&str> = option_env!("THURM_SHA256_AARCH64_UNKNOWN_LINUX_MUSL");

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// Copy this Mac's binaries (same platform).
    Copy,
    /// Download the release's musl build.
    Download,
    /// `nix profile install` of the flake output.
    Nix,
}

impl Method {
    pub fn label(self) -> &'static str {
        match self {
            Method::Copy if cfg!(target_os = "macos") => "Copy this Mac's Thurm",
            Method::Copy => "Copy this computer's Thurm",
            Method::Download => "Download the Linux build",
            Method::Nix => "Install with Nix",
        }
    }
}

/// The host's daemon runs and does not speak our build.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DaemonState {
    pub running: bool,
    /// Its protocol, when known.
    pub protocol: Option<u32>,
    pub build: Option<String>,
    /// It can replace itself keeping its panes (protocol ≥ `HOT_UPGRADE_PROTOCOL`).
    pub hot_upgrade: bool,
}

/// What can be done for a host, for the confirmation prompt.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub host: HostInfo,
    /// Possible methods, the recommended one first. Empty: nothing fits (see `problem`).
    pub methods: Vec<Method>,
    pub problem: Option<String>,
    /// The host has this build already (only the daemon may need replacing).
    pub installed: bool,
    pub daemon: Option<DaemonState>,
}

/// Name of the macOS nested helper app bundle wrapping `thurmd`.
const DAEMON_BUNDLE: &str = "Thurm Daemon.app";

/// Where this process finds `thurm` and `thurmd` to copy (the app passes its
/// `Contents/Helpers`, the CLI its own directory). On macOS the app wraps `thurmd` in
/// `Thurm Daemon.app/Contents/MacOS/thurmd`; flat directories keep `thurmd` beside `thurm`.
pub fn local_binaries(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let t = dir.join("thurm");
    let bundled = dir.join(DAEMON_BUNDLE).join("Contents/MacOS/thurmd");
    let d = if bundled.is_file() {
        bundled
    } else {
        dir.join("thurmd")
    };
    (t.is_file() && d.is_file()).then_some((t, d))
}

/// If `thurmd` lives inside `<dir>/Thurm Daemon.app/Contents/MacOS/thurmd`, returns
/// `<dir>/Thurm Daemon.app`. A bundle-signed macOS binary must travel with its `Info.plist`
/// and `_CodeSignature` or AMFI refuses to execute it.
fn daemon_bundle_dir(thurmd: &Path) -> Option<PathBuf> {
    let macos = thurmd.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.file_name()? == DAEMON_BUNDLE)
        .then(|| bundle.to_path_buf())
}

/// The Tailscale helper `thurmd` runs beside itself to serve over Tailscale. Builds that have it
/// install it too; a host without it works, but cannot serve over Tailscale.
const TAILNET_HELPER: &str = "thurm-tailnet";

/// `thurm-<build>-<target>.tar.gz`, the asset name of a Linux build (`+` is not safe in
/// release asset names).
pub fn artifact_name(build: &str, target: &str) -> String {
    format!("thurm-{}-{target}.tar.gz", build.replace('+', "-"))
}

fn expected_sha256(target: &str) -> Option<&'static str> {
    match target {
        "x86_64-unknown-linux-musl" => SHA256_X86_64,
        "aarch64-unknown-linux-musl" => SHA256_AARCH64,
        _ => None,
    }
    .filter(|s| !s.is_empty())
}

/// `github:OWNER/REPO/<commit>#thurm`, from the release URL this build knows.
pub fn flake_ref() -> Option<String> {
    let base = DOWNLOAD_BASE?;
    let rest = base.strip_prefix("https://github.com/")?;
    let mut parts = rest.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    Some(format!("github:{owner}/{repo}/{}#thurm", COMMIT?))
}

/// Builds match, allowing a Nix build of our commit (`<version>+nix.<short sha>`).
pub fn same_build(ours: &str, theirs: &str) -> bool {
    if ours == theirs {
        return true;
    }
    match (theirs.split_once("+nix."), COMMIT) {
        (Some((_, short)), Some(commit)) => !short.is_empty() && commit.starts_with(short),
        _ => false,
    }
}

/// Our own binaries run there: the same target (macOS), or static Linux binaries of the same
/// architecture (a Linux host has none of our libraries, whatever the target string says).
fn copyable(target: &str, local_bins: Option<&Path>) -> bool {
    let ours = crate::current_target();
    if !target.contains("-linux-") {
        return target == ours;
    }
    let arch = |t: &str| t.split('-').next().unwrap_or("").to_string();
    ours.contains("-linux-")
        && arch(target) == arch(ours)
        && local_bins
            .and_then(local_binaries)
            .is_some_and(|(thurm, thurmd)| is_static_elf(&thurm) && is_static_elf(&thurmd))
}

/// A 64-bit little-endian ELF executable without a program interpreter (statically linked).
fn is_static_elf(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    // Only the ELF header and the program headers: not the whole binary.
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 64];
    if file.read_exact(&mut head).is_err()
        || &head[..4] != b"\x7fELF"
        || head[4] != 2
        || head[5] != 1
    {
        return false;
    }
    let u16_at = |b: &[u8], o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
    let phoff = u64::from_le_bytes(head[0x20..0x28].try_into().unwrap_or_default());
    let (size, count) = (u16_at(&head, 0x36), u16_at(&head, 0x38));
    // A sane, bounded table (entries are 56 bytes); anything else is no executable of ours.
    if size < 4 || size * count > 64 * 1024 * 1024 || file.seek(SeekFrom::Start(phoff)).is_err() {
        return false;
    }
    let mut table = vec![0u8; size * count];
    if file.read_exact(&mut table).is_err() {
        return false;
    }
    // PT_INTERP: dynamically linked.
    table
        .chunks_exact(size)
        .all(|h| u32::from_le_bytes(h[..4].try_into().unwrap_or_default()) != 3)
}

/// Probes the host and its daemon and lists the ways to put our build there.
pub fn plan(ssh: &Ssh, socket: Option<&str>, local_bins: Option<&Path>) -> Result<Plan, SshError> {
    let host = crate::probe(ssh)?;
    let daemon = daemon_state(ssh, &host, socket)?;
    let installed = host
        .info
        .as_ref()
        .is_some_and(|i| same_build(thurm_proto::BUILD, &i.build));
    let mut methods = Vec::new();
    let mut problem = None;
    match host.artifact_target() {
        Some(t) if copyable(t, local_bins) => {
            if local_bins.and_then(local_binaries).is_some() {
                methods.push(Method::Copy);
            } else {
                problem = Some("this Thurm's own binaries were not found".into());
            }
        }
        Some(t) if t.contains("linux") => {
            let published = DOWNLOAD_BASE.is_some() && expected_sha256(t).is_some();
            if published || std::env::var_os("THURM_ARTIFACT_DIR").is_some() {
                methods.push(Method::Download);
            } else {
                problem = Some(format!(
                    "this development build has no published {t} archive to install"
                ));
            }
        }
        Some(t) => problem = Some(format!("no Thurm build for {t} is available here")),
        None => {
            problem = Some(format!(
                "Thurm does not support {} {} hosts",
                host.os, host.arch
            ))
        }
    }
    if host.nix && flake_ref().is_some() {
        // On Nix hosts, offered first (the host's package manager keeps track of it).
        methods.insert(0, Method::Nix);
        problem = None;
    }
    Ok(Plan {
        host,
        methods,
        problem,
        installed,
        daemon,
    })
}

/// The daemon on `socket` (default: the host's own), as the host's `thurm` sees it.
fn daemon_state(
    ssh: &Ssh,
    host: &HostInfo,
    socket: Option<&str>,
) -> Result<Option<DaemonState>, SshError> {
    if host.thurm.is_none() {
        return Ok(None);
    }
    const STATUS: &str = concat!(
        "TH=\"${THURM_HOME:-$HOME}\"; ",
        "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
        "if [ -n \"$1\" ]; then THURM_SOCKET=\"$1\"; export THURM_SOCKET; fi; ",
        "thurm daemon status --json 2>/dev/null; true"
    );
    let out = ssh.run(
        STATUS,
        &[socket.unwrap_or("")],
        None,
        Duration::from_secs(30),
    )?;
    Ok(out.lines().find_map(parse_daemon_status))
}

fn parse_daemon_status(line: &str) -> Option<DaemonState> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let running = v.get("running")?.as_bool()?;
    if !running {
        return Some(DaemonState {
            running: false,
            protocol: None,
            build: None,
            hot_upgrade: false,
        });
    }
    let build = v.get("build").and_then(|b| b.as_str()).map(str::to_owned);
    let protocol = match v.get("error").and_then(|e| e.as_str()) {
        Some(e) => e
            .split("protocol mismatch: daemon ")
            .nth(1)
            .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|n| n.parse().ok()),
        None => Some(thurm_proto::PROTOCOL_VERSION),
    };
    Some(DaemonState {
        running: true,
        hot_upgrade: protocol.is_some_and(|p| p >= thurm_proto::HOT_UPGRADE_PROTOCOL),
        protocol,
        build,
    })
}

#[derive(Debug)]
pub enum InstallError {
    Ssh(SshError),
    Failed(String),
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstallError::Ssh(e) => write!(f, "{e}"),
            InstallError::Failed(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for InstallError {}

impl From<SshError> for InstallError {
    fn from(e: SshError) -> Self {
        InstallError::Ssh(e)
    }
}

/// Installs our build on the host with `method`. Returns what the host's `thurm` reports
/// afterwards.
pub fn install(
    ssh: &Ssh,
    host: &HostInfo,
    method: Method,
    local_bins: Option<&Path>,
) -> Result<ThurmInfo, InstallError> {
    match method {
        Method::Copy => {
            let (thurm, thurmd) = local_bins.and_then(local_binaries).ok_or_else(|| {
                InstallError::Failed("this Thurm's binaries were not found".into())
            })?;
            let tailnet = thurm.with_file_name(TAILNET_HELPER);
            if tailnet.is_file() {
                upload(ssh, TAILNET_HELPER, &read(&tailnet)?)?;
            }
            if let Some(bundle) = daemon_bundle_dir(&thurmd) {
                upload_bundle(ssh, &pack_bundle(&bundle)?)?;
            } else {
                upload(ssh, "thurmd", &read(&thurmd)?)?;
            }
            upload(ssh, "thurm", &read(&thurm)?)?;
        }
        Method::Download => {
            let target = host.artifact_target().ok_or_else(|| {
                InstallError::Failed(format!("no build for {} {}", host.os, host.arch))
            })?;
            let (thurm, thurmd, tailnet) = fetch_artifact(target)?;
            if let Some(tailnet) = tailnet {
                upload(ssh, TAILNET_HELPER, &tailnet)?;
            }
            upload(ssh, "thurmd", &thurmd)?;
            upload(ssh, "thurm", &thurm)?;
        }
        Method::Nix => {
            let flake = flake_ref().ok_or_else(|| {
                InstallError::Failed("this build knows no flake to install".into())
            })?;
            const NIX: &str = concat!(
                "TH=\"${THURM_HOME:-$HOME}\"; ",
                "PATH=\"$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:$PATH\"; export PATH; ",
                "N=\"nix --extra-experimental-features nix-command --extra-experimental-features flakes\"; ",
                // Build first: a failed fetch or build must not cost the working install.
                "$N build --no-link \"$1\" || exit $?; ",
                "$N profile remove thurm >/dev/null 2>&1; ",
                "$N profile install \"$1\" && rm -rf \"$TH/.local/share/thurm/bin/thurm\" \"$TH/.local/share/thurm/bin/thurmd\" \"$TH/.local/share/thurm/bin/Thurm Daemon.app\""
            );
            ssh.run(NIX, &[&flake], None, Duration::from_secs(900))?;
        }
    }
    const FINISH: &str = concat!(
        "TH=\"${THURM_HOME:-$HOME}\"; ",
        "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
        "B=\"$TH/.local/share/thurm/bin/thurm\"; L=\"$TH/.local/bin/thurm\"; ",
        "if [ -x \"$B\" ] && [ -d \"$TH/.local/bin\" ] && { [ ! -e \"$L\" ] || [ -L \"$L\" ]; }; then ln -sfn \"$B\" \"$L\"; fi; ",
        "thurm remote-info"
    );
    let out = ssh.run(FINISH, &[], None, Duration::from_secs(30))?;
    let info: ThurmInfo = json_line(&out)
        .map_err(|e| InstallError::Failed(format!("the installed thurm does not run: {e}")))?;
    if info.protocol != thurm_proto::PROTOCOL_VERSION {
        return Err(InstallError::Failed(format!(
            "the installed thurm speaks protocol {}, not {}",
            info.protocol,
            thurm_proto::PROTOCOL_VERSION
        )));
    }
    Ok(info)
}

/// The first line of `out` that parses as a `T`: the user's shell startup files may print
/// lines of their own before a command's output.
fn json_line<T: serde::de::DeserializeOwned>(out: &str) -> Result<T, String> {
    let mut first_err = None;
    for line in out.lines().filter(|l| l.trim_start().starts_with('{')) {
        match serde_json::from_str(line) {
            Ok(v) => return Ok(v),
            Err(e) => {
                first_err.get_or_insert_with(|| e.to_string());
            }
        }
    }
    Err(first_err.unwrap_or_else(|| "no output".into()))
}

fn read(p: &Path) -> Result<Vec<u8>, InstallError> {
    std::fs::read(p).map_err(|e| InstallError::Failed(format!("{}: {e}", p.display())))
}

/// Writes `data` to `~/.local/share/thurm/bin/<name>` on the host, atomically (a running
/// daemon keeps its old file). The copy is checked on the host (its length, and its SHA-256
/// where `sha256sum` exists) before it replaces anything: an upload cut short must not install
/// a truncated binary.
fn upload(ssh: &Ssh, name: &str, data: &[u8]) -> Result<(), SshError> {
    let len = data.len().to_string();
    let sum = hex(&Sha256::digest(data));
    ssh.run(
        UPLOAD,
        &[name, &len, &sum],
        Some(data),
        Duration::from_secs(600),
    )
    .map(|_| ())
}

/// `$1` the file name, `$2` its length, `$3` its SHA-256 (hex).
const UPLOAD: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; D=\"$TH/.local/share/thurm/bin\"; N=\"$D/.$1.new\"; ",
    "mkdir -p \"$D\" && cat > \"$N\" || exit 1; ",
    "n=$(wc -c < \"$N\"); ",
    "if [ $n -ne \"$2\" ]; then rm -f \"$N\"; echo \"upload of $1 incomplete: $n of $2 bytes\" >&2; exit 1; fi; ",
    "if command -v sha256sum >/dev/null 2>&1 && [ \"$(sha256sum < \"$N\" | cut -c1-64)\" != \"$3\" ]; then ",
    "rm -f \"$N\"; echo \"upload of $1 is corrupt (checksum mismatch)\" >&2; exit 1; fi; ",
    "chmod 755 \"$N\" && mv -f \"$N\" \"$D/$1\" && { [ \"$1\" != thurmd ] || rm -rf \"$D/Thurm Daemon.app\"; }"
);

/// Archives `bundle` (`Thurm Daemon.app`) into a `.tar.gz` without AppleDouble metadata
/// (`._*` files would invalidate the bundle's sealed code signature).
fn pack_bundle(bundle: &Path) -> Result<Vec<u8>, InstallError> {
    let parent = bundle
        .parent()
        .ok_or_else(|| InstallError::Failed(format!("invalid bundle path {}", bundle.display())))?;
    let name = bundle
        .file_name()
        .ok_or_else(|| InstallError::Failed(format!("invalid bundle path {}", bundle.display())))?;
    let out = std::process::Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .args(["-czf", "-", "-C"])
        .arg(parent)
        .arg(name)
        .output()
        .map_err(|e| InstallError::Failed(format!("cannot run tar: {e}")))?;
    if !out.status.success() {
        return Err(InstallError::Failed(format!(
            "packing {}: {}",
            bundle.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

/// Uploads and unpacks `Thurm Daemon.app` into `~/.local/share/thurm/bin/Thurm Daemon.app`,
/// checking length and SHA-256 before swapping it into place and removing any legacy flat `thurmd`.
fn upload_bundle(ssh: &Ssh, archive: &[u8]) -> Result<(), SshError> {
    let len = archive.len().to_string();
    let sum = hex(&Sha256::digest(archive));
    ssh.run(
        UPLOAD_BUNDLE,
        &[DAEMON_BUNDLE, &len, &sum],
        Some(archive),
        Duration::from_secs(600),
    )
    .map(|_| ())
}

/// `$1` the bundle name (`Thurm Daemon.app`), `$2` archive byte length, `$3` its SHA-256 (hex).
const UPLOAD_BUNDLE: &str = concat!(
    "TH=\"${THURM_HOME:-$HOME}\"; D=\"$TH/.local/share/thurm/bin\"; ",
    "A=\"$D/.$1.tar.gz\"; S=\"$D/.$1.stage\"; O=\"$D/.$1.old\"; ",
    "mkdir -p \"$D\" && cat > \"$A\" || exit 1; ",
    "n=$(wc -c < \"$A\"); ",
    "if [ $n -ne \"$2\" ]; then rm -f \"$A\"; echo \"upload of $1 incomplete: $n of $2 bytes\" >&2; exit 1; fi; ",
    "if command -v sha256sum >/dev/null 2>&1; then got=\"$(sha256sum < \"$A\" | cut -c1-64)\"; ",
    "elif command -v shasum >/dev/null 2>&1; then got=\"$(shasum -a 256 < \"$A\" | cut -c1-64)\"; else got=\"$3\"; fi; ",
    "if [ \"$got\" != \"$3\" ]; then rm -f \"$A\"; echo \"upload of $1 is corrupt (checksum mismatch)\" >&2; exit 1; fi; ",
    "rm -rf \"$S\" && mkdir -p \"$S\" && tar -xzf \"$A\" -C \"$S\" && [ -x \"$S/$1/Contents/MacOS/thurmd\" ] || { rm -rf \"$A\" \"$S\"; echo \"cannot unpack $1\" >&2; exit 1; }; ",
    "rm -rf \"$O\" && { [ ! -e \"$D/$1\" ] || mv \"$D/$1\" \"$O\"; } && mv \"$S/$1\" \"$D/$1\" || { [ ! -e \"$O\" ] || [ -e \"$D/$1\" ] || mv \"$O\" \"$D/$1\"; rm -rf \"$A\" \"$S\"; exit 1; }; ",
    "rm -rf \"$A\" \"$S\" \"$O\" \"$D/thurmd\""
);

/// The Linux build's `thurm` and `thurmd`, downloaded and checked, or taken from
/// `THURM_ARTIFACT_DIR` (a directory of archives, for development).
fn fetch_artifact(target: &str) -> Result<Unpacked, InstallError> {
    let name = artifact_name(thurm_proto::BUILD, target);
    let archive = match std::env::var_os("THURM_ARTIFACT_DIR") {
        Some(dir) => read(&PathBuf::from(dir).join(&name))?,
        None => {
            let base = DOWNLOAD_BASE.ok_or_else(|| {
                InstallError::Failed("this build has no download location".into())
            })?;
            let expected = expected_sha256(target).ok_or_else(|| {
                InstallError::Failed(format!("this build carries no checksum for {target}"))
            })?;
            let data = download(&format!("{base}/{name}"))?;
            let got = hex(&Sha256::digest(&data));
            if !got.eq_ignore_ascii_case(expected.trim()) {
                return Err(InstallError::Failed(format!(
                    "checksum mismatch for {name}: expected {expected}, got {got}"
                )));
            }
            data
        }
    };
    unpack(&archive)
}

fn download(url: &str) -> Result<Vec<u8>, InstallError> {
    let out = std::process::Command::new("curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--retry",
            "2",
            "--max-time",
            "600",
            url,
        ])
        .output()
        .map_err(|e| InstallError::Failed(format!("cannot run curl: {e}")))?;
    if !out.status.success() {
        return Err(InstallError::Failed(format!(
            "downloading {url} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

/// `thurm`, `thurmd` and, from archives that have it, `thurm-tailnet`.
type Unpacked = (Vec<u8>, Vec<u8>, Option<Vec<u8>>);

fn random_hex_128() -> Result<String, InstallError> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| InstallError::Failed(format!("entropy: {e}")))?;
    Ok(hex(&bytes))
}

fn create_private_temp_dir_in(
    base: &Path,
    mut next_name: impl FnMut() -> Result<String, InstallError>,
) -> Result<PathBuf, InstallError> {
    use std::os::unix::fs::DirBuilderExt;
    const MAX_ATTEMPTS: usize = 64;
    for _ in 0..MAX_ATTEMPTS {
        let dir = base.join(next_name()?);
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(InstallError::Failed(e.to_string())),
        }
    }
    Err(InstallError::Failed(
        "could not create a private temporary directory".into(),
    ))
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_unpacked_regular(dir: &Path, name: &str) -> std::io::Result<Option<std::fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join(name))
    {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn read_unpacked_file(dir: &Path, name: &str) -> Result<Vec<u8>, InstallError> {
    let mut file = open_unpacked_regular(dir, name)
        .map_err(|e| InstallError::Failed(format!("cannot open {name}: {e}")))?
        .ok_or_else(|| InstallError::Failed(format!("the archive has no {name}")))?;
    let meta = file
        .metadata()
        .map_err(|e| InstallError::Failed(format!("cannot stat {name}: {e}")))?;
    if !meta.is_file() {
        return Err(InstallError::Failed(format!(
            "the archive entry {name} is not a regular file"
        )));
    }
    let mut out = Vec::new();
    file.read_to_end(&mut out)
        .map_err(|e| InstallError::Failed(format!("cannot read {name}: {e}")))?;
    Ok(out)
}

fn read_optional_unpacked_file(dir: &Path, name: &str) -> Result<Option<Vec<u8>>, InstallError> {
    let Some(mut file) = open_unpacked_regular(dir, name)
        .map_err(|e| InstallError::Failed(format!("cannot open {name}: {e}")))?
    else {
        return Ok(None);
    };
    let meta = file
        .metadata()
        .map_err(|e| InstallError::Failed(format!("cannot stat {name}: {e}")))?;
    if !meta.is_file() {
        return Err(InstallError::Failed(format!(
            "the archive entry {name} is not a regular file"
        )));
    }
    let mut out = Vec::new();
    file.read_to_end(&mut out)
        .map_err(|e| InstallError::Failed(format!("cannot read {name}: {e}")))?;
    Ok(Some(out))
}

/// `thurm` and `thurmd` from a `.tar.gz` (with `tar`, which every Mac and Linux has), and the
/// Tailscale helper when the archive has one (older ones do not).
fn unpack(archive: &[u8]) -> Result<Unpacked, InstallError> {
    unpack_in(archive, &std::env::temp_dir())
}

fn unpack_in(archive: &[u8], base: &Path) -> Result<Unpacked, InstallError> {
    let dir =
        create_private_temp_dir_in(base, || Ok(format!("thurm-artifact-{}", random_hex_128()?)))?;
    let _guard = TempDirGuard(dir.clone());
    let mut child = std::process::Command::new("tar")
        .args(["-xzf", "-", "-C"])
        .arg(&dir)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| InstallError::Failed(format!("cannot run tar: {e}")))?;
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("piped");
        stdin
            .write_all(archive)
            .map_err(|e| InstallError::Failed(e.to_string()))?;
    }
    let status = child
        .wait()
        .map_err(|e| InstallError::Failed(e.to_string()))?;
    if !status.success() {
        return Err(InstallError::Failed("the archive does not unpack".into()));
    }
    let tailnet = read_optional_unpacked_file(&dir, TAILNET_HELPER)?;
    Ok((
        read_unpacked_file(&dir, "thurm")?,
        read_unpacked_file(&dir, "thurmd")?,
        tailnet,
    ))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpgradeError {
    /// The daemon predates in-place upgrades: replacing it stops its panes. Ask, then call
    /// again with `allow_restart`.
    WouldStopPanes {
        protocol: u32,
    },
    Failed(String),
}

impl std::fmt::Display for UpgradeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpgradeError::WouldStopPanes { protocol } => write!(
                f,
                "the daemon there (protocol {protocol}) cannot be upgraded in place; \
                 restarting it stops the programs in its panes"
            ),
            UpgradeError::Failed(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for UpgradeError {}

/// Replaces the host's daemon with the installed build: in place (SIGUSR2, panes keep
/// running) when it supports that, else a restart when `allow_restart`.
pub fn upgrade_daemon(
    ssh: &Ssh,
    socket: Option<&str>,
    daemon: Option<&DaemonState>,
    allow_restart: bool,
) -> Result<String, UpgradeError> {
    if let Some(d) = daemon
        && d.running
        && !d.hot_upgrade
        && !allow_restart
    {
        return Err(UpgradeError::WouldStopPanes {
            protocol: d.protocol.unwrap_or(0),
        });
    }
    const UPGRADE: &str = concat!(
        "TH=\"${THURM_HOME:-$HOME}\"; ",
        "PATH=\"$TH/.local/share/thurm/bin:$TH/.local/bin:${THURM_BASE_PATH:-$HOME/.nix-profile/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/local/bin:$PATH}\"; export PATH; ",
        "if [ -n \"$1\" ]; then THURM_SOCKET=\"$1\"; export THURM_SOCKET; fi; ",
        "if thurm daemon status >/dev/null 2>&1 || [ $? -eq 4 ]; then thurm daemon upgrade; else echo not running; fi"
    );
    ssh.run(
        UPGRADE,
        &[socket.unwrap_or("")],
        None,
        Duration::from_secs(60),
    )
    .map(|out| out.trim().to_owned())
    .map_err(|e| UpgradeError::Failed(e.to_string()))
}

#[cfg(test)]
mod tests {
    /// A minimal 64-bit ELF with one program header of type `ptype`.
    fn elf(ptype: u32) -> Vec<u8> {
        let mut d = vec![0u8; 64 + 56];
        d[..4].copy_from_slice(b"\x7fELF");
        d[4] = 2;
        d[5] = 1;
        d[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
        d[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        d[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes());
        d[64..68].copy_from_slice(&ptype.to_le_bytes());
        d
    }

    #[test]
    fn static_elf_detection() {
        let dir = std::env::temp_dir().join(format!("thurm-elf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (st, dy, txt) = (dir.join("static"), dir.join("dynamic"), dir.join("text"));
        std::fs::write(&st, elf(1)).unwrap();
        std::fs::write(&dy, elf(3)).unwrap();
        std::fs::write(&txt, b"#!/bin/sh\n").unwrap();
        assert!(is_static_elf(&st));
        assert!(!is_static_elf(&dy));
        assert!(!is_static_elf(&txt));
        // A truncated program-header table.
        std::fs::write(&txt, &elf(1)[..80]).unwrap();
        assert!(!is_static_elf(&txt));
        if cfg!(target_os = "linux") {
            assert!(!is_static_elf(Path::new("/bin/sh")));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_copies_need_static_helpers() {
        let dir = std::env::temp_dir().join(format!("thurm-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ours = crate::current_target();
        // Dynamically linked helpers: not even to the very same Linux target.
        std::fs::write(dir.join("thurm"), elf(3)).unwrap();
        std::fs::write(dir.join("thurmd"), elf(3)).unwrap();
        assert!(!copyable("x86_64-unknown-linux-musl", Some(&dir)));
        assert!(!copyable("aarch64-unknown-linux-musl", Some(&dir)));
        if ours.contains("-linux-") {
            assert!(!copyable(ours, Some(&dir)));
            std::fs::write(dir.join("thurm"), elf(1)).unwrap();
            std::fs::write(dir.join("thurmd"), elf(1)).unwrap();
            assert!(copyable(ours, Some(&dir)));
        } else {
            // macOS: the same target is enough.
            assert!(copyable(ours, None));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_binaries_finds_nested_daemon_bundle() {
        let dir = std::env::temp_dir().join(format!("thurm-local-bins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = dir.join("Thurm Daemon.app/Contents/MacOS/thurmd");
        std::fs::create_dir_all(daemon.parent().unwrap()).unwrap();
        let cli = dir.join("thurm");
        std::fs::write(&cli, b"cli").unwrap();
        std::fs::write(&daemon, b"daemon").unwrap();
        assert_eq!(local_binaries(&dir), Some((cli, daemon)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    #[test]
    fn artifact_names_are_safe() {
        assert_eq!(
            artifact_name("0.2.0+412", "x86_64-unknown-linux-musl"),
            "thurm-0.2.0-412-x86_64-unknown-linux-musl.tar.gz"
        );
        assert_eq!(
            artifact_name("0.2.0-tip.3fa1c2e+413", "aarch64-unknown-linux-musl"),
            "thurm-0.2.0-tip.3fa1c2e-413-aarch64-unknown-linux-musl.tar.gz"
        );
    }

    #[test]
    fn daemon_status_parsed() {
        let d = parse_daemon_status(
            r#"{"running":true,"compatible":false,"error":"protocol mismatch: daemon 12, client 14"}"#,
        )
        .unwrap();
        assert_eq!(d.protocol, Some(12));
        assert!(!d.hot_upgrade);
        let d = parse_daemon_status(
            r#"{"running":true,"compatible":false,"error":"protocol mismatch: daemon 13, client 14"}"#,
        )
        .unwrap();
        assert!(d.hot_upgrade);
        let d = parse_daemon_status(
            r#"{"running":true,"pid":1,"panes":2,"restored":false,"build":"x","current":false}"#,
        )
        .unwrap();
        assert_eq!(d.protocol, Some(thurm_proto::PROTOCOL_VERSION));
        assert_eq!(d.build.as_deref(), Some("x"));
        assert!(!parse_daemon_status(r#"{"running":false}"#).unwrap().running);
        assert!(parse_daemon_status("garbage").is_none());
    }

    #[test]
    fn old_daemons_are_not_restarted_without_asking() {
        let ssh = Ssh::new("never-connected.invalid").unwrap();
        let old = DaemonState {
            running: true,
            protocol: Some(12),
            build: None,
            hot_upgrade: false,
        };
        assert_eq!(
            upgrade_daemon(&ssh, None, Some(&old), false),
            Err(UpgradeError::WouldStopPanes { protocol: 12 })
        );
    }

    #[test]
    fn archives_unpack() {
        let dir = std::env::temp_dir().join(format!("thurm-tar-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("thurm"), b"cli").unwrap();
        std::fs::write(dir.join("thurmd"), b"daemon").unwrap();
        let out = std::process::Command::new("tar")
            .args(["-czf", "-", "-C"])
            .arg(&dir)
            .args(["thurm", "thurmd"])
            .output()
            .unwrap();
        let (t, d, h) = unpack(&out.stdout).unwrap();
        assert_eq!((t.as_slice(), d.as_slice()), (&b"cli"[..], &b"daemon"[..]));
        assert!(h.is_none(), "an archive from before the Tailscale helper");
        std::fs::write(dir.join(TAILNET_HELPER), b"helper").unwrap();
        let out = std::process::Command::new("tar")
            .args(["-czf", "-", "-C"])
            .arg(&dir)
            .args(["thurm", "thurmd", TAILNET_HELPER])
            .output()
            .unwrap();
        let (_, _, h) = unpack(&out.stdout).unwrap();
        assert_eq!(h.as_deref(), Some(&b"helper"[..]));
        assert!(unpack(b"not an archive").is_err());
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(
            hex(&Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn upload_script_is_safe_to_quote() {
        crate::ssh::quote(UPLOAD).unwrap();
        crate::ssh::quote(UPLOAD_BUNDLE).unwrap();
    }

    #[test]
    fn bundle_upload_replaces_existing_bundle_and_flat_daemon() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("thurm-bundle-upload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        let bundle = src.join(DAEMON_BUNDLE);
        let macos = bundle.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(bundle.join("Contents/Info.plist"), b"<plist/>").unwrap();
        let exe = macos.join("thurmd");
        std::fs::write(&exe, b"#!/bin/sh\necho ok\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(daemon_bundle_dir(&exe), Some(bundle.clone()));
        assert_eq!(daemon_bundle_dir(&src.join("thurmd")), None);

        let archive = pack_bundle(&bundle).unwrap();
        let len = archive.len().to_string();
        let sum = hex(&Sha256::digest(&archive));

        let home = base.join("home");
        let dest_bin = home.join(".local/share/thurm/bin");
        std::fs::create_dir_all(&dest_bin).unwrap();
        // Pre-existing legacy flat thurmd and older bundle.
        std::fs::write(dest_bin.join("thurmd"), b"old flat").unwrap();
        std::fs::create_dir_all(dest_bin.join(DAEMON_BUNDLE).join("Contents")).unwrap();
        std::fs::write(dest_bin.join(DAEMON_BUNDLE).join("Contents/stale"), b"old").unwrap();

        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", UPLOAD_BUNDLE, "thurm", DAEMON_BUNDLE, &len, &sum])
            .env("THURM_HOME", &home)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&archive).unwrap();
        assert!(child.wait().unwrap().success());

        let installed = dest_bin.join(DAEMON_BUNDLE);
        assert!(installed.join("Contents/MacOS/thurmd").is_file());
        assert!(installed.join("Contents/Info.plist").is_file());
        assert!(!installed.join("Contents/stale").exists());
        assert!(!dest_bin.join("thurmd").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn json_after_startup_noise() {
        #[derive(serde::Deserialize)]
        struct T {
            a: u32,
        }
        let out = "Welcome to devbox!\n{ \"motd\": broken\n{\"a\": 3}\n";
        assert_eq!(json_line::<T>(out).unwrap().a, 3);
        assert!(json_line::<T>("only text\n").is_err());
    }

    #[test]
    fn unpack_creates_exclusive_0700_random_temp_dir_and_cleans_up_on_success_and_error() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = std::env::temp_dir().join(format!(
            "thurm-unpack-test-{}-{}",
            std::process::id(),
            random_hex_128().unwrap()
        ));
        std::fs::create_dir_all(&root).unwrap();

        // 1. Exclusive 0o700 creation + distinct random names.
        let d1 = create_private_temp_dir_in(&root, || {
            Ok(format!("thurm-artifact-{}", random_hex_128().unwrap()))
        })
        .unwrap();
        let d2 = create_private_temp_dir_in(&root, || {
            Ok(format!("thurm-artifact-{}", random_hex_128().unwrap()))
        })
        .unwrap();
        assert_ne!(d1, d2);
        let mode1 = std::fs::symlink_metadata(&d1).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode1, 0o700);
        std::fs::remove_dir_all(&d1).unwrap();
        std::fs::remove_dir_all(&d2).unwrap();

        // 2. Colliding pre-existing directory and symlink are never reused or followed.
        let decoy_dir = root.join("colliding-dir");
        std::fs::create_dir(&decoy_dir).unwrap();
        std::fs::write(decoy_dir.join("marker"), b"keep").unwrap();

        let target_dir = root.join("victim-target");
        std::fs::create_dir(&target_dir).unwrap();
        std::fs::write(target_dir.join("secret"), b"intact").unwrap();
        let decoy_link = root.join("colliding-link");
        symlink(&target_dir, &decoy_link).unwrap();

        let names = ["colliding-dir", "colliding-link", "fresh-dir"];
        let mut idx = 0;
        let chosen = create_private_temp_dir_in(&root, || {
            let n = names[idx];
            idx += 1;
            Ok(n.to_owned())
        })
        .unwrap();
        assert_eq!(chosen, root.join("fresh-dir"));
        assert_eq!(std::fs::read(decoy_dir.join("marker")).unwrap(), b"keep");
        assert_eq!(std::fs::read(target_dir.join("secret")).unwrap(), b"intact");
        std::fs::remove_dir_all(&chosen).unwrap();
        std::fs::remove_dir_all(&decoy_dir).unwrap();
        std::fs::remove_file(&decoy_link).unwrap();
        std::fs::remove_dir_all(&target_dir).unwrap();

        // 3. Cleanup on success and error, and O_NOFOLLOW rejects symlinks inside archive.
        let src = root.join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("thurm"), b"cli").unwrap();
        std::fs::write(src.join("thurmd"), b"daemon").unwrap();
        let valid_tar = std::process::Command::new("tar")
            .args(["-czf", "-", "-C"])
            .arg(&src)
            .args(["thurm", "thurmd"])
            .output()
            .unwrap()
            .stdout;
        std::fs::remove_dir_all(&src).unwrap();

        let stage = root.join("stage");
        std::fs::create_dir(&stage).unwrap();
        let (t, d, h) = unpack_in(&valid_tar, &stage).unwrap();
        assert_eq!((t.as_slice(), d.as_slice()), (&b"cli"[..], &b"daemon"[..]));
        assert!(h.is_none());
        assert_eq!(std::fs::read_dir(&stage).unwrap().count(), 0);

        assert!(unpack_in(b"not-a-tar-archive", &stage).is_err());
        assert_eq!(std::fs::read_dir(&stage).unwrap().count(), 0);

        // Symlink inside archive must be refused by O_NOFOLLOW.
        let evil_src = root.join("evil-src");
        let outside = root.join("outside-secret");
        std::fs::write(&outside, b"top-secret").unwrap();
        std::fs::create_dir(&evil_src).unwrap();
        symlink(&outside, evil_src.join("thurm")).unwrap();
        std::fs::write(evil_src.join("thurmd"), b"daemon").unwrap();
        let evil_tar = std::process::Command::new("tar")
            .args(["-czf", "-", "-C"])
            .arg(&evil_src)
            .args(["thurm", "thurmd"])
            .output()
            .unwrap()
            .stdout;
        assert!(unpack_in(&evil_tar, &stage).is_err());
        assert_eq!(std::fs::read_dir(&stage).unwrap().count(), 0);

        // Symlinked optional thurm-tailnet must also be refused, not silently skipped.
        let evil_tailnet = root.join("evil-tailnet");
        std::fs::create_dir(&evil_tailnet).unwrap();
        std::fs::write(evil_tailnet.join("thurm"), b"cli").unwrap();
        std::fs::write(evil_tailnet.join("thurmd"), b"daemon").unwrap();
        symlink(&outside, evil_tailnet.join(TAILNET_HELPER)).unwrap();
        let evil_tailnet_tar = std::process::Command::new("tar")
            .args(["-czf", "-", "-C"])
            .arg(&evil_tailnet)
            .args(["thurm", "thurmd", TAILNET_HELPER])
            .output()
            .unwrap()
            .stdout;
        assert!(unpack_in(&evil_tailnet_tar, &stage).is_err());
        assert_eq!(std::fs::read_dir(&stage).unwrap().count(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }
}
