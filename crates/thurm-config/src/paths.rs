use std::path::{Path, PathBuf};

/// `~/.config/thurm` (honoring `XDG_CONFIG_HOME` and `THURM_CONFIG_DIR`).
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("THURM_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(dir).join("thurm");
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/"))
        .join(".config")
        .join("thurm")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// Per-user state directory for snapshots
/// (`~/Library/Application Support/Thurm` on macOS and in the iOS app's container,
/// `~/.local/state/thurm` elsewhere).
pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("THURM_STATE_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(target_vendor = "apple")]
    {
        dirs::data_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("Thurm")
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        dirs::state_dir()
            .or_else(dirs::data_local_dir)
            .unwrap_or_else(std::env::temp_dir)
            .join("thurm")
    }
}

/// The directory plugins are found in: `plugins/` in the config directory.
pub fn plugins_dir() -> PathBuf {
    config_dir().join("plugins")
}

/// The directory custom themes are saved in: `themes/` in the config directory.
pub fn themes_dir() -> PathBuf {
    config_dir().join("themes")
}

/// `<state>-keys`, next to the state directory `state` and never inside it: a trailing
/// separator (`/srv/thurm/state/`) would otherwise make it `<state>/-keys`, which copies of the
/// state directory carry along with the evidence the key signs.
fn keys_beside(state: &Path) -> PathBuf {
    let mut name = state.components().collect::<PathBuf>().into_os_string();
    name.push("-keys");
    PathBuf::from(name)
}

/// Where the daemon keeps the key that digests and seals saved program resume records: outside
/// the state directory, so `session.json` and a copy of it never carry what opens them.
/// `THURM_KEY_DIR` overrides it; with `THURM_STATE_DIR` set it is that directory's `-keys`
/// sibling, else `~/Library/Application Support/Thurm Keys` on macOS and
/// `~/.local/share/thurm/keys` elsewhere (the data directory, not the state or config one).
/// A default that falls inside the state directory (`XDG_DATA_HOME` and `XDG_STATE_HOME` the
/// same directory) gives way to the `-keys` sibling; an override inside it is an error.
pub fn resume_key_dir() -> Result<PathBuf, String> {
    let state = state_dir();
    let over = std::env::var_os("THURM_KEY_DIR").map(PathBuf::from);
    let default = if std::env::var_os("THURM_STATE_DIR").is_some() {
        keys_beside(&state)
    } else {
        default_key_dir()
    };
    key_dir_outside(&state, over, default)
}

#[cfg(target_vendor = "apple")]
fn default_key_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Thurm Keys")
}

#[cfg(not(target_vendor = "apple"))]
fn default_key_dir() -> PathBuf {
    dirs::data_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("thurm")
        .join("keys")
}

/// `over` (or else `default`, or else `state`'s `-keys` sibling) unless it resolves to `state`
/// or a directory in it, symlinks followed as far as the paths exist. What it returns is the
/// resolved path, the one that was checked.
fn key_dir_outside(
    state: &Path,
    over: Option<PathBuf>,
    default: PathBuf,
) -> Result<PathBuf, String> {
    // A path that does not resolve (a dangling symlink on it) counts as inside.
    let outside = {
        let state = resolve_existing(state);
        move |dir: &Path| {
            resolve_existing(dir).filter(|d| state.as_ref().is_some_and(|s| !d.starts_with(s)))
        }
    };
    if let Some(dir) = over {
        return outside(&dir).ok_or_else(|| {
            format!(
                "THURM_KEY_DIR {} is inside the state directory {} or does not resolve",
                dir.display(),
                state.display()
            )
        });
    }
    if let Some(dir) = outside(&default) {
        return Ok(dir);
    }
    outside(&keys_beside(state)).ok_or_else(|| {
        format!(
            "no key directory outside the state directory {}",
            state.display()
        )
    })
}

/// `path` made absolute and resolved component by component the way the system does: each
/// symlink is followed before a `..` after it applies, and the part that does not exist yet is
/// appended as named. `None` when a dangling symlink is on it (where it leads is not known).
fn resolve_existing(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut abs = std::env::current_dir().unwrap_or_default();
    abs.push(path);
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => continue,
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
        match std::fs::canonicalize(&out) {
            Ok(real) => out = real,
            // Missing, not a dangling symlink: the rest is made as named.
            Err(_) if std::fs::symlink_metadata(&out).is_err() => {}
            Err(_) => return None,
        }
    }
    Some(out)
}

/// Where the app keeps its end of each remote tunnel (`<name>.sock`) and the tunnel's state
/// (`<name>.state`, read by `thurm --remote`): `~/Library/Caches/Thurm/remote` on macOS,
/// `$XDG_CACHE_HOME/thurm/remote` elsewhere. `THURM_REMOTE_DIR` overrides it.
pub fn remote_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("THURM_REMOTE_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(target_vendor = "apple")]
    let base = dirs::cache_dir().map(|d| d.join("Thurm"));
    #[cfg(not(target_vendor = "apple"))]
    let base = dirs::cache_dir().map(|d| d.join("thurm"));
    base.unwrap_or_else(std::env::temp_dir).join("remote")
}

/// The local end of `name`'s tunnel.
pub fn remote_socket_path(name: &str) -> PathBuf {
    remote_dir().join(format!("{name}.sock"))
}

/// Left by adding `name` (`thurm remote add`, Add Host…): the app opens a first workspace on
/// the host when it connects with no panes, and removes the file once it has connected.
pub fn remote_added_path(name: &str) -> PathBuf {
    remote_dir().join(format!("{name}.added"))
}

/// Marks `name` as just added (see [`remote_added_path`]).
pub fn mark_remote_added(name: &str) -> std::io::Result<()> {
    let path = remote_added_path(name);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, b"")
}

