//! What allowing a phone changes on this host: its SSH key in `authorized_keys` and its Iroh peer
//! in the daemon.

use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use thurm_client::Client;
use thurm_iroh::pair::{HostState, REGISTRATION_PREFIX};
use thurm_proto::{IrohStatus, Request, Response};
use thurm_remote::pairing::{
    self, DeviceKey, KEY_OPTIONS, OnConflict, PairingError, PendingPushRevokes, PushCleanupClient,
};
use thurm_remote::{RemoteExec, SshError};

const DAEMON_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a daemon that saved a peer may take to serve it: its Iroh helper restarts by itself.
const IROH_RECOVERY: Duration = Duration::from_secs(4);
/// This host in the record of pending push cleanups, whose other keys start with `remote:`.
const LOCAL_KEY: &str = "local";
/// The app cuts longer names, which would undo a suggested ending.
const MAX_NAME: usize = 64;

/// The daemon's part in adding a phone.
pub trait Daemon {
    fn iroh(&self) -> Result<IrohStatus, String>;
    /// Drops the phones named `device`: connections, push registrations and Iroh peers.
    fn revoke_phone(&self, device: &str) -> Result<(), String>;
    fn authorize_peer(&self, name: &str, endpoint_id: &str) -> Result<IrohStatus, String>;
}

impl Daemon for Client {
    fn iroh(&self) -> Result<IrohStatus, String> {
        iroh_status(self.request_timeout(Request::IrohStatus, Some(DAEMON_TIMEOUT)))
    }

    fn revoke_phone(&self, device: &str) -> Result<(), String> {
        let request = Request::RevokePhone {
            name: device.to_owned(),
        };
        match self.request_timeout(request, Some(DAEMON_TIMEOUT)) {
            Ok(Response::Ok) => Ok(()),
            Ok(_) => Err("unexpected response".into()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn authorize_peer(&self, name: &str, endpoint_id: &str) -> Result<IrohStatus, String> {
        let request = Request::IrohAuthorizePeer {
            name: name.to_owned(),
            endpoint_id: endpoint_id.to_owned(),
        };
        iroh_status(self.request_timeout(request, Some(DAEMON_TIMEOUT)))
    }
}

pub fn iroh_status<E: std::fmt::Display>(
    response: Result<Response, E>,
) -> Result<IrohStatus, String> {
    match response {
        Ok(Response::IrohStatus(status)) => Ok(status),
        Ok(_) => Err("unexpected response".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Revokes a device's name but keeps the Iroh peers in `keep`.
struct Cleanup<'a> {
    daemon: &'a dyn Daemon,
    keep: Vec<String>,
}

impl PushCleanupClient for Cleanup<'_> {
    fn revoke_phone(&self, device: &str) -> Result<(), String> {
        self.daemon.revoke_phone(device)?;
        for peer in &self.keep {
            self.daemon
                .authorize_peer(device, peer)
                .map_err(|e| format!("its earlier Iroh access was not restored: {e}"))?;
        }
        Ok(())
    }
}

/// Runs scripts on this machine, in a process group of their own: Ctrl-C must not cut an edit of
/// `authorized_keys` short.
struct LocalExec<'a>(&'a PathBuf);

impl RemoteExec for LocalExec<'_> {
    /// The scripts in `pairing` bound their own waits and read no input.
    fn run(
        &self,
        script: &str,
        args: &[&str],
        _input: Option<&[u8]>,
        _timeout: Duration,
    ) -> Result<String, SshError> {
        let out = Command::new("/bin/sh")
            .args(["-c", script, "thurm"])
            .args(args)
            .env("THURM_HOME", self.0)
            .stdin(Stdio::null())
            .process_group(0)
            .output()
            .map_err(|e| SshError::Attention(format!("sh: {e}")))?;
        match out.status.code() {
            Some(0) => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
            code => Err(SshError::Remote {
                code: code.unwrap_or(-1),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            }),
        }
    }
}

/// What a phone asks to be added with: an SSH key line, a `thurm-iroh:` line, or both under one
/// name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub device: String,
    pub key: Option<DeviceKey>,
    pub peer: Option<String>,
}

impl Registration {
    pub fn parse(text: &str) -> Option<Self> {
        let (mut key, mut peer) = (None, None);
        let mut device: Option<String> = None;
        for line in text.trim().lines() {
            let name = if let Some(rest) = line.strip_prefix(REGISTRATION_PREFIX) {
                let (id, name) = rest.split_once(' ')?;
                pairing::validate_device_name(name).ok()?;
                let id = thurm_config::validate_iroh_endpoint_id(id).ok()?;
                if peer.replace(id).is_some() {
                    return None;
                }
                name.to_owned()
            } else {
                let parsed = DeviceKey::parse(line).ok()?;
                let name = parsed.device.clone();
                if key.replace(parsed).is_some() {
                    return None;
                }
                name
            };
            if device.get_or_insert_with(|| name.clone()) != &name {
                return None;
            }
        }
        // The user approves by this name: nothing in it may hide or reorder text.
        let device = device.filter(|d| d.chars().all(|c| c.is_ascii_graphic()))?;
        Some(Self { device, key, peer })
    }
}

/// How adding a phone went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub state: HostState,
    /// The routes the phone can use now.
    pub routes: Vec<&'static str>,
    /// For the phone, which shows it.
    pub message: Option<String>,
    /// For the user of this host.
    pub notes: Vec<String>,
    pub added: Added,
    /// The daemon allows the phone's Iroh id, whether it serves now or not.
    pub iroh_saved: bool,
}