/// Whether `name` was just added, keeping the mark.
pub fn remote_added(name: &str) -> bool {
    remote_added_path(name).exists()
}

/// Whether `name` was just added, forgetting it: true once.
pub fn take_remote_added(name: &str) -> bool {
    std::fs::remove_file(remote_added_path(name)).is_ok()
}

/// This user's daemon identifier (`daemon-id` in [`state_dir`]): made up once, then the same
/// for every daemon and `thurm` of the user on this machine, across restarts and upgrades.
pub fn daemon_id() -> std::io::Result<String> {
    daemon_id_in(&state_dir())
}

fn daemon_id_in(dir: &Path) -> std::io::Result<String> {
    use std::io::{Read, Write};
    let path = dir.join("daemon-id");
    let read = |p: &Path| -> std::io::Result<Option<String>> {
        let id = std::fs::read_to_string(p)?.trim().to_owned();
        Ok((!id.is_empty()).then_some(id))
    };
    if let Ok(Some(id)) = read(&path) {
        return Ok(id);
    }
    std::fs::create_dir_all(dir)?;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    // Written beside it and linked into place: of two first runs at once, one id wins and
    // both return it.
    let tmp = dir.join(format!("daemon-id.{id}"));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(id.as_bytes())?;
        f.write_all(b"\n")?;
    }
    let linked = std::fs::hard_link(&tmp, &path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(id),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read(&path)?
            .ok_or_else(|| std::io::Error::other(format!("{} is empty", path.display()))),
        Err(e) => Err(e),
    }
}

/// The tunnel state the app writes for `name` (JSON, see `thurm-remote`).
pub fn remote_state_path(name: &str) -> PathBuf {
    remote_dir().join(format!("{name}.state"))
}

pub fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// Locate an executable on `PATH` (plus common macOS install locations that GUI apps miss).
pub fn which(exe: &str) -> Option<PathBuf> {
    if exe.contains('/') {
        let p = expand_home(exe);
        return p.is_file().then_some(p);
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    for extra in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "~/.local/bin",
        "~/.npm-global/bin",
        "~/.bun/bin",
        "~/.cargo/bin",
    ] {
        dirs.push(expand_home(extra));
    }
    dirs.into_iter().map(|d| d.join(exe)).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_directory_is_never_inside_the_state_directory() {
        let base = std::env::temp_dir().join(format!("thurm-keydir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("share/thurm")).unwrap();
        let base = std::fs::canonicalize(base).unwrap();
        let state = base.join("share/thurm");
        // XDG_STATE_HOME and XDG_DATA_HOME the same directory: the default gives way.
        assert_eq!(
            key_dir_outside(&state, None, state.join("keys")).unwrap(),
            base.join("share/thurm-keys")
        );
        // A state directory not made yet, under a symlinked parent: the path that was checked.
        std::os::unix::fs::symlink(base.join("share"), base.join("alias")).unwrap();
        let new_state = base.join("alias/new/state");
        assert_eq!(
            key_dir_outside(&new_state, None, base.join("share/new/state/k")).unwrap(),
            base.join("share/new/state-keys")
        );
        // A symlink into a directory of the state one, then `..`: the system follows the
        // symlink first, and so does the check.
        std::fs::create_dir_all(base.join("share/thurm/subdir")).unwrap();
        std::fs::create_dir_all(base.join("config")).unwrap();
        std::os::unix::fs::symlink(base.join("share/thurm/subdir"), base.join("config/link"))
            .unwrap();
        std::os::unix::fs::symlink("../share/thurm/subdir", base.join("config/rel")).unwrap();
        // A dangling symlink: where it leads is not known.
        std::os::unix::fs::symlink(base.join("nowhere"), base.join("config/dangling")).unwrap();
        // An override inside it, through an alias or `..`, is refused; one beside it is kept.
        for over in [
            "alias/thurm/keys",
            "share/thurm",
            "share/x/../thurm/keys",
            "config/link/../keys",
            "config/link/../../thurm/keys",
            "config/rel/../keys",
            "config/rel/../new/../keys",
            "config/dangling/../keys",
        ] {
            assert!(
                key_dir_outside(&state, Some(base.join(over)), base.join("d")).is_err(),
                "{over}"
            );
        }
        assert_eq!(
            key_dir_outside(&state, Some(base.join("share/thurm-k")), base.join("d")).unwrap(),
            base.join("share/thurm-k")
        );
        assert_eq!(
            key_dir_outside(
                &state,
                Some(base.join("config/link/../../k")),
                base.join("d")
            )
            .unwrap(),
            base.join("share/k")
        );
        assert_eq!(
            key_dir_outside(&state, None, base.join("d")).unwrap(),
            base.join("d")
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn the_key_directory_is_beside_the_state_directory() {
        for state in [
            "/srv/thurm/state",
            "/srv/thurm/state/",
            "/srv/thurm/state//",
            "/srv/thurm/./state/",
        ] {
            assert_eq!(
                keys_beside(Path::new(state)),
                Path::new("/srv/thurm/state-keys"),
                "{state}"
            );
        }
    }

    #[test]
    fn the_daemon_id_is_made_once_and_kept() {
        let dir = std::env::temp_dir().join(format!("thurm-did-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = daemon_id_in(&dir).unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(daemon_id_in(&dir).unwrap(), first);
        // Of several made at once, every caller gets the one that was kept.
        let ids: Vec<String> = (0..8)
            .map(|_| {
                let d = dir.join("race");
                std::thread::spawn(move || daemon_id_in(&d).unwrap())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        assert!(ids.iter().all(|i| *i == ids[0]), "{ids:?}");
        assert_ne!(ids[0], first);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