/// The credentials a pairing put on this host, which is all that removing the phone takes back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Added {
    pub key: Option<DeviceKey>,
    pub peer: Option<String>,
    /// The phone had other access here before, which stays.
    pub earlier: bool,
}

impl Added {
    pub fn any(&self) -> bool {
        self.key.is_some() || self.peer.is_some()
    }
}

impl Outcome {
    pub fn summary(&self, device: &str) -> String {
        match self.state {
            HostState::Failed => format!("{device} was not added."),
            _ if self.routes.is_empty() => format!("{device} needs one more step."),
            _ => format!(
                "{device} can use this host now, over {}.",
                super::list(&self.routes)
            ),
        }
    }
}

/// What other devices with a phone's name have here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Taken {
    keys: Vec<DeviceKey>,
    peers: Vec<String>,
}

impl Taken {
    pub fn any(&self) -> bool {
        !self.keys.is_empty() || !self.peers.is_empty()
    }
}

/// An Iroh peer the daemon allows.
struct Peer {
    /// As `RevokePhone` compares it.
    name: String,
    id: String,
    /// Allowed by the config file, which the daemon does not change.
    fixed: bool,
}

/// The host a phone is added to. `tailnet`, `iroh` and `ssh` are the routes the phone was given.
pub struct Host<'a> {
    pub name: String,
    pub tailnet: bool,
    pub iroh: bool,
    pub ssh: bool,
    pub daemon: &'a dyn Daemon,
    /// Holds `.ssh/authorized_keys`.
    pub home: PathBuf,
    pub pending: PendingPushRevokes,
}

impl Host<'_> {
    /// Whether `registration` has what one of the routes needs.
    pub fn usable(&self, registration: &Registration) -> bool {
        self.tailnet
            || (self.iroh && registration.peer.is_some())
            || (self.ssh && registration.key.is_some())
    }

    /// Looks at both the SSH keys and the Iroh peers, since a name is revoked in both. A credential
    /// of a kind the phone did not send is its own only when another one matches.
    pub fn taken(&self, registration: &Registration) -> Result<Taken, String> {
        let (mut mine, mut keys) = (false, Vec::new());
        let named = |name: &str| name == registration.device;
        for key in self.keys().into_iter().filter(|k| named(&k.device)) {
            match &registration.key {
                Some(own) if own.key == key.key => mine = true,
                _ => keys.push(key),
            }
        }
        let mut peers = Vec::new();
        for peer in self.peers()?.into_iter().filter(|p| named(&p.name)) {
            if registration.peer.as_ref() == Some(&peer.id) {
                mine = true;
            } else {
                peers.push(peer.id);
            }
        }
        if mine && registration.key.is_none() {
            keys.clear();
        }
        if mine && registration.peer.is_none() {
            peers.clear();
        }
        Ok(Taken { keys, peers })
    }

    /// The first of `NAME-2`, `NAME-3`, … that no device has.
    pub fn free_name(&self, device: &str) -> String {
        let used: Vec<String> = self
            .keys()
            .into_iter()
            .map(|k| k.device)
            .chain(self.peers().unwrap_or_default().into_iter().map(|p| p.name))
            .collect();
        (2u32..)
            .map(|n| {
                let suffix = format!("-{n}");
                let end = device.floor_char_boundary(MAX_NAME - suffix.len());
                format!("{}{suffix}", &device[..end])
            })
            .find(|name| !used.contains(name))
            .unwrap_or_default()
    }

    /// Thurm's device keys. An unreadable file has none here, and the edit refuses it too.
    fn keys(&self) -> Vec<DeviceKey> {
        std::fs::read_to_string(self.home.join(".ssh/authorized_keys"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.strip_prefix(KEY_OPTIONS)?.strip_prefix(' '))
            .filter_map(|line| DeviceKey::parse(line).ok())
            .collect()
    }

    fn has_key(&self, key: &DeviceKey) -> bool {
        self.keys().iter().any(|k| k.key == key.key)
    }

    fn peers(&self) -> Result<Vec<Peer>, String> {
        self.daemon.iroh().map(named_peers)
    }

    /// Revokes `device` by name, except for the paired Iroh peers `keep` picks.
    fn cleanup(&self, device: &str, keep: impl Fn(&str) -> bool) -> Result<Cleanup<'_>, String> {
        let keep = self
            .peers()?
            .into_iter()
            .filter(|p| !p.fixed && p.name == device && keep(&p.id))
            .map(|p| p.id)
            .collect();
        Ok(Cleanup {
            daemon: self.daemon,
            keep,
        })
    }

    /// Adds the phone on the routes in the code. Call only once the user allowed it, with `replace`
    /// when that was the question.
    pub fn admit(&self, registration: &Registration, replace: bool) -> Outcome {
        let device = &registration.device;
        let mut out = Outcome {
            state: HostState::Failed,
            routes: Vec::new(),
            message: None,
            notes: Vec::new(),
            added: Added::default(),
            iroh_saved: false,
        };
        if self.tailnet {
            out.routes.push("Tailscale");
            out.state = HostState::Added;
        }
        let refuse = |mut out: Outcome, why: String| {
            out.message = Some(why.clone());
            out.notes.push(why);
            out
        };
        // A route can go away while the question is open. Without one for this phone, replacing the
        // other device would only take that one off.
        if !self.usable(registration) {
            return refuse(
                out,
                format!(
                    "{device} has no way to reach this host right now, so nothing was changed. Pair again."
                ),
            );
        }
        let (taken, before) = match (self.taken(registration), self.peers()) {
            (Ok(taken), Ok(before)) => (taken, before),
            (Err(e), _) | (_, Err(e)) => {
                return refuse(out, format!("The Thurm daemon does not answer: {e}"));
            }
        };
        let just_taken = format!(
            "Another device named {device} was just added, so nothing was changed. Pair again."
        );
        if taken.any() && !replace {
            return refuse(out, just_taken);
        }
        let had_key = registration.key.as_ref().is_some_and(|k| self.has_key(k));
        let had_peer = |id: &String| before.iter().any(|p| p.id == *id);
        out.added.earlier = had_key || registration.peer.as_ref().is_some_and(had_peer);
        let own_peer = |id: &str| registration.peer.as_deref() == Some(id);

        let mut problems = Vec::new();
        let mut by_hand = None;
        let mut revoke = false;
        // The SSH key first: replacing one revokes the name, which would drop a peer added before.
        let exec = LocalExec(&self.home);
        if self.ssh
            && let Some(key) = &registration.key
        {
            let edited = pairing::authorize_with_push_cleanup(
                &exec,
                key,
                "this host",
                &self.pending,
                LOCAL_KEY,
                if replace {
                    OnConflict::Replace
                } else {
                    OnConflict::Refuse
                },
                || self.cleanup(device, own_peer),
            );
            let mut works = self.has_key(key);
            match edited {
                Ok(_) => works = true,
                Err(PairingError::CleanupPending(why)) => {
                    works = true;
                    problems.push(why);
                }
                Err(PairingError::WouldReplace) => return refuse(out, just_taken),
                // The user added it by hand before.
                Err(PairingError::NotWritable { .. }) if taken.keys.is_empty() && works => {}
                Err(PairingError::NotWritable { nixos }) => {
                    works = false;
                    by_hand = Some(add_by_hand(key, nixos, !taken.keys.is_empty()));
                }
                Err(e) => problems.push(format!("SSH: {e}")),
            }
            if works {
                out.routes.push("SSH");
                out.added.key = (!had_key).then(|| key.clone());
            }
        } else {
            revoke = !taken.keys.is_empty();
            for key in &taken.keys {
                if let Err(e) = pairing::revoke_key(&exec, key) {
                    problems.push(format!("The other {device}'s SSH key is still there: {e}"));
                }
            }
        }

        // Again, now that replacing an SSH key may have revoked the name.
        let left = self.taken(registration);
        let cleared = match &left {
            Err(e) => Err(format!("The Thurm daemon does not answer: {e}")),
            Ok(left) if !replace && !left.peers.is_empty() => Err(format!(
                "Another device named {device} was just added over Iroh, so this one was not. Pair again."
            )),
            Ok(left) if revoke || !left.peers.is_empty() => self
                .cleanup(device, own_peer)
                .and_then(|c| c.revoke_phone(device))
                .map_err(|e| format!("The other {device} was not removed: {e}")),
            Ok(_) => Ok(()),
        };
        let mut recovering = false;
        match (&registration.peer, cleared) {
            (_, Err(why)) => problems.push(why),
            (Some(peer), Ok(())) if self.iroh => {
                let fixed = before.iter().any(|p| p.fixed && p.id == *peer);
                let (saved, serving, error) = self.authorize_peer(device, peer, fixed);
                out.iroh_saved = saved;
                if saved && !had_peer(peer) {
                    out.added.peer = Some(peer.clone());
                }
                if serving {
                    out.routes.insert(usize::from(self.tailnet), "Iroh");
                } else if saved {
                    recovering = true;
                    problems.push(format!(
                        "Iroh is not running on {} right now. Connect once `thurm iroh status` there says it runs.",
                        self.name
                    ));
                }
                problems.extend(error.map(|e| format!("Iroh: {e}")));
                if self.peers().is_ok_and(|peers| {
                    peers
                        .iter()
                        .any(|p| p.fixed && p.name == *device && p.id != *peer)
                }) {
                    out.notes.push(format!(
                        "Another device named {device} is still allowed by [[iroh.listen.peers]] in config.toml. Remove it there."
                    ));
                }
            }
            _ => {}
        }

        out.state = if !out.routes.is_empty() {
            HostState::Added
        } else if by_hand.is_some() || recovering {
            HostState::Manual
        } else {
            HostState::Failed
        };
        let mut message = problems.clone();
        if by_hand.is_some() {
            message.push(format!(
                "For SSH, add the key by hand: {} shows what to add.",
                self.name
            ));
        }
        out.message = (!message.is_empty()).then(|| message.join(" "));
        out.notes.splice(0..0, problems);
        out.notes.extend(by_hand);
        out
    }

    /// Whether the daemon saved the peer, whether it serves it, and what went wrong. A `fixed` peer
    /// gets no second entry, which would outlast the one in the config file.
    fn authorize_peer(
        &self,
        device: &str,
        peer: &str,
        fixed: bool,
    ) -> (bool, bool, Option<String>) {
        let (mut status, mut error) = if fixed {
            (self.daemon.iroh(), None)
        } else {
            match self.daemon.authorize_peer(device, peer) {
                Ok(status) => (Ok(status), None),
                // It can fail after it saved the peer.
                Err(e) => (self.daemon.iroh(), Some(e)),
            }
        };
        let until = Instant::now() + IROH_RECOVERY;
        let (mut saved, mut again) = (false, false);
        loop {
            if let Ok(now) = status {
                let serving = now.running;
                saved = named_peers(now).iter().any(|p| p.id == peer);
                if serving && saved {
                    if error.is_none() || again {
                        return (true, true, error);
                    }
                    // Serving it does not mean that it is safely on disk. Saving it again tells, and
                    // can stop the listener.
                    again = true;
                    let retried = self.daemon.authorize_peer(device, peer);
                    error = retried.as_ref().err().cloned();
                    status = retried.or_else(|_| self.daemon.iroh());
                    continue;
                }
            }
            if !saved || Instant::now() >= until {
                return (saved, false, error);
            }
            std::thread::sleep(Duration::from_millis(200));
            status = self.daemon.iroh();
        }
    }

    /// Takes back what a pairing added for `device`.
    pub fn remove(&self, device: &str, added: &Added) -> Result<(), String> {
        let key = added.key.as_ref().map_or(Ok(()), |key| {
            pairing::revoke_key(&LocalExec(&self.home), key)
                .map_err(|e| format!("its SSH key is still there: {e}"))
        });
        // By name, which also ends its open connections.
        let peer = self
            .cleanup(device, |id| added.peer.as_deref() != Some(id))
            .and_then(|c| c.revoke_phone(device))
            .map_err(|e| format!("the daemon did not remove it: {e}"));
        match (key, peer) {
            (Err(key), Err(peer)) => Err(format!("{key}; {peer}")),
            (key, peer) => key.and(peer),
        }
    }
}

fn named_peers(status: IrohStatus) -> Vec<Peer> {
    status
        .paired_peers
        .into_iter()
        .map(|p| Peer {
            name: p.name.unwrap_or_default().replace(' ', "-"),
            id: p.endpoint_id,
            fixed: p.source != "paired",
        })
        .collect()
}

fn add_by_hand(key: &DeviceKey, nixos: bool, replaces: bool) -> String {
    let device = &key.device;
    let mut text = if nixos {
        format!(
            "Thurm cannot change ~/.ssh/authorized_keys here. For SSH, add {device}'s key to your NixOS configuration:\n\n{}",
            pairing::nixos_snippet(key)
        )
    } else {
        format!(
            "Thurm cannot change ~/.ssh/authorized_keys here. For SSH, add this line to it:\n\n{}",
            key.line()
        )
    };
    if replaces {
        text.push_str(&format!(
            "\n\nRemove the other line that ends in {}{device}.",
            pairing::COMMENT_PREFIX
        ));
    }
    text
}
