//! `thurm remote …`, `thurm --remote NAME …` and `thurm handoff`.
//!
//! The CLI never keeps a tunnel of its own: `--remote` goes through the socket the app
//! forwards (`~/Library/Caches/Thurm/remote/<name>.sock`), and says so when the app is not
//! connected to that host.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use thurm_client::{Client, ClientError, ConnectOptions};
use thurm_config::{Config, DirectTransport, RemoteConfig, RemoteMode};
use thurm_proto::{
    CreatePane, DiscoveredPeer, PaneSize, PeerProbeStatus, Request, Response,
    TailnetDiscoverOptions, UiCommand,
};
use thurm_remote::add::{self, AddError, Address, Candidate};
use thurm_remote::direct::{
    HostKeyTrustStatus, ResolveOptions, ResolvedDirectTarget,
    resolve_direct_target_with_options,
};
use thurm_remote::doctor::{self, Report, State};
use thurm_remote::handoff::{self, Registry, SshHost};
use thurm_remote::install;
use thurm_remote::tunnel::{Phase, Status};
use thurm_remote::{Ssh, ThurmInfo};

type R = Result<ExitCode, Box<dyn std::error::Error>>;

fn remote_config(name: &str) -> Result<RemoteConfig, String> {
    let cfg = Config::load().map_err(|e| e.to_string())?;
    cfg.remote(name).cloned().ok_or_else(|| {
        let known: Vec<&str> = cfg.remote.iter().map(|r| r.name.as_str()).collect();
        if known.is_empty() {
            format!("no remote named {name:?} (add one with `thurm remote add {name} <address>`)")
        } else {
            format!(
                "no remote named {name:?} (configured: {})",
                known.join(", ")
            )
        }
    })
}

/// A client for `name`'s daemon through the app's tunnel.
pub fn connect_remote(name: &str) -> Result<Arc<Client>, Box<dyn std::error::Error>> {
    let remote = remote_config(name)?;
    if remote.mode == RemoteMode::Direct {
        return Err(format!(
            "host '{name}' uses mode = \"direct\" (no thurmd daemon); --remote requires a thurmd host"
        )
        .into());
    }
    let socket = thurm_config::remote_socket_path(name);
    let state = Status::read(name);
    if let Some(s) = &state
        && s.phase != Phase::Connected
    {
        return Err(not_connected(name, Some(s)).into());
    }
    let client = Client::connect_with(
        ConnectOptions {
            socket,
            spawn_daemon: None,
            client_name: "thurm-cli",
            ui: false,
        },
        &[
            thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT,
            thurm_proto::CAP_OPAQUE_LAYOUT_NODES,
        ],
        |_| {},
        || {},
    );
    match client {
        Ok(c) => Ok(c),
        Err(ClientError::Connect(_)) => Err(not_connected(name, state.as_ref()).into()),
        Err(e) => Err(e.into()),
    }
}

fn not_connected(name: &str, s: Option<&Status>) -> String {
    match s {
        Some(s) => {
            let mut m = format!(
                "{name} is not connected in Thurm (state: {})",
                s.phase.label()
            );
            if let Some(msg) = &s.message {
                m.push_str(&format!(": {}", first_line(msg)));
            }
            m
        }
        None => format!(
            "{name} is not connected in Thurm (the app is not running or has not reached it)"
        ),
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or(s)
}

/// Asks on the terminal. Without one (and without `--yes`/`--no`) there is nobody to answer:
/// that is an error naming the question, not a silent "no".
fn ask(question: &str, default_yes: bool, assume: Option<bool>) -> Result<bool, String> {
    if let Some(a) = assume {
        return Ok(a);
    }
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "{question}\n(not a terminal, so nobody can answer: rerun with --yes or --no, or in a terminal)"
        ));
    }
    print!("{question} [{}] ", if default_yes { "Y/n" } else { "y/N" });
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return Ok(false);
    }
    Ok(match line.trim().to_ascii_lowercase().as_str() {
        "" => default_yes,
        "y" | "yes" => true,
        _ => false,
    })
}

/// `thurm` and `thurmd` next to this executable (the app's Contents/Helpers, or the
/// install directory), for installing on a Mac.
fn local_bins() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

/// Tells the app (through the local daemon) that the config changed. Returns whether a Thurm
/// window is open to pick it up.
pub(crate) fn reload_app() -> bool {
    match Client::connect(
        ConnectOptions {
            client_name: "thurm-cli",
            ..Default::default()
        },
        |_| {},
        || {},
    ) {
        Ok(c) => {
            let _ = c.request(Request::ReloadConfig);
            c.request(Request::CheckUi).is_ok()
        }
        Err(_) => false,
    }
}

/// The last thing `remote add` says: where the new host shows up.
fn added_sentence(name: &str, app_open: bool) -> String {
    if app_open {
        format!(
            "Thurm connects to {name} now, and opens a workspace on it in the sidebar once it is \
             connected."
        )
    } else {
        format!(
            "Thurm connects to {name} when it next opens, and opens a workspace on it in the \
             sidebar then."
        )
    }
}

#[derive(Default)]
pub struct AddOptions {
    pub name: String,
    /// `user@host`, an ssh `Host` alias, `ssh://…`, a `*.ts.net` name, or a `wss://` or `ws://`
    /// address. With `--tailnet`, the ssh target.
    pub address: String,
    pub socket: Option<String>,
    /// `--tailnet`: `Some("")` without a value (the target is the peer's name).
    pub tailnet: Option<String>,
    /// Peer-to-peer Iroh EndpointId (`--iroh`).
    pub iroh: Option<String>,
    /// Optional custom `https://` Iroh relay URL (`--iroh-relay`).
    pub iroh_relay: Option<String>,
    /// Sidebar icon for this host (`--icon`).
    pub icon: Option<String>,
    /// Named `[wireguard.<profile>]` tunnel profile (`--wireguard`).
    pub wireguard: Option<String>,
    /// Connection mode (`thurmd` or `direct`).
    pub mode: RemoteMode,
    /// Direct transport (`--transport` for `--mode direct`).
    pub transport: Option<DirectTransport>,
    /// SSH username override (`--user` for `--mode direct`).
    pub user: Option<String>,
    /// Private key path (`--identity-file` for `--mode direct`).
    pub identity_file: Option<String>,
    /// Pinned host key fingerprints (`--host-key` for `--mode direct`).
    pub host_keys: Vec<String>,
    /// Remote `mosh-server` binary path (`--mosh-server` for `--mode direct`).
    pub mosh_server: Option<String>,
    /// Mosh UDP port or `START:END` range (`--mosh-ports` for `--mode direct`).
    pub mosh_ports: Option<String>,
    /// Answer every question (`--yes` / `--no`), for scripts.
    pub assume: Option<bool>,
}

/// An add that failed: its sentence, then what was said.
fn failed(e: AddError) -> Box<dyn std::error::Error> {
    e.with_detail().into()
}

pub fn add(o: AddOptions) -> R {
    thurm_config::validate_remote_name(&o.name)?;
    if let Some(icon) = &o.icon {
        thurm_config::validate_remote_icon(icon)?;
    }
    let wireguard = o
        .wireguard
        .as_deref()
        .map(|wg| {
            let trimmed = wg.trim();
            thurm_config::validate_wireguard_name(trimmed)?;
            Ok::<_, String>(trimmed.to_owned())
        })
        .transpose()?;
    let cfg = Config::load()?;
    if cfg.remote(&o.name).is_some() {
        return Err(format!("a remote named {:?} exists already", o.name).into());
    }
    if let Some(wg) = &wireguard
        && cfg.wireguard(wg).is_none()
    {
        return Err(unknown_wireguard_error(&cfg, wg).into());
    }
    if o.iroh_relay.is_some() && o.iroh.is_none() {
        return Err("--iroh-relay requires --iroh".into());
    }
    if o.mode == RemoteMode::Direct {
        if o.iroh.is_some() {
            return Err("--iroh requires --mode thurmd (not --mode direct)".into());
        }
        return add_direct(&o, wireguard.as_deref(), &cfg);
    }
    if o.transport.is_some()
        || o.user.is_some()
        || o.identity_file.is_some()
        || !o.host_keys.is_empty()
        || o.mosh_server.is_some()
        || o.mosh_ports.is_some()
    {
        return Err(
            "--transport, --user, --identity-file, --host-key, --mosh-server, and --mosh-ports require --mode direct"
                .into(),
        );
    }
    if o.tailnet.is_some() && wireguard.is_some() {
        return Err("cannot combine tailnet and wireguard transports".into());
    }
    if o.tailnet.is_some() && o.iroh.is_some() {
        return Err("cannot combine tailnet and iroh transports".into());
    }
    if o.iroh.is_some() && wireguard.is_some() {
        return Err("cannot combine iroh and wireguard transports".into());
    }
    if let Some(endpoint_id) = &o.iroh {
        return add_iroh(&o, endpoint_id, o.iroh_relay.as_deref(), &cfg.remote);
    }
    if o.address.trim().is_empty() {
        return Err("an address or --iroh <endpoint_id> is required".into());
    }
    if let Some(tailnet) = &o.tailnet {
        return add_tailnet(&o, tailnet, &cfg.remote);
    }
    match add::parse_address(&o.address)? {
        Address::Ssh(target) => add_ssh(&o, &target, wireguard.as_deref(), &cfg),
        Address::Tailnet(address) => {
            if wireguard.is_some() {
                return Err("cannot combine tailnet and wireguard transports".into());
            }
            add_tailnet_only(&o, &address, &cfg.remote)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbedHostKey {
    algorithm: String,
    fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeOutcome {
    Supported(Vec<ProbedHostKey>),
    UnsupportedAlgorithmOnly(Vec<String>),
    Unreachable(String),
}

fn direct_transport_label(t: DirectTransport) -> &'static str {
    match t {
        DirectTransport::Mosh => "mosh",
        DirectTransport::MoshOnly => "mosh-only",
        DirectTransport::Ssh => "ssh",
    }
}

fn direct_transport_toml_name(t: DirectTransport) -> &'static str {
    match t {
        DirectTransport::Mosh => "mosh",
        DirectTransport::MoshOnly => "mosh_only",
        DirectTransport::Ssh => "ssh",
    }
}

fn format_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn normalized_opt(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn normalized_host_keys(keys: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let trimmed = key.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn direct_mode_of(t: DirectTransport) -> thurm_direct::Mode {
    match t {
        DirectTransport::Mosh => thurm_direct::Mode::Mosh,
        DirectTransport::MoshOnly => thurm_direct::Mode::MoshOnly,
        DirectTransport::Ssh => thurm_direct::Mode::Ssh,
    }
}

fn probe_direct_host_keys(resolved: &ResolvedDirectTarget) -> ProbeOutcome {
    const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

    let target = thurm_direct::DirectTarget {
        host: resolved.host.clone(),
        port: resolved.port,
        user: resolved.user.clone(),
        host_keys: Vec::new(),
        mode: direct_mode_of(resolved.transport),
        mosh_server: resolved.mosh_server.clone(),
        mosh_ports: resolved.mosh_ports.clone(),
        allow_tailscale_ssh: resolved.allow_tailscale_ssh,
        ssh_compression: resolved.ssh_compression,
        wireguard: resolved.wireguard.clone(),
    };
    let cancel = thurm_direct::CancelToken::new();
    let cancel_thread = cancel.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let handle = match std::thread::Builder::new()
        .name("thurm-direct-probe".into())
        .spawn(move || {
            let res = thurm_direct::probe_host_key(&target, Some(&cancel_thread));
            let _ = tx.send(res);
        }) {
        Ok(h) => h,
        Err(e) => return ProbeOutcome::Unreachable(format!("cannot spawn probe thread: {e}")),
    };

    match rx.recv_timeout(PROBE_TIMEOUT) {
        Ok(Ok(probe)) => {
            let _ = handle.join();
            ProbeOutcome::Supported(vec![ProbedHostKey {
                algorithm: probe.algorithm,
                fingerprint: probe.fingerprint,
            }])
        }
        Ok(Err(thurm_direct::DirectError::UnsupportedHostKey(msg))) => {
            let _ = handle.join();
            ProbeOutcome::UnsupportedAlgorithmOnly(vec![msg])
        }
        Ok(Err(thurm_direct::DirectError::UnsupportedHostCertificate)) => {
            let _ = handle.join();
            ProbeOutcome::UnsupportedAlgorithmOnly(vec!["OpenSSH host certificate".into()])
        }
        Ok(Err(e)) => {
            let _ = handle.join();
            ProbeOutcome::Unreachable(e.to_string())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            cancel.cancel();
            ProbeOutcome::Unreachable(format!(
                "timed out probing {} after {}s",
                format_host_port(&resolved.host, resolved.port),
                PROBE_TIMEOUT.as_secs()
            ))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            ProbeOutcome::Unreachable("host key probe thread terminated unexpectedly".into())
        }
    }
}

fn add_direct(o: &AddOptions, wireguard: Option<&str>, cfg: &Config) -> R {
    thurm_remote::ssh::prepare_dir()?;
    let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    add_direct_with(
        o,
        wireguard,
        cfg,
        &ResolveOptions::default(),
        is_tty,
        probe_direct_host_keys,
        |question| ask(question, false, None),
    )
}

fn add_direct_with(
    o: &AddOptions,
    wireguard: Option<&str>,
    cfg: &Config,
    resolve_opts: &ResolveOptions,
    is_tty: bool,
    probe_fn: impl FnOnce(&ResolvedDirectTarget) -> ProbeOutcome,
    prompt_fn: impl FnOnce(&str) -> Result<bool, String>,
) -> R {
    if o.socket.is_some() {
        return Err(
            "cannot combine --mode direct with --socket (direct hosts have no thurmd daemon)".into(),
        );
    }
    if o.tailnet.is_some() {
        return Err(
            "cannot combine --mode direct with --tailnet (put *.ts.net in ADDRESS instead)".into(),
        );
    }
    let parsed = add::parse_direct_address(&o.address)?;
    let transport = o.transport.unwrap_or(DirectTransport::Mosh);
    let mut entry = RemoteConfig {
        name: o.name.clone(),
        host: parsed.raw.clone(),
        enabled: true,
        forward_links: false,
        icon: normalized_icon(o.icon.as_deref()),
        wireguard: wireguard.map(str::to_owned),
        mode: RemoteMode::Direct,
        transport: Some(transport),
        user: normalized_opt(o.user.as_deref()),
        identity_file: normalized_opt(o.identity_file.as_deref()),
        host_keys: normalized_host_keys(&o.host_keys),
        mosh_server: normalized_opt(o.mosh_server.as_deref()),
        mosh_ports: normalized_opt(o.mosh_ports.as_deref()),
        ..Default::default()
    };
    entry.validate()?;

    let resolved = resolve_direct_target_with_options(cfg, &entry, resolve_opts)?;
    let endpoint = format_host_port(&resolved.host, resolved.port);

    let trust_summary = match &resolved.known_hosts_status {
        HostKeyTrustStatus::Revoked => {
            return Err(format!(
                "refusing direct host {}: host key for {endpoint} is marked @revoked in known_hosts",
                o.name
            )
            .into());
        }
        HostKeyTrustStatus::Pinned(pins) => {
            match probe_fn(&resolved) {
                ProbeOutcome::Supported(keys) => {
                    if !keys.iter().any(|k| pins.contains(&k.fingerprint)) {
                        let shown = keys
                            .iter()
                            .map(|k| format!("{} {}", k.algorithm, k.fingerprint))
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Err(format!(
                            "host key mismatch for {endpoint}: server presented {shown}, expected pinned {}",
                            pins.join(", ")
                        )
                        .into());
                    }
                    format!("pinned ({} key(s), verified live)", pins.len())
                }
                ProbeOutcome::UnsupportedAlgorithmOnly(algs) => {
                    return Err(format!(
                        "server at {endpoint} only offered unsupported host key algorithm(s) ({}); Ed25519 or ECDSA required",
                        algs.join(", ")
                    )
                    .into());
                }
                ProbeOutcome::Unreachable(why) => {
                    eprintln!(
                        "note: could not reach {endpoint} to verify pinned host key now ({why}); saving pinned fingerprint"
                    );
                    format!("pinned ({} key(s), unverified offline)", pins.len())
                }
            }
        }
        HostKeyTrustStatus::KnownHosts(kh_fps) => {
            match probe_fn(&resolved) {
                ProbeOutcome::Supported(keys) => {
                    if !keys.iter().any(|k| kh_fps.contains(&k.fingerprint)) {
                        let shown = keys
                            .iter()
                            .map(|k| format!("{} {}", k.algorithm, k.fingerprint))
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Err(format!(
                            "host key mismatch for {endpoint}: server presented {shown}, which does not match known_hosts ({})",
                            kh_fps.join(", ")
                        )
                        .into());
                    }
                    format!("known_hosts ({} key(s), verified live)", kh_fps.len())
                }
                ProbeOutcome::UnsupportedAlgorithmOnly(algs) => {
                    return Err(format!(
                        "server at {endpoint} only offered unsupported host key algorithm(s) ({}); Ed25519 or ECDSA required",
                        algs.join(", ")
                    )
                    .into());
                }
                ProbeOutcome::Unreachable(why) => {
                    eprintln!(
                        "note: could not reach {endpoint} to probe live key ({why}); using existing known_hosts trust"
                    );
                    format!("known_hosts ({} key(s))", kh_fps.len())
                }
            }
        }
        HostKeyTrustStatus::Unknown | HostKeyTrustStatus::UnsupportedAlgorithmOnly => {
            match probe_fn(&resolved) {
                ProbeOutcome::Unreachable(why) => {
                    return Err(format!(
                        "could not reach {endpoint} to verify host key ({why}); verify the fingerprint out of band and pass --host-key SHA256:..."
                    )
                    .into());
                }
                ProbeOutcome::UnsupportedAlgorithmOnly(algs) => {
                    return Err(format!(
                        "server at {endpoint} only offered unsupported host key algorithm(s) ({}); an Ed25519 or ECDSA host key is required",
                        algs.join(", ")
                    )
                    .into());
                }
                ProbeOutcome::Supported(keys) => {
                    let primary = &keys[0];
                    if o.assume == Some(true) {
                        return Err(format!(
                            "refusing to auto-trust unknown host key for {endpoint} ({} {}) with --yes; verify the fingerprint and rerun with --host-key {}",
                            primary.algorithm, primary.fingerprint, primary.fingerprint
                        )
                        .into());
                    }
                    if o.assume == Some(false) {
                        return Err(format!(
                            "unknown host key for {endpoint} ({} {}); verify the fingerprint and rerun with --host-key {}",
                            primary.algorithm, primary.fingerprint, primary.fingerprint
                        )
                        .into());
                    }
                    if !is_tty {
                        return Err(format!(
                            "unknown host key for {endpoint} ({} {}); not an interactive terminal — verify the fingerprint and rerun with --host-key {}",
                            primary.algorithm, primary.fingerprint, primary.fingerprint
                        )
                        .into());
                    }
                    if matches!(
                        resolved.known_hosts_status,
                        HostKeyTrustStatus::UnsupportedAlgorithmOnly
                    ) {
                        println!(
                            "note: known_hosts for {endpoint} only has an unsupported legacy key (e.g. ssh-rsa); server offered:"
                        );
                    }
                    println!("Host:        {endpoint}");
                    println!("Algorithm:   {}", primary.algorithm);
                    println!("Fingerprint: {}", primary.fingerprint);
                    let accepted = prompt_fn("Trust this host key and pin it in config?")?;
                    if !accepted {
                        return Err(format!(
                            "host key not trusted for {endpoint}; verify it and rerun with --host-key {}",
                            primary.fingerprint
                        )
                        .into());
                    }
                    entry.host_keys = vec![primary.fingerprint.clone()];
                    format!("pinned ({} {})", primary.algorithm, primary.fingerprint)
                }
            }
        }
    };

    let file = thurm_config::edit_remotes(|text| thurm_config::with_remote_added(text, &entry))?;
    println!(
        "Added [[remote]] {} to {} (mode = direct, transport = {}).",
        o.name,
        file.display(),
        direct_transport_toml_name(transport)
    );
    println!("  target:     {}@{endpoint}", resolved.user);
    println!("  host keys:  {trust_summary}");
    if let Some(wg) = wireguard {
        println!("  wireguard:  {wg}");
    }
    mark_added(&o.name);
    let _ = reload_app();
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn unknown_wireguard_error(cfg: &Config, name: &str) -> String {
    let known: Vec<&str> = cfg.wireguard.keys().map(String::as_str).collect();
    if known.is_empty() {
        format!(
            "unknown wireguard profile {name:?} (import one with `thurm wireguard import {name} <path.conf>`)"
        )
    } else {
        format!(
            "unknown wireguard profile {name:?} (configured: {})",
            known.join(", ")
        )
    }
}

/// `thurm remote add NAME user@host`: over ssh, with the install offer and the doctor.
fn add_ssh(o: &AddOptions, target: &str, wireguard: Option<&str>, cfg: &Config) -> R {
    let saved = &cfg.remote;
    thurm_remote::ssh::prepare_dir()?;
    let base_ssh = Ssh::new(target)?.with_ssh_agent(cfg.ssh_agent, cfg.ssh_agent_socket.clone());
    let classify = |e: thurm_remote::SshError| failed(add::classify_ssh(target, &e));
    println!("Connecting to {target} …");
    let effective = base_ssh.effective_config().map_err(classify)?;
    thurm_remote::ssh::check_forwards(&effective)?;
    let (ssh, _wg_bridge) = if let Some(wg_name) = wireguard {
        let wg_profile = cfg
            .wireguard(wg_name)
            .ok_or_else(|| unknown_wireguard_error(cfg, wg_name))?;
        let wg_cfg = thurm_remote::wireguard::resolve_wg_config(wg_name, wg_profile)?;
        let pool_key = format!("profile:{wg_name}");
        let tunnel = thurm_remote::wireguard::WgPool::shared()
            .get_or_connect(&pool_key, wg_cfg)
            .map_err(|e| format!("wireguard: {e}"))?;
        let (bridged, bridge) = thurm_remote::wireguard::ssh_over_wireguard_from_effective(
            &base_ssh,
            &effective,
            tunnel,
            thurm_remote::wireguard::WgBridgeOptions::default(),
        )
        .map_err(classify)?;
        (bridged, Some(bridge))
    } else {
        (base_ssh, None)
    };
    let plan =
        install::plan(&ssh, o.socket.as_deref(), local_bins().as_deref()).map_err(classify)?;
    let host = &plan.host;
    println!("{}: {} {}", o.name, host.os, host.arch);
    let mut candidate = Candidate {
        ssh_target: Some(target.to_owned()),
        tailnet: None,
        iroh_endpoint_id: None,
        daemon_id: host.info.as_ref().and_then(|i| i.daemon_id.clone()),
    };
    // Before installing anything on a host that would be refused.
    add::check_new(&o.name, &candidate, saved).map_err(failed)?;
    let installed = install_flow(&ssh, &o.name, o.socket.as_deref(), plan.clone(), o.assume)?;
    if candidate.daemon_id.is_none() {
        candidate.daemon_id = installed.and_then(|i| i.daemon_id);
        add::check_new(&o.name, &candidate, saved).map_err(failed)?;
    }

    let entry = build_ssh_remote_config(o, target, candidate.daemon_id, wireguard);
    let file = thurm_config::edit_remotes(|text| thurm_config::with_remote_added(text, &entry))?;
    println!("Added [[remote]] {} to {}", o.name, file.display());
    mark_added(&o.name);

    // The rest the host needs (lingering, PATH, agents, hooks), fixed where you agree.
    let report = doctor::run(
        &ssh,
        &o.name,
        o.socket.as_deref(),
        local_bins().as_deref(),
        wireguard.is_some(),
    )?;
    print_report(&o.name, target, &report);
    if !settled(&report) {
        fix_flow(
            &ssh,
            target,
            &o.name,
            o.socket.as_deref(),
            &report,
            o.assume,
            wireguard.is_some(),
        )?;
    }
    println!("{}", added_sentence(&o.name, reload_app()));
    Ok(ExitCode::SUCCESS)
}

/// The app opens a first workspace on the host once it connects (see
/// [`thurm_config::remote_added_path`]).
fn mark_added(name: &str) {
    if let Err(e) = thurm_config::mark_remote_added(name) {
        eprintln!("thurm: {name} gets no workspace of its own when it connects: {e}");
    }
}

/// `thurm remote add NAME bastion.tail1234.ts.net` (or a `wss://` or `ws://` address): a daemon
/// serving on the tailnet, with no ssh target.
fn add_tailnet_only(o: &AddOptions, address: &str, saved: &[RemoteConfig]) -> R {
    println!("Connecting to {address} over the tailnet …");
    let checked = thurm_remote::tailnet::check(
        address,
        &thurm_config::tailnet_dial_socket_path(),
        thurm_remote::tailnet::CONNECT_TIMEOUT,
    )
    .map_err(|e| failed(add::classify_tailnet(address, e)))?;
    println!("{}: {} ({})", o.name, checked.url, checked.via.label());
    // Without ssh, nothing here can install a build it could talk to.
    if let Some(e) = add::protocol_problem(address, checked.protocol, &checked.build) {
        return Err(failed(e));
    }
    let candidate = add::tailnet_candidate(&checked);
    add::check_new(&o.name, &candidate, saved).map_err(failed)?;
    let entry = RemoteConfig {
        name: o.name.clone(),
        host: String::new(),
        socket: o.socket.clone(),
        tailnet: Some(checked.url.clone()),
        daemon_id: candidate.daemon_id,
        icon: normalized_icon(o.icon.as_deref()),
        ..Default::default()
    };
    let file = thurm_config::edit_remotes(|text| thurm_config::with_remote_added(text, &entry))?;
    println!("Added [[remote]] {} to {}", o.name, file.display());
    mark_added(&o.name);
    println!("{}", added_sentence(&o.name, reload_app()));
    Ok(ExitCode::SUCCESS)
}

/// `thurm remote add NAME TARGET --tailnet [PEER|URL]`: checks the daemon answers over the
/// tailnet and writes the entry. Installing and the doctor stay ssh's (`thurm remote install`).
fn add_tailnet(o: &AddOptions, tailnet: &str, saved: &[RemoteConfig]) -> R {
    let target = o.address.trim();
    let value = if tailnet.is_empty() {
        thurm_remote::tailnet::peer_name(target)
    } else {
        tailnet
    };
    Ssh::new(target)?;
    println!("Connecting to {value} over the tailnet …");
    let checked = thurm_remote::tailnet::check(
        value,
        &thurm_config::tailnet_dial_socket_path(),
        thurm_remote::tailnet::CONNECT_TIMEOUT,
    )
    .map_err(|e| failed(add::classify_tailnet(value, e)))?;
    println!("{}: {} ({})", o.name, checked.url, checked.via.label());
    let candidate = Candidate {
        ssh_target: Some(target.to_owned()),
        ..add::tailnet_candidate(&checked)
    };
    add::check_new(&o.name, &candidate, saved).map_err(failed)?;
    let entry = RemoteConfig {
        name: o.name.clone(),
        host: target.to_owned(),
        socket: o.socket.clone(),
        tailnet: Some(checked.url.clone()),
        daemon_id: candidate.daemon_id,
        icon: normalized_icon(o.icon.as_deref()),
        ..Default::default()
    };
    let file = thurm_config::edit_remotes(|text| thurm_config::with_remote_added(text, &entry))?;
    println!("Added [[remote]] {} to {}", o.name, file.display());
    mark_added(&o.name);
    if checked.protocol != thurm_proto::PROTOCOL_VERSION || checked.build.is_empty() {
        println!(
            "note: its daemon speaks protocol {}, this Thurm {}: install this build there \
             over ssh with `thurm remote install {}`",
            checked.protocol,
            thurm_proto::PROTOCOL_VERSION,
            o.name
        );
    }
    println!("{}", added_sentence(&o.name, reload_app()));
    Ok(ExitCode::SUCCESS)
}

/// `thurm remote add NAME --iroh ENDPOINT_ID [--iroh-relay URL]` (with optional SSH address):
/// validates and saves an Iroh `[[remote]]` entry cleanly (allowing an empty SSH host).
fn build_iroh_remote_config(
    o: &AddOptions,
    endpoint_id: &str,
    relay_url: Option<&str>,
) -> Result<RemoteConfig, String> {
    let canonical_id = thurm_config::validate_iroh_endpoint_id(endpoint_id)?;
    let canonical_relay = relay_url
        .map(thurm_config::validate_iroh_relay_url)
        .transpose()?;
    let target = thurm_config::IrohRemoteTarget {
        endpoint_id: canonical_id,
        relay_url: canonical_relay,
    };
    thurm_config::validate_iroh_remote(&target)?;
    let ssh_host = o.address.trim();
    if !ssh_host.is_empty() {
        Ssh::new(ssh_host)?;
    }
    let entry = RemoteConfig {
        name: o.name.clone(),
        host: ssh_host.to_owned(),
        socket: o.socket.clone(),
        iroh: Some(target),
        icon: normalized_icon(o.icon.as_deref()),
        ..Default::default()
    };
    entry.validate()?;
    Ok(entry)
}

fn add_iroh(
    o: &AddOptions,
    endpoint_id: &str,
    relay_url: Option<&str>,
    saved: &[RemoteConfig],
) -> R {
    add_iroh_with(
        o,
        endpoint_id,
        relay_url,
        saved,
        thurm_remote::iroh::check,
        reload_app,
    )
}

fn add_iroh_with(
    o: &AddOptions,
    endpoint_id: &str,
    relay_url: Option<&str>,
    saved: &[RemoteConfig],
    probe_fn: impl FnOnce(
        &thurm_config::IrohRemoteTarget,
        Duration,
    ) -> Result<thurm_remote::iroh::Checked, String>,
    reload_fn: impl FnOnce() -> bool,
) -> R {
    let mut entry = build_iroh_remote_config(o, endpoint_id, relay_url)?;
    let target = entry
        .iroh
        .as_ref()
        .expect("build_iroh_remote_config sets iroh")
        .clone();
    // Reject duplicates before dialing the network.
    let pre_candidate = Candidate {
        ssh_target: entry.ssh_target().map(str::to_owned),
        tailnet: None,
        iroh_endpoint_id: Some(target.endpoint_id.clone()),
        daemon_id: None,
    };
    add::check_new(&o.name, &pre_candidate, saved).map_err(failed)?;

    println!("Connecting to {} over Iroh …", target.endpoint_id);
    let checked = probe_fn(&target, thurm_remote::iroh::CONNECT_TIMEOUT).map_err(|e| {
        format!(
            "cannot reach {} over Iroh: {e}\n  \
             check the EndpointId, confirm `thurm iroh enable` is running there, \
             and authorize this machine (`thurm iroh id --client` -> `thurm iroh authorize`)",
            target.endpoint_id
        )
    })?;
    if entry.ssh_target().is_none()
        && !checked.is_compatible()
        && let Some(e) =
            add::protocol_problem(&target.endpoint_id, checked.protocol, &checked.build)
    {
        return Err(failed(e));
    }
    let candidate = add::iroh_candidate(&checked, entry.ssh_target().map(str::to_owned));
    add::check_new(&o.name, &candidate, saved).map_err(failed)?;

    entry.daemon_id = candidate.daemon_id;
    let file = thurm_config::edit_remotes(|text| thurm_config::with_remote_added(text, &entry))?;
    println!("Added [[remote]] {} to {}", o.name, file.display());
    mark_added(&o.name);
    if entry.ssh_target().is_some() && !checked.is_compatible() {
        println!(
            "note: its daemon speaks protocol {}, this Thurm {}: install this build there \
             over ssh with `thurm remote install {}`",
            checked.protocol,
            thurm_proto::PROTOCOL_VERSION,
            o.name
        );
    }
    println!("{}", added_sentence(&o.name, reload_fn()));
    Ok(ExitCode::SUCCESS)
}

fn build_ssh_remote_config(
    o: &AddOptions,
    target: &str,
    daemon_id: Option<String>,
    wireguard: Option<&str>,
) -> RemoteConfig {
    RemoteConfig {
        name: o.name.clone(),
        host: target.to_owned(),
        socket: o.socket.clone(),
        daemon_id,
        icon: normalized_icon(o.icon.as_deref()),
        wireguard: wireguard.map(str::to_owned),
        ..Default::default()
    }
}

fn normalized_icon(icon: Option<&str>) -> Option<String> {
    icon.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[derive(Default)]
pub struct EditOptions {
    pub name: String,
    pub ssh: Option<String>,
    pub icon: Option<String>,
    pub wireguard: Option<String>,
    pub clear_wireguard: bool,
    pub transport: Option<DirectTransport>,
    pub user: Option<String>,
    pub identity_file: Option<String>,
    pub host_keys: Vec<String>,
    pub clear_host_keys: bool,
    pub mosh_server: Option<String>,
    pub mosh_ports: Option<String>,
}

/// `thurm remote edit NAME ...`:
/// changes the host's ssh target, sidebar icon, WireGuard tunnel profile, or direct options.
pub fn edit(o: EditOptions) -> R {
    let name = o.name.as_str();
    let cfg = Config::load()?;
    let existing = cfg.remote(name).cloned().ok_or_else(|| {
        let known: Vec<&str> = cfg.remote.iter().map(|r| r.name.as_str()).collect();
        if known.is_empty() {
            format!("no remote named {name:?} (add one with `thurm remote add {name} <address>`)")
        } else {
            format!(
                "no remote named {name:?} (configured: {})",
                known.join(", ")
            )
        }
    })?;
    if o.wireguard.is_some() && o.clear_wireguard {
        return Err("cannot combine --wireguard and --clear-wireguard".into());
    }
    if !o.host_keys.is_empty() && o.clear_host_keys {
        return Err("cannot combine --host-key and --clear-host-keys".into());
    }
    let has_direct_edits = o.transport.is_some()
        || o.user.is_some()
        || o.identity_file.is_some()
        || !o.host_keys.is_empty()
        || o.clear_host_keys
        || o.mosh_server.is_some()
        || o.mosh_ports.is_some();
    if existing.mode == RemoteMode::Thurmd && has_direct_edits {
        return Err(format!(
            "remote {name:?} uses mode = \"thurmd\"; --transport/--user/--identity-file/--host-key/--clear-host-keys/--mosh-server/--mosh-ports apply to mode = \"direct\" hosts only"
        )
        .into());
    }

    let target = if let Some(ssh) = &o.ssh {
        let target = ssh.trim();
        if existing.mode == RemoteMode::Direct {
            let parsed = add::parse_direct_address(target)?;
            Some(parsed.raw)
        } else {
            Ssh::new(target)?;
            let candidate = Candidate {
                ssh_target: Some(target.to_owned()),
                ..Default::default()
            };
            add::check_edit(name, &candidate, &cfg.remote).map_err(failed)?;
            Some(target.to_owned())
        }
    } else {
        None
    };
    let icon = if let Some(icon) = &o.icon {
        thurm_config::validate_remote_icon(icon)?;
        Some(icon.trim().to_owned())
    } else {
        None
    };
    let wireguard = if let Some(wg) = &o.wireguard {
        let wg = wg.trim();
        thurm_config::validate_wireguard_name(wg)?;
        if cfg.wireguard(wg).is_none() {
            return Err(unknown_wireguard_error(&cfg, wg).into());
        }
        if existing.tailnet.is_some() {
            return Err("cannot combine tailnet and wireguard transports".into());
        }
        Some(wg.to_owned())
    } else {
        None
    };

    let mut updated = existing.clone();
    if let Some(t) = &target {
        updated.host = t.clone();
    }
    if let Some(ic) = &icon {
        updated.icon = (!ic.is_empty()).then(|| ic.clone());
    }
    if o.clear_wireguard {
        updated.wireguard = None;
    } else if let Some(wg) = &wireguard {
        updated.wireguard = Some(wg.clone());
    }
    if let Some(tr) = o.transport {
        updated.transport = Some(tr);
    }
    if let Some(u) = &o.user {
        let trimmed = u.trim();
        updated.user = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(id) = &o.identity_file {
        let trimmed = id.trim();
        updated.identity_file = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if o.clear_host_keys {
        updated.host_keys.clear();
    } else if !o.host_keys.is_empty() {
        for key in &o.host_keys {
            thurm_config::validate_host_key_fingerprint(key)?;
        }
        updated.host_keys = normalized_host_keys(&o.host_keys);
    }
    if let Some(ms) = &o.mosh_server {
        let trimmed = ms.trim();
        updated.mosh_server = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(mp) = &o.mosh_ports {
        let trimmed = mp.trim();
        updated.mosh_ports = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    updated.validate()?;

    let host_literal = target.as_deref().map(serde_json::to_string).transpose()?;
    let icon_literal = icon.as_deref().map(serde_json::to_string).transpose()?;
    let wireguard_literal = if o.clear_wireguard {
        Some("\"\"".to_owned())
    } else {
        wireguard.as_deref().map(serde_json::to_string).transpose()?
    };
    let transport_literal = o
        .transport
        .map(|t| serde_json::to_string(direct_transport_toml_name(t)))
        .transpose()?;
    let user_literal = o
        .user
        .as_deref()
        .map(|s| serde_json::to_string(s.trim()))
        .transpose()?;
    let identity_literal = o
        .identity_file
        .as_deref()
        .map(|s| serde_json::to_string(s.trim()))
        .transpose()?;
    let host_keys_literal = if o.clear_host_keys {
        Some("[]".to_owned())
    } else if !o.host_keys.is_empty() {
        Some(serde_json::to_string(&updated.host_keys)?)
    } else {
        None
    };
    let mosh_server_literal = o
        .mosh_server
        .as_deref()
        .map(|s| serde_json::to_string(s.trim()))
        .transpose()?;
    let mosh_ports_literal = o
        .mosh_ports
        .as_deref()
        .map(|s| serde_json::to_string(s.trim()))
        .transpose()?;

    // Apply clears before sets so intermediate `check_edit` validations (e.g. switching to `ssh`
    // + clearing `--mosh-server ""`) always see valid intermediate TOML configs.
    thurm_config::edit_remotes(|text| {
        let mut out = text.to_owned();
        if o.clear_wireguard
            && let Some(lit) = &wireguard_literal
        {
            out = thurm_config::with_remote_setting(&out, name, "wireguard", lit)?;
        }
        if o.mosh_server.as_deref().is_some_and(|s| s.trim().is_empty())
            && let Some(lit) = &mosh_server_literal
        {
            out = thurm_config::with_remote_setting(&out, name, "mosh_server", lit)?;
        }
        if o.mosh_ports.as_deref().is_some_and(|s| s.trim().is_empty())
            && let Some(lit) = &mosh_ports_literal
        {
            out = thurm_config::with_remote_setting(&out, name, "mosh_ports", lit)?;
        }
        if o.clear_host_keys
            && let Some(lit) = &host_keys_literal
        {
            out = thurm_config::with_remote_setting(&out, name, "host_keys", lit)?;
        }
        if o.user.as_deref().is_some_and(|s| s.trim().is_empty())
            && let Some(lit) = &user_literal
        {
            out = thurm_config::with_remote_setting(&out, name, "user", lit)?;
        }
        if o.identity_file.as_deref().is_some_and(|s| s.trim().is_empty())
            && let Some(lit) = &identity_literal
        {
            out = thurm_config::with_remote_setting(&out, name, "identity_file", lit)?;
        }
        if let Some(lit) = &host_literal {
            out = thurm_config::with_remote_setting(&out, name, "host", lit)?;
        }
        if let Some(lit) = &transport_literal {
            out = thurm_config::with_remote_setting(&out, name, "transport", lit)?;
        }
        if !o.clear_wireguard
            && let Some(lit) = &wireguard_literal
        {
            out = thurm_config::with_remote_setting(&out, name, "wireguard", lit)?;
        }
        if !o.mosh_server.as_deref().is_some_and(|s| s.trim().is_empty())
            && let Some(lit) = &mosh_server_literal
        {
            out = thurm_config::with_remote_setting(&out, name, "mosh_server", lit)?;
        }
        if !o.mosh_ports.as_deref().is_some_and(|s| s.trim().is_empty())
            && let Some(lit) = &mosh_ports_literal
        {
            out = thurm_config::with_remote_setting(&out, name, "mosh_ports", lit)?;
        }
        if !o.clear_host_keys
            && let Some(lit) = &host_keys_literal
        {
            out = thurm_config::with_remote_setting(&out, name, "host_keys", lit)?;
        }
        if !o.user.as_deref().is_some_and(|s| s.trim().is_empty())
            && let Some(lit) = &user_literal
        {
            out = thurm_config::with_remote_setting(&out, name, "user", lit)?;
        }
        if !o.identity_file.as_deref().is_some_and(|s| s.trim().is_empty())
            && let Some(lit) = &identity_literal
        {
            out = thurm_config::with_remote_setting(&out, name, "identity_file", lit)?;
        }
        if let Some(lit) = &icon_literal {
            out = thurm_config::with_remote_setting(&out, name, "icon", lit)?;
        }
        Ok(out)
    })?;
    reload_app();
    if let Some(target) = target {
        println!("{name}'s target is {target}.");
    }
    if let Some(icon) = icon {
        if icon.is_empty() {
            println!("{name}'s icon reset to default.");
        } else {
            println!("{name}'s icon is {icon}.");
        }
    }
    if let Some(wg) = wireguard {
        println!("{name}'s wireguard profile is {wg}.");
    } else if o.clear_wireguard {
        println!("{name}'s wireguard profile cleared.");
    }
    if let Some(tr) = o.transport {
        println!("{name}'s transport is {}.", direct_transport_toml_name(tr));
    }
    if let Some(u) = o.user {
        if u.trim().is_empty() {
            println!("{name}'s user override cleared.");
        } else {
            println!("{name}'s user override is {}.", u.trim());
        }
    }
    if let Some(id) = o.identity_file {
        if id.trim().is_empty() {
            println!("{name}'s identity_file cleared.");
        } else {
            println!("{name}'s identity_file is {}.", id.trim());
        }
    }
    if o.clear_host_keys {
        println!("{name}'s pinned host_keys cleared (using known_hosts).");
    } else if !o.host_keys.is_empty() {
        println!("{name}'s pinned host_keys updated ({} key(s)).", updated.host_keys.len());
    }
    if let Some(ms) = o.mosh_server {
        if ms.trim().is_empty() {
            println!("{name}'s mosh_server cleared.");
        } else {
            println!("{name}'s mosh_server is {}.", ms.trim());
        }
    }
    if let Some(mp) = o.mosh_ports {
        if mp.trim().is_empty() {
            println!("{name}'s mosh_ports cleared.");
        } else {
            println!("{name}'s mosh_ports is {}.", mp.trim());
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The host's ssh target, or its tailnet/iroh address when it has none.
fn host_label(r: &RemoteConfig) -> &str {
    r.ssh_target()
        .or(r.tailnet.as_deref())
        .or(r.iroh.as_ref().map(|i| i.endpoint_id.as_str()))
        .unwrap_or("no address")
}

/// How a host is reached, for lists.
fn transport_label(r: &RemoteConfig, s: Option<&Status>) -> String {
    if r.mode == RemoteMode::Direct {
        return format!("direct ({})", direct_transport_label(r.effective_transport()));
    }
    if r.tailnet.is_some() {
        return match s.and_then(|s| s.via) {
            Some(thurm_remote::tailnet::Via::Node) => "tailnet (node)".into(),
            Some(thurm_remote::tailnet::Via::System) => "tailnet (app)".into(),
            None => "tailnet".into(),
        };
    }
    if r.iroh.is_some() {
        return "iroh".into();
    }
    if let Some(wg) = &r.wireguard {
        return format!("wireguard ({wg})");
    }
    "ssh".into()
}

/// Offers to install our build (and replace the daemon) when the host needs it. Returns what was
/// installed.
fn install_flow(
    ssh: &Ssh,
    name: &str,
    socket: Option<&str>,
    plan: install::Plan,
    assume: Option<bool>,
) -> Result<Option<ThurmInfo>, Box<dyn std::error::Error>> {
    let mut installed = None;
    let host = &plan.host;
    if !plan.installed {
        let what = match &host.info {
            Some(i) => format!(
                "{name} has Thurm {} (this is {})",
                i.build,
                thurm_proto::BUILD
            ),
            None if host.thurm.is_some() => format!("{name} has an older Thurm"),
            None => format!("Thurm is not installed on {name}"),
        };
        println!("{what}.");
        let Some(&first) = plan.methods.first() else {
            return Err(plan
                .problem
                .unwrap_or_else(|| "no way to install Thurm there".into())
                .into());
        };
        let method = if plan.methods.len() > 1 && assume.is_none() && std::io::stdin().is_terminal()
        {
            for (i, m) in plan.methods.iter().enumerate() {
                println!("  {}) {}", i + 1, m.label());
            }
            print!("Install how? [1] ");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line)?;
            line.trim()
                .parse::<usize>()
                .ok()
                .and_then(|n| plan.methods.get(n.wrapping_sub(1)).copied())
                .unwrap_or(first)
        } else {
            first
        };
        if !ask(
            &format!(
                "Install Thurm {} on {name} ({})?",
                thurm_proto::BUILD,
                method.label()
            ),
            true,
            assume,
        )? {
            return Err(format!("{name} needs Thurm {} to connect", thurm_proto::BUILD).into());
        }
        let info: ThurmInfo = install::install(ssh, host, method, local_bins().as_deref())?;
        println!("Installed thurm {} on {name}.", info.build);
        installed = Some(info);
    }
    if let Some(d) = &plan.daemon
        && d.running
        && !d
            .build
            .as_deref()
            .is_some_and(|b| install::same_build(thurm_proto::BUILD, b))
    {
        let restart = !d.hot_upgrade;
        let question = if restart {
            format!(
                "The daemon on {name} is too old to upgrade in place: restarting it stops the \
                 programs in its panes. Restart it?"
            )
        } else {
            format!("Upgrade the daemon on {name} in place (its panes keep running)?")
        };
        // --yes doesn't stop programs: a restart is asked in person, or left for later.
        let assume = if restart {
            assume.filter(|a| !a)
        } else {
            assume
        };
        if restart && assume.is_none() && !std::io::stdin().is_terminal() {
            println!("{question}\n(not done: a restart is only done when asked in a terminal)");
        } else if ask(&question, !restart, assume)? {
            let out = install::upgrade_daemon(ssh, socket, Some(d), restart)?;
            println!("{out}");
        }
    }
    Ok(installed)
}

/// Nothing left to offer: every problem is fixed or has no fix at all.
fn settled(r: &Report) -> bool {
    r.checks.iter().all(|c| {
        matches!(c.state, State::Ok | State::Skip) || (c.fix.is_none() && c.terminal.is_none())
    })
}

fn print_report(name: &str, target: &str, r: &Report) {
    println!("{name} ({target})");
    let width = r.checks.iter().map(|c| c.title.len()).max().unwrap_or(0);
    for c in &r.checks {
        let mark = match c.state {
            State::Ok => "✓",
            State::Warn => "!",
            State::Fail => "✗",
            State::Skip => "-",
        };
        println!("  {mark} {:<width$}  {}", c.title, c.detail);
    }
}

/// Runs `script` on the host in this terminal (`ssh -t`).
fn run_in_terminal(ssh: &Ssh, script: &str) -> Result<bool, Box<dyn std::error::Error>> {
    let argv = ssh.interactive_argv(script)?;
    let status = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .status()?;
    Ok(status.success())
}

/// Offers the fix for every problem of `report`, then checks again: a fix can bring up new
/// checks (installing an agent adds its sign-in and hooks), offered in the next round.
fn fix_flow(
    ssh: &Ssh,
    display_target: &str,
    name: &str,
    socket: Option<&str>,
    report: &Report,
    assume: Option<bool>,
    wireguard: bool,
) -> Result<Report, Box<dyn std::error::Error>> {
    let tty = std::io::stdin().is_terminal();
    let bins = local_bins();
    let mut later: Vec<(String, String)> = Vec::new();
    let mut offered = std::collections::HashSet::new();
    let mut report = report.clone();
    for _ in 0..3 {
        let pending: Vec<_> = report
            .checks
            .iter()
            .filter(|c| !matches!(c.state, State::Ok | State::Skip))
            .filter(|c| offered.insert(c.id.clone()))
            .cloned()
            .collect();
        if pending.is_empty() {
            break;
        }
        for c in &pending {
            if offer_fix(ssh, name, socket, c, assume, tty, bins.as_deref())? {
                continue;
            }
            if let Some(script) = &c.terminal {
                later.push((c.title.clone(), script.clone()));
            }
        }
        report = doctor::run(ssh, name, socket, bins.as_deref(), wireguard)?;
    }
    println!();
    print_report(name, display_target, &report);
    if !later.is_empty() {
        println!("\nThese need you at a terminal on {name}:");
        for (title, script) in later {
            println!("  {title}: ssh -t {display_target} '{script}'");
        }
    }
    Ok(report)
}

/// Offers `c`'s fix, then its terminal script (in person only: --yes and --no leave that
/// for later). Returns whether it was taken care of.
fn offer_fix(
    ssh: &Ssh,
    name: &str,
    socket: Option<&str>,
    c: &doctor::Check,
    assume: Option<bool>,
    tty: bool,
    bins: Option<&Path>,
) -> Result<bool, Box<dyn std::error::Error>> {
    if let Some(f) = &c.fix {
        let question = match &f.confirm {
            Some(q) => format!("{} {q} {}?", c.title, f.label),
            None => format!("{}: {}?", c.title, f.label),
        };
        // Answered for scripts by --yes/--no; with neither and no terminal, only listed. A
        // fix that restarts a daemon (stopping programs) or runs an installer script is not
        // covered by --yes: it is asked in person, or left for later.
        let destructive = f.confirm.is_some() || c.id.starts_with("agent.");
        let yes = match (assume, tty) {
            (Some(true), true) if destructive => ask(&question, false, None)?,
            (Some(true), false) if destructive => {
                println!("  {}: not done with --yes; run it in a terminal", c.title);
                false
            }
            (Some(a), _) => a,
            (None, true) => ask(&question, true, None)?,
            (None, false) => false,
        };
        if yes {
            let restart = f.confirm.is_some();
            match doctor::fix(ssh, socket, bins, &c.id, restart) {
                Ok(out) => {
                    let out = if out.is_empty() { "done" } else { &out };
                    println!("  {}: {out}", c.title);
                    return Ok(true);
                }
                Err(e) => eprintln!("thurm: {}: {e}", c.title),
            }
        }
    }
    let Some(script) = &c.terminal else {
        return Ok(false);
    };
    if tty
        && assume.is_none()
        && ask(
            &format!("{}: run `{script}` on {name} here?", c.title),
            true,
            None,
        )?
    {
        if !run_in_terminal(ssh, script)? {
            eprintln!("thurm: {}: the command failed", c.title);
        }
        return Ok(true);
    }
    Ok(false)
}

pub fn doctor_cmd(name: Option<&str>, fix: bool, assume: Option<bool>, json: bool) -> R {
    let cfg = Config::load()?;
    let names: Vec<String> = match name {
        Some(n) => {
            let r = cfg
                .remote(n)
                .ok_or_else(|| format!("no remote named {n:?}"))?;
            vec![r.name.clone()]
        }
        None => cfg.remote.iter().map(|r| r.name.clone()).collect(),
    };
    if json && fix {
        // Fixes ask and report as they go, which JSON output can't carry.
        return Err(
            "--fix does not combine with --json: check with --json, then fix without it".into(),
        );
    }
    if names.is_empty() {
        println!("no remotes (add one with `thurm remote add <name> <address>`)");
        return Ok(ExitCode::SUCCESS);
    }
    thurm_remote::ssh::prepare_dir()?;
    let mut healthy = true;
    let mut reports = Vec::new();
    for (i, n) in names.iter().enumerate() {
        let r = cfg
            .remote(n)
            .ok_or_else(|| format!("no remote named {n:?}"))?;
        if r.mode == RemoteMode::Direct {
            let msg = format!(
                "host '{n}' uses mode = \"direct\" (no thurmd daemon; use `thurm remote status {n} --probe`)"
            );
            if name.is_some() {
                return Err(msg.into());
            }
            if json {
                reports.push(serde_json::json!({"name": n, "skipped": msg}));
            } else {
                if i > 0 {
                    println!();
                }
                println!("{n} ({})\n  - skipped: {msg}", host_label(r));
            }
            continue;
        }
        let ep = match thurm_remote::wireguard::ssh_endpoint_for_config(&cfg, n) {
            Ok(ep) => ep,
            // Asked for by name: that host can't be checked. Among all of them: it is skipped.
            Err(e) if name.is_some() => return Err(e.into()),
            Err(e) => {
                if json {
                    reports.push(serde_json::json!({"name": n, "skipped": e}));
                } else {
                    if i > 0 {
                        println!();
                    }
                    println!("{n} ({})\n  - {e}", host_label(r));
                }
                continue;
            }
        };
        let mut report = match doctor::run(
            &ep.ssh,
            n,
            ep.remote.socket.as_deref(),
            local_bins().as_deref(),
            ep.remote.wireguard.is_some(),
        ) {
            Ok(rep) => rep,
            Err(e) => {
                healthy = false;
                if json {
                    reports.push(serde_json::json!({"name": n, "error": e.to_string()}));
                } else {
                    println!("{n} ({})\n  ✗ ssh  {e}", host_label(&ep.remote));
                }
                continue;
            }
        };
        if json {
            reports.push(serde_json::json!({"name": n, "report": report}));
            healthy &= report.healthy();
            continue;
        }
        if i > 0 {
            println!();
        }
        print_report(n, &ep.unbridged_ssh.target, &report);
        if fix && !settled(&report) {
            println!();
            report = fix_flow(
                &ep.ssh,
                &ep.unbridged_ssh.target,
                n,
                ep.remote.socket.as_deref(),
                &report,
                assume,
                ep.remote.wireguard.is_some(),
            )?;
            reload_app();
        } else if !settled(&report) {
            println!("  fix: thurm remote doctor {n} --fix");
        }
        healthy &= report.healthy();
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    }
    Ok(if healthy {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub fn install_cmd(name: &str, assume: Option<bool>) -> R {
    let cfg = Config::load()?;
    let r = cfg
        .remote(name)
        .ok_or_else(|| format!("no remote named {name:?}"))?;
    if r.mode == RemoteMode::Direct {
        return Err(format!(
            "host '{name}' uses mode = \"direct\" (no thurmd daemon to install or upgrade)"
        )
        .into());
    }
    let ep = thurm_remote::wireguard::ssh_endpoint_for_config(&cfg, name)?;
    let plan = install::plan(
        &ep.ssh,
        ep.remote.socket.as_deref(),
        local_bins().as_deref(),
    )?;
    install_flow(&ep.ssh, name, ep.remote.socket.as_deref(), plan, assume)?;
    reload_app();
    Ok(ExitCode::SUCCESS)
}

pub fn remove(name: &str) -> R {
    thurm_config::edit_remotes(|text| thurm_config::with_remote_removed(text, name))?;
    thurm_config::take_remote_added(name);
    reload_app();
    println!("Removed remote {name}. Its daemon and panes keep running there.");
    Ok(ExitCode::SUCCESS)
}

fn remote_list_json_value(r: &RemoteConfig, s: Option<&Status>) -> serde_json::Value {
    let mode = match r.mode {
        RemoteMode::Direct => "direct",
        RemoteMode::Thurmd => "thurmd",
    };
    let direct_transport = (r.mode == RemoteMode::Direct)
        .then(|| direct_transport_toml_name(r.effective_transport()));
    let transport = if r.mode == RemoteMode::Direct {
        "direct"
    } else if r.tailnet.is_some() {
        "tailnet"
    } else if r.iroh.is_some() {
        "iroh"
    } else if r.wireguard.is_some() {
        "wireguard"
    } else {
        "ssh"
    };
    serde_json::json!({
        "name": r.name,
        "host": r.host,
        "enabled": r.enabled,
        "tailnet": r.tailnet,
        "iroh": r.iroh,
        "wireguard": r.wireguard,
        "mode": mode,
        "direct_transport": direct_transport,
        "transport": transport,
        "state": s.map(|s| s.phase.label()),
        "status": s,
    })
}

fn remote_list_table(rows: &[(RemoteConfig, Option<Status>)]) -> String {
    if rows.is_empty() {
        return "no remotes (add one with `thurm remote add <name> <address>`)\n".into();
    }
    let vias: Vec<String> = rows
        .iter()
        .map(|(r, s)| transport_label(r, s.as_ref()))
        .collect();
    let via_width = vias
        .iter()
        .map(|v| v.chars().count() + 1)
        .max()
        .unwrap_or(15)
        .max(15);
    let mut out = format!(
        "{:<16} {:<32} {:<via_width$} {:<16} BUILD\n",
        "NAME", "HOST", "VIA", "STATE"
    );
    for ((r, s), via) in rows.iter().zip(vias) {
        let state = match (s, r.enabled) {
            (_, false) => "disabled".to_owned(),
            (Some(s), _) => s.phase.label().to_owned(),
            (None, _) => "app not running".to_owned(),
        };
        let build = s
            .as_ref()
            .and_then(|s| s.remote_build.as_deref())
            .unwrap_or_default();
        out.push_str(&format!(
            "{:<16} {:<32} {:<via_width$} {:<16} {build}\n",
            r.name,
            r.ssh_target().unwrap_or("-"),
            via,
            state
        ));
    }
    out
}

pub fn list(json: bool) -> R {
    let cfg = Config::load()?;
    let rows: Vec<(RemoteConfig, Option<Status>)> = cfg
        .remote
        .iter()
        .map(|r| (r.clone(), Status::read(&r.name)))
        .collect();
    if json {
        let v: Vec<_> = rows
            .iter()
            .map(|(r, s)| remote_list_json_value(r, s.as_ref()))
            .collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(ExitCode::SUCCESS);
    }
    print!("{}", remote_list_table(&rows));
    Ok(ExitCode::SUCCESS)
}

fn thurmd_status_json(r: &RemoteConfig, s: Option<&Status>) -> serde_json::Value {
    serde_json::json!({
        "name": r.name,
        "host": r.host,
        "mode": "thurmd",
        "transport": transport_label(r, s),
        "tailnet": r.tailnet,
        "iroh": r.iroh,
        "wireguard": r.wireguard,
        "status": s,
    })
}

fn format_thurmd_status_header(r: &RemoteConfig, s: Option<&Status>) -> Vec<String> {
    let mut lines = vec![format!("{} ({})", r.name, host_label(r))];
    if let Some(url) = &r.tailnet {
        lines.push(format!("  via:      {} {url}", transport_label(r, s)));
    } else if let Some(iroh) = &r.iroh {
        lines.push(format!("  via:      iroh {}", iroh.endpoint_id));
        if let Some(relay) = &iroh.relay_url {
            lines.push(format!("  relay:    {relay}"));
        }
    } else if let Some(wg) = &r.wireguard {
        lines.push(format!("  via:      wireguard ({wg})"));
    }
    lines
}

pub fn status(name: Option<&str>, probe: bool, json: bool) -> R {
    let Some(name) = name else {
        if probe {
            return Err(
                "--probe requires a host name (`thurm remote status <name> --probe`)".into(),
            );
        }
        return list(json);
    };
    let cfg = Config::load()?;
    let r = remote_config(name)?;
    let s = Status::read(name);
    if r.mode == RemoteMode::Direct {
        return status_direct_with(
            &cfg,
            &r,
            s.as_ref(),
            probe,
            json,
            &ResolveOptions::default(),
            probe_direct_host_keys,
        );
    }
    if probe {
        return Err(format!(
            "host '{name}' uses mode = \"thurmd\"; --probe is for mode = \"direct\" hosts (use `thurm remote doctor {name}`)"
        )
        .into());
    }
    if json {
        println!("{}", thurmd_status_json(&r, s.as_ref()));
        return Ok(ExitCode::SUCCESS);
    }
    for line in format_thurmd_status_header(&r, s.as_ref()) {
        println!("{line}");
    }
    match s {
        None => println!("  not connected: Thurm is not running (or has not tried yet)"),
        Some(s) => {
            println!("  state:    {}", s.phase.label());
            if let Some(m) = &s.message {
                for (i, line) in m.lines().enumerate() {
                    println!(
                        "  {}{line}",
                        if i == 0 { "message:  " } else { "          " }
                    );
                }
            }
            if let Some(b) = &s.remote_build {
                println!(
                    "  build:    {b}{}",
                    if s.upgrade_available {
                        format!(
                            " (this Mac: {}; `thurm remote install {name}`)",
                            thurm_proto::BUILD
                        )
                    } else {
                        String::new()
                    }
                );
            }
            if let (Some(os), Some(arch)) = (&s.os, &s.arch) {
                println!("  platform: {os} {arch}");
            }
            if let Some(at) = s.retry_at {
                let secs = at.saturating_sub(thurm_remote::tunnel::now_secs());
                println!("  retry in: {secs} s");
            }
            println!("  socket:   {}", s.socket);
            if s.linger.as_deref() == Some("no") {
                println!("  note:     run `loginctl enable-linger $USER` on {name}");
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn trust_status_label(status: &HostKeyTrustStatus) -> (&'static str, String) {
    match status {
        HostKeyTrustStatus::Pinned(keys) => ("pinned", format!("pinned ({} key(s))", keys.len())),
        HostKeyTrustStatus::KnownHosts(keys) => {
            ("known_hosts", format!("known_hosts ({} key(s))", keys.len()))
        }
        HostKeyTrustStatus::Unknown => ("unknown", "unknown (not pinned and not in known_hosts)".into()),
        HostKeyTrustStatus::Revoked => ("revoked", "@revoked in known_hosts (fail closed)".into()),
        HostKeyTrustStatus::UnsupportedAlgorithmOnly => (
            "unsupported_algorithm_only",
            "unsupported algorithm only (Ed25519/ECDSA required)".into(),
        ),
    }
}

fn status_direct_with(
    cfg: &Config,
    r: &RemoteConfig,
    s: Option<&Status>,
    probe: bool,
    json: bool,
    resolve_opts: &ResolveOptions,
    probe_fn: impl FnOnce(&ResolvedDirectTarget) -> ProbeOutcome,
) -> R {
    let resolved_res = resolve_direct_target_with_options(cfg, r, resolve_opts);
    let mut healthy = true;

    let probe_json;
    let probe_line: Option<String>;
    match (&resolved_res, probe) {
        (_, false) => {
            probe_json = None;
            probe_line = None;
        }
        (Err(e), true) => {
            healthy = false;
            probe_json = Some(serde_json::json!({
                "ok": false,
                "error": e.to_string(),
            }));
            probe_line = Some(format!("failed ({e})"));
        }
        (Ok(resolved), true) => match probe_fn(resolved) {
            ProbeOutcome::Supported(keys) => {
                let presented: Vec<serde_json::Value> = keys
                    .iter()
                    .map(|k| {
                        serde_json::json!({
                            "algorithm": k.algorithm,
                            "fingerprint": k.fingerprint,
                        })
                    })
                    .collect();
                let (trusted, detail) = match &resolved.known_hosts_status {
                    HostKeyTrustStatus::Pinned(pins) => {
                        if let Some(m) = keys.iter().find(|k| pins.contains(&k.fingerprint)) {
                            (
                                true,
                                format!("ok ({} {}, matches pinned)", m.algorithm, m.fingerprint),
                            )
                        } else {
                            let shown = format!("{} {}", keys[0].algorithm, keys[0].fingerprint);
                            (
                                false,
                                format!(
                                    "mismatch (server presented {shown}, expected pinned {})",
                                    pins.join(", ")
                                ),
                            )
                        }
                    }
                    HostKeyTrustStatus::KnownHosts(kh) => {
                        if let Some(m) = keys.iter().find(|k| kh.contains(&k.fingerprint)) {
                            (
                                true,
                                format!(
                                    "ok ({} {}, matches known_hosts)",
                                    m.algorithm, m.fingerprint
                                ),
                            )
                        } else {
                            let shown = format!("{} {}", keys[0].algorithm, keys[0].fingerprint);
                            (
                                false,
                                format!(
                                    "mismatch (server presented {shown}, expected known_hosts {})",
                                    kh.join(", ")
                                ),
                            )
                        }
                    }
                    HostKeyTrustStatus::Revoked => (false, "revoked in known_hosts".into()),
                    HostKeyTrustStatus::Unknown => (
                        false,
                        format!(
                            "untrusted ({} {} — pass --host-key {} to pin)",
                            keys[0].algorithm, keys[0].fingerprint, keys[0].fingerprint
                        ),
                    ),
                    HostKeyTrustStatus::UnsupportedAlgorithmOnly => (
                        false,
                        format!(
                            "untrusted (known_hosts has unsupported algorithm only; server offered {} {})",
                            keys[0].algorithm, keys[0].fingerprint
                        ),
                    ),
                };
                if !trusted {
                    healthy = false;
                }
                probe_json = Some(serde_json::json!({
                    "ok": trusted,
                    "reachable": true,
                    "trusted": trusted,
                    "presented": presented,
                    "detail": detail,
                }));
                probe_line = Some(detail);
            }
            ProbeOutcome::UnsupportedAlgorithmOnly(algs) => {
                healthy = false;
                let msg = format!(
                    "unsupported host key algorithm(s) ({}); Ed25519 or ECDSA required",
                    algs.join(", ")
                );
                probe_json = Some(serde_json::json!({
                    "ok": false,
                    "reachable": true,
                    "trusted": false,
                    "unsupported_algorithms": algs,
                    "error": msg,
                }));
                probe_line = Some(msg);
            }
            ProbeOutcome::Unreachable(why) => {
                healthy = false;
                probe_json = Some(serde_json::json!({
                    "ok": false,
                    "reachable": false,
                    "trusted": false,
                    "error": why,
                }));
                probe_line = Some(format!("unreachable ({why})"));
            }
        },
    }

    if json {
        let (resolved_val, resolve_err) = match &resolved_res {
            Ok(res) => {
                let (trust_kind, _) = trust_status_label(&res.known_hosts_status);
                (
                    Some(serde_json::json!({
                        "host": res.host,
                        "port": res.port,
                        "user": res.user,
                        "trust": trust_kind,
                        "host_keys": res.host_keys,
                        "is_loopback": res.is_loopback,
                        "is_tailscale": res.is_tailscale,
                        "allow_tailscale_ssh": res.allow_tailscale_ssh,
                    })),
                    None::<String>,
                )
            }
            Err(e) => (None, Some(e.to_string())),
        };
        let mut obj = serde_json::json!({
            "name": r.name,
            "host": r.host,
            "mode": "direct",
            "transport": "direct",
            "direct_transport": direct_transport_toml_name(r.effective_transport()),
            "tailnet": r.tailnet,
            "wireguard": r.wireguard,
            "status": s,
            "resolved": resolved_val,
            "resolve_error": resolve_err,
        });
        if let Some(p) = probe_json
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("probe".into(), p);
        }
        println!("{}", serde_json::to_string_pretty(&obj)?);
        return Ok(if healthy {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    println!("{} ({})", r.name, host_label(r));
    println!(
        "  mode:        direct ({})",
        direct_transport_label(r.effective_transport())
    );
    if let Some(wg) = &r.wireguard {
        println!("  wireguard:   {wg}");
    }
    match &resolved_res {
        Ok(res) => {
            println!(
                "  target:      {}@{}",
                res.user,
                format_host_port(&res.host, res.port)
            );
            let (_, trust_desc) = trust_status_label(&res.known_hosts_status);
            println!("  host_keys:   {trust_desc}");
            if res.allow_tailscale_ssh {
                println!("  tailscale:   yes (Tailscale SSH allowed)");
            }
            println!("  proxy_check: ok (no ProxyJump/ProxyCommand)");
        }
        Err(e) => {
            println!("  resolve:     error ({e})");
        }
    }
    match s {
        None => println!("  state:       not connected (Thurm is not running or has not connected yet)"),
        Some(s) => {
            println!("  state:       {}", s.phase.label());
            if let Some(m) = &s.message {
                for (i, line) in m.lines().enumerate() {
                    println!(
                        "  {}{line}",
                        if i == 0 { "message:     " } else { "             " }
                    );
                }
            }
            if let Some(at) = s.retry_at {
                let secs = at.saturating_sub(thurm_remote::tunnel::now_secs());
                println!("  retry in:    {secs} s");
            }
        }
    }
    if let Some(line) = probe_line {
        println!("  probe:       {line}");
    }
    Ok(if healthy {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub struct HandoffOptions {
    pub remote: Option<String>,
    pub preset: Option<String>,
    pub branch: Option<String>,
    pub path: Option<PathBuf>,
    pub list: bool,
    pub fetch: Option<String>,
    pub cleanup: Option<String>,
    pub force: bool,
}

pub fn handoff_cmd(o: HandoffOptions, json: bool) -> R {
    let reg = Registry::default();
    if o.list {
        let all = reg.list();
        if json {
            println!("{}", serde_json::to_string_pretty(&all)?);
        } else if all.is_empty() {
            println!("no handoffs");
        } else {
            for h in all {
                println!(
                    "{:<48} {:<10} {}{}",
                    h.id,
                    h.fetched
                        .as_deref()
                        .map(|s| &s[..s.len().min(10)])
                        .unwrap_or("-"),
                    h.repo,
                    h.fetch_error
                        .as_deref()
                        .map(|e| format!("  (fetch failed: {})", first_line(e)))
                        .unwrap_or_default()
                );
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(id) = o.fetch.or(o.cleanup.clone()) {
        let mut h = reg
            .get(&id)
            .ok_or_else(|| format!("no handoff {id:?} (see `thurm handoff --list`)"))?;
        let cfg = Config::load()?;
        let ep = thurm_remote::wireguard::ssh_endpoint_for_config(&cfg, &h.host)?;
        let host = SshHost {
            name: ep.remote.name.clone(),
            ssh: ep.ssh.clone(),
        };
        if o.cleanup.is_some() {
            let out = handoff::cleanup(&host, &mut h, o.force);
            match out {
                Ok(out) => {
                    reg.remove(&h.id)?;
                    thurm_remote::task::TaskRegistry::default().remove_by_handoff_id(&h.id)?;
                    println!("{}", out.message);
                }
                Err(e) => {
                    reg.record_fetch(&h)?;
                    return Err(format!("{e}; pass --force to remove it anyway").into());
                }
            }
        } else {
            let res = handoff::fetch(&host, &mut h);
            reg.record_fetch(&h)?;
            let sha = res?;
            println!("{} → {sha}", h.tracking_ref());
        }
        return Ok(ExitCode::SUCCESS);
    }

    let name = o.remote.ok_or("which host? pass --remote NAME")?;
    let cfg = Config::load()?;
    if cfg.remote(&name).is_some_and(|r| r.mode == RemoteMode::Direct) {
        return Err(format!(
            "host '{name}' uses mode = \"direct\" (no thurmd daemon); handoff requires a thurmd host"
        )
        .into());
    }
    let ep = thurm_remote::wireguard::ssh_endpoint_for_config(&cfg, &name)?;
    let host = SshHost {
        name: ep.remote.name.clone(),
        ssh: ep.ssh.clone(),
    };
    // The agent's tab opens through the app: it must be connected.
    let client = connect_remote(&name)?;
    let path = match o.path {
        Some(p) => p,
        None => std::env::current_dir()?,
    };
    // Recorded as soon as the worktree exists on the host: findable for --fetch and
    // --cleanup even when its pane never starts.
    let mut h = handoff::prepare_registered(&host, &path, o.branch.as_deref(), &reg)?;
    let stranded = |e: String| format!("{e}; the handoff {} stays for --fetch or --cleanup", h.id);
    let cfg = Config::load().unwrap_or_default();
    let created = client.request(Request::CreatePane(CreatePane {
        cwd: Some(h.worktree.clone()),
        agent_preset: o.preset.clone(),
        size: PaneSize {
            cols: cfg.window.columns,
            rows: cfg.window.rows,
            ..Default::default()
        },
        ..Default::default()
    }));
    let pane = match created {
        Ok(Response::PaneCreated { pane }) => pane,
        Ok(other) => return Err(stranded(format!("unexpected response {other:?}")).into()),
        Err(e) => return Err(stranded(format!("creating the agent's pane: {e}")).into()),
    };
    h.pane = Some(pane);
    reg.update(&h.id, |x| x.pane = Some(pane))?;
    if let Err(e) = client.request(Request::Ui(UiCommand::NewTab {
        pane,
        new_window: false,
    })) {
        eprintln!("thurm: the agent's pane runs but no tab opened: {e}");
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&h)?);
    } else {
        println!(
            "Handed off {} to {name}: {} in {}{}",
            h.repo,
            h.branch,
            h.worktree,
            if h.wip {
                " (with your uncommitted changes as a WIP commit)"
            } else {
                ""
            }
        );
        println!(
            "Committed work comes back as {} (`thurm handoff --fetch {}`).",
            h.tracking_ref(),
            h.id
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `thurm remote ports NAME`: each pane's listening ports and what listens.
pub fn ports_cmd(name: &str, json: bool) -> R {
    if remote_config(name)?.mode == RemoteMode::Direct {
        return Err(format!(
            "host '{name}' uses mode = \"direct\" (no thurmd daemon to list ports)"
        )
        .into());
    }
    let c = connect_remote(name)?;
    if !c.has_capability(thurm_proto::CAP_PORTS) {
        return Err(format!(
            "Thurm on {name} is too old to list ports; `thurm remote install {name}`"
        )
        .into());
    }
    let Response::Ports(list) = c.request(Request::Ports { pane: None })? else {
        return Err("unexpected answer from the daemon".into());
    };
    if json {
        println!("{}", serde_json::to_string(&ports_json(&list))?);
        return Ok(ExitCode::SUCCESS);
    }
    print!("{}", ports_table(&list));
    Ok(ExitCode::SUCCESS)
}

fn ports_json(list: &[thurm_proto::PanePorts]) -> serde_json::Value {
    serde_json::json!(
        list.iter()
            .map(|p| serde_json::json!({
                "pane": p.pane,
                "complete": p.complete,
                "ports": p.ports,
            }))
            .collect::<Vec<_>>()
    )
}

fn ports_table(list: &[thurm_proto::PanePorts]) -> String {
    let rows: Vec<_> = list
        .iter()
        .flat_map(|p| p.ports.iter().map(move |e| (p.pane, e)))
        .collect();
    let partial = "(some processes could not be read: their ports are not listed)\n";
    let incomplete = list.iter().any(|p| !p.complete);
    if rows.is_empty() {
        return if incomplete {
            format!("no ports\n{partial}")
        } else {
            "no ports\n".into()
        };
    }
    let mut out = format!(
        "{:<6} {:<6} {:<16} {:<8} COMMAND\n",
        "PANE", "PORT", "ADDRESS", "PID"
    );
    for (pane, e) in rows {
        let command: String = e.command.chars().take(80).collect();
        out.push_str(&format!(
            "{:<6} {:<6} {:<16} {:<8} {command}\n",
            pane, e.port, e.address, e.pid
        ));
    }
    if incomplete {
        out.push_str(partial);
    }
    out
}

/// `thurm remote forwards [NAME]`: the forwards the app has open, as this machine's daemon
/// last heard of them, with the connections each carries.
pub fn forwards_cmd(c: &Client, name: Option<&str>, json: bool) -> R {
    if let Some(name) = name
        && remote_config(name)?.mode == RemoteMode::Direct
    {
        return Err(format!(
            "host '{name}' uses mode = \"direct\" (no thurmd daemon or port forwarding)"
        )
        .into());
    }
    let listed = crate::ext::call(
        c,
        thurm_proto::ext::method::FORWARDS_LIST,
        serde_json::Value::Null,
    )?;
    let mut list: Vec<thurm_proto::ext::ForwardInfo> = serde_json::from_value(listed)?;
    list.retain(|f| name.is_none_or(|n| f.host == n));
    list.sort_by(|a, b| (&a.host, a.remote_port, a.id).cmp(&(&b.host, b.remote_port, b.id)));
    if json {
        println!("{}", serde_json::to_string(&list)?);
    } else {
        print!("{}", forwards_table(&list));
    }
    Ok(ExitCode::SUCCESS)
}

fn forwards_table(list: &[thurm_proto::ext::ForwardInfo]) -> String {
    if list.is_empty() {
        return "no forwards\n".into();
    }
    let host = list
        .iter()
        .map(|f| f.host.chars().count())
        .max()
        .unwrap_or(0)
        .max("HOST".len());
    let mut out = format!(
        "{:<host$} {:<6} {:<6} {:<11} URL\n",
        "HOST", "PORT", "LOCAL", "CONNECTIONS"
    );
    for f in list {
        // An app that does not count them says nothing: not the same as none.
        let connections = f
            .connections
            .map_or_else(|| "-".to_owned(), |n| n.to_string());
        out.push_str(&format!(
            "{:<host$} {:<6} {:<6} {:<11} {}\n",
            f.host, f.remote_port, f.local_port, connections, f.url
        ));
    }
    out
}

/// Whether `thurm remote forward` opens the browser: not with `--no-open`, nor with `--json`.
fn opens_browser(open: bool, json: bool) -> bool {
    open && !json
}

/// `thurm remote forward NAME PORT|URL`: opens the port here until interrupted.
pub fn forward_cmd(name: &str, target: &str, local: Option<u16>, open: bool, json: bool) -> R {
    let (port, url) = match target.parse::<u16>() {
        Ok(p) if p > 0 => (p, None),
        _ => {
            let u = thurm_remote::policy::LocalUrl::parse(target).ok_or_else(|| {
                format!("{target} is neither a port nor a link to {name}'s localhost")
            })?;
            (u.port, Some(target))
        }
    };
    thurm_remote::forward::forwardable(&remote_config(name)?)?;
    connect_remote(name)?;
    let forwards = thurm_remote::forward::Forwards::default();
    forwards.check(name)?;
    let (fw, _) = forwards.open_for(name, port, local, url)?;
    let url = fw.local_url(url);
    if json {
        println!(
            "{}",
            serde_json::json!({
                "host": name, "remote_port": port, "local_port": fw.local, "url": url,
            })
        );
    } else {
        println!("{url}");
        eprintln!("{name}:{port} → localhost:{} (Ctrl-C to stop)", fw.local);
    }
    let _ = std::io::stdout().flush();
    // JSON is for scripts: they open what they want themselves.
    if opens_browser(open, json) {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        if let Err(e) = std::process::Command::new(opener)
            .arg(&url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            eprintln!("could not open {url}: {e}");
        }
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(sig, stop.clone())?;
    }
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let _ = forwards.close(fw.id);
    Ok(ExitCode::SUCCESS)
}

/// `thurm remote forward NAME --ssh-agent`: safely forwards the configured local SSH agent socket
/// to a private remote socket until interrupted, cleaning up the remote socket on exit.
pub fn forward_ssh_agent_cmd(name: &str, json: bool) -> R {
    let cfg = Config::load()?;
    let remote = cfg.remote(name).cloned().ok_or_else(|| {
        let known: Vec<&str> = cfg.remote.iter().map(|r| r.name.as_str()).collect();
        if known.is_empty() {
            format!("no remote named {name:?} (add one with `thurm remote add {name} <address>`)")
        } else {
            format!(
                "no remote named {name:?} (configured: {})",
                known.join(", ")
            )
        }
    })?;
    thurm_remote::forward::forwardable(&remote)?;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(sig, stop.clone())?;
    }
    let ep = thurm_remote::wireguard::ssh_endpoint_for_config(&cfg, name)?;
    let mut fwd = thurm_remote::forward::SshAgentForward::start_cancellable(
        &ep.ssh,
        cfg.ssh_agent,
        &cfg.ssh_agent_socket,
        Some(&stop),
    )?;
    let export_cmd = fwd.export_command()?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "host": name,
                "agent": fwd.agent().as_str(),
                "local_socket": fwd.local_socket().display().to_string(),
                "remote_socket": fwd.remote_socket(),
                "export": export_cmd,
            })
        );
    } else {
        println!("{export_cmd}");
        eprintln!(
            "{name}: forwarding {} SSH agent → {} (Ctrl-C to stop)",
            fwd.agent().label(),
            fwd.remote_socket()
        );
    }
    let _ = std::io::stdout().flush();

    let mut exit_code = ExitCode::SUCCESS;
    while !stop.load(std::sync::atomic::Ordering::Acquire) {
        if let Err(e) = fwd.check_alive() {
            if stop.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            eprintln!("thurm: {e}");
            exit_code = ExitCode::FAILURE;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    fwd.stop();
    Ok(exit_code)
}

/// `thurm remote-info` (hidden): what the app's install check reads over ssh.
pub fn remote_info() -> R {
    let info = ThurmInfo {
        daemon_id: thurm_config::daemon_id().ok(),
        ..ThurmInfo::current()
    };
    println!("{}", serde_json::to_string(&info)?);
    Ok(ExitCode::SUCCESS)
}

pub struct DiscoverOptions {
    pub all: bool,
    pub include_plain: bool,
    pub timeout_ms: Option<u32>,
    pub add: Option<String>,
    pub assume: Option<bool>,
    pub json: bool,
}

pub fn discover_cmd(o: DiscoverOptions) -> R {
    discover_with(
        o,
        |opts| {
            if let Ok(c) = Client::connect_with_timeout(
                ConnectOptions {
                    socket: thurm_config::socket_path(),
                    spawn_daemon: None,
                    client_name: "thurm-cli",
                    ui: false,
                },
                &[],
                Some(Duration::from_secs(2)),
                |_| {},
                || {},
            ) && c.has_capability(thurm_proto::CAP_TAILNET_DISCOVER)
            {
                match c.request_timeout(
                    Request::TailnetDiscover(opts.clone()),
                    Some(Duration::from_secs(60)),
                ) {
                    Ok(Response::TailnetDiscovered(peers)) => return Ok(peers),
                    Ok(other) => {
                        return Err(format!("unexpected daemon response: {other:?}").into());
                    }
                    Err(ClientError::Daemon(msg)) => return Err(msg.into()),
                    Err(_) => {}
                }
            }
            let cfg = Config::load()?;
            thurm_remote::discover::discover(
                &thurm_config::tailnet_dial_socket_path(),
                &cfg.remote,
                opts,
            )
            .map_err(Into::into)
        },
        || {
            if let Ok(c) = Client::connect_with_timeout(
                ConnectOptions {
                    socket: thurm_config::socket_path(),
                    spawn_daemon: None,
                    client_name: "thurm-cli",
                    ui: false,
                },
                &[],
                Some(Duration::from_secs(2)),
                |_| {},
                || {},
            ) {
                let _ = c.request_timeout(Request::ReloadConfig, Some(Duration::from_secs(3)));
            }
        },
    )
}

fn discover_with<F, G>(o: DiscoverOptions, fetch: F, mut reload_daemon: G) -> R
where
    F: FnOnce(&TailnetDiscoverOptions) -> Result<Vec<DiscoveredPeer>, Box<dyn std::error::Error>>,
    G: FnMut(),
{
    let opts = TailnetDiscoverOptions {
        include_non_thurm: o.all,
        include_offline: o.all,
        include_plain: o.include_plain,
        timeout_ms: o.timeout_ms,
    };
    let peers = fetch(&opts)?;

    if !o.json {
        if peers.is_empty() {
            println!("no tailnet peers discovered");
        } else {
            print!("{}", format_discovered_peers_table(&peers));
        }
    }

    let Some(target) = o.add.as_deref() else {
        if o.json {
            println!("{}", serde_json::to_string_pretty(&peers)?);
        }
        return Ok(ExitCode::SUCCESS);
    };

    let targets: Vec<&DiscoveredPeer> = if target.trim().is_empty() {
        peers
            .iter()
            .filter(|p| !p.already_saved && p.status == PeerProbeStatus::Ready)
            .collect()
    } else {
        let q = target.trim().trim_end_matches('.');
        let matched: Vec<&DiscoveredPeer> = peers
            .iter()
            .filter(|p| {
                p.name.eq_ignore_ascii_case(q)
                    || p.dns_name
                        .trim_end_matches('.')
                        .eq_ignore_ascii_case(q)
                    || p.addrs.iter().any(|ip| ip == q)
            })
            .collect();
        if matched.is_empty() {
            return Err(format!("no discovered tailnet peer matching {target:?}").into());
        }
        for p in &matched {
            if p.already_saved {
                return Err(format!("peer {:?} is already configured as a remote", p.name).into());
            }
            if p.status != PeerProbeStatus::Ready {
                return Err(format!(
                    "peer {:?} is not ready: {}",
                    p.name,
                    peer_status_summary(p)
                )
                .into());
            }
        }
        matched
    };

    let mut added_names = Vec::new();
    if targets.is_empty() && !o.json {
        println!("no new ready tailnet peers to add");
    }
    for peer in targets {
        if let Some(name) = add_discovered_peer(peer, o.assume, o.json, &mut reload_daemon)? {
            added_names.push(name);
        }
    }
    if o.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "peers": peers,
                "added": added_names,
            }))?
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn add_discovered_peer(
    peer: &DiscoveredPeer,
    assume: Option<bool>,
    json: bool,
    reload_daemon: &mut impl FnMut(),
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    if peer.status != PeerProbeStatus::Ready {
        return Err(format!("peer {:?} is not ready", peer.name).into());
    }
    let url = peer
        .url
        .as_deref()
        .filter(|u| !u.trim().is_empty())
        .ok_or_else(|| format!("peer {:?} has no tailnet endpoint URL", peer.name))?;
    let name = RemoteConfig::suggest_name(&peer.name);
    thurm_config::validate_new_remote_name(&name)?;
    let cfg = Config::load()?;
    if let Some(existing) = cfg
        .remote
        .iter()
        .find(|r| r.name.eq_ignore_ascii_case(&name))
    {
        return Err(format!(
            "cannot add {:?}: a remote named {:?} already exists",
            peer.dns_name, existing.name
        )
        .into());
    }
    let candidate = Candidate {
        ssh_target: None,
        tailnet: Some(url.to_owned()),
        iroh_endpoint_id: None,
        daemon_id: peer.daemon_id.clone(),
    };
    if let Err(e) = add::check_new(&name, &candidate, &cfg.remote) {
        return Err(failed(e));
    }

    let question = format!("Add tailnet remote {name:?} ({url}) to config?");
    if !ask(&question, true, assume)? {
        if !json {
            println!("skipped {name}");
        }
        return Ok(None);
    }

    let entry = RemoteConfig {
        name: name.clone(),
        host: String::new(),
        tailnet: Some(url.to_owned()),
        daemon_id: peer.daemon_id.clone(),
        ..Default::default()
    };
    entry.validate()?;
    thurm_config::edit_remotes(|t| thurm_config::with_remote_added(t, &entry))?;
    if let Err(e) = thurm_config::mark_remote_added(&entry.name) {
        eprintln!("warning: could not mark {name} newly added: {e}");
    }
    reload_daemon();
    if !json {
        println!("added tailnet remote {name:?} ({url})");
    }
    Ok(Some(name))
}

fn peer_status_summary(peer: &DiscoveredPeer) -> String {
    match peer.status {
        PeerProbeStatus::Ready => match (peer.protocol, peer.build.as_deref()) {
            (Some(v), Some(b)) => format!("ready (v{v}, {b})"),
            (Some(v), None) => format!("ready (v{v})"),
            _ => "ready".into(),
        },
        PeerProbeStatus::ProtocolMismatch => {
            let v = peer
                .protocol
                .map(|p| format!("v{p}"))
                .unwrap_or_else(|| "unknown".into());
            match peer.detail.as_deref() {
                Some(d) => format!("protocol_mismatch ({v}: {d})"),
                None => format!("protocol_mismatch ({v})"),
            }
        }
        PeerProbeStatus::NotThurm => match peer.detail.as_deref() {
            Some(d) => format!("not_thurm ({d})"),
            None => "not_thurm".into(),
        },
        PeerProbeStatus::Offline => match peer.detail.as_deref() {
            Some(d) => format!("offline ({d})"),
            None => "offline".into(),
        },
    }
}

fn format_discovered_peers_table(peers: &[DiscoveredPeer]) -> String {
    let mut out = String::new();
    for p in peers {
        let saved = if p.already_saved { " [saved]" } else { "" };
        let url = p.url.as_deref().unwrap_or("-");
        out.push_str(&format!(
            "{:<18} {:<32} {:<26} {}{}\n",
            p.name,
            p.dns_name.trim_end_matches('.'),
            peer_status_summary(p),
            url,
            saved,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use thurm_proto::{PanePorts, PortEntry};

    #[test]
    fn json_output_opens_no_browser() {
        assert!(opens_browser(true, false));
        assert!(!opens_browser(true, true));
        assert!(!opens_browser(false, false));
        assert!(!opens_browser(false, true));
    }

    #[test]
    fn forwards_print_as_a_table() {
        use thurm_proto::ext::ForwardInfo;
        let forward = |host: &str, remote_port, local_port, connections| ForwardInfo {
            id: 1,
            host: host.into(),
            remote_port,
            local_port,
            url: format!("http://localhost:{local_port}/"),
            connections,
        };
        let t = forwards_table(&[
            forward("devbox", 5173, 5173, Some(2)),
            forward("build-machine", 3000, 13000, None),
        ]);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[0], "HOST          PORT   LOCAL  CONNECTIONS URL");
        assert_eq!(
            lines[1],
            "devbox        5173   5173   2           http://localhost:5173/"
        );
        // An app that does not count connections: unknown, not none.
        assert_eq!(
            lines[2],
            "build-machine 3000   13000  -           http://localhost:13000/"
        );
        assert_eq!(forwards_table(&[]), "no forwards\n");
    }

    #[test]
    fn ports_print_as_a_table() {
        let entry = |port, pid, command: &str| PortEntry {
            port,
            address: "127.0.0.1".into(),
            pid,
            command: command.into(),
        };
        let list = vec![
            PanePorts {
                pane: 3,
                ports: vec![entry(5173, 812, "node vite")],
                complete: true,
            },
            PanePorts {
                pane: 7,
                ports: vec![],
                complete: false,
            },
        ];
        let t = ports_table(&list);
        let lines: Vec<&str> = t.lines().collect();
        assert!(lines[0].starts_with("PANE   PORT"), "{t}");
        assert!(lines[1].starts_with("3      5173   127.0.0.1"), "{t}");
        assert!(lines[1].ends_with("node vite"), "{t}");
        assert!(t.contains("could not be read"), "{t}");
        assert_eq!(ports_table(&[]), "no ports\n");
        // Nothing found where something could not be read: not a plain "no ports".
        let unread = [PanePorts {
            pane: 7,
            ports: vec![],
            complete: false,
        }];
        assert_eq!(
            ports_table(&unread),
            "no ports\n(some processes could not be read: their ports are not listed)\n"
        );
        assert_eq!(ports_json(&list)[0]["ports"][0]["port"], 5173);
    }

    #[test]
    fn remote_add_validates_wireguard_profile_and_builds_entry() {
        crate::wireguard::test_support::with_temp_config_dir("remote-add-wg", |dir| {
            let cfg_file = dir.join("config.toml");
            std::fs::write(
                &cfg_file,
                "[wireguard.home]\n\
                 endpoint = \"vpn.example.com:51820\"\n\
                 server_public_key = \"AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=\"\n\
                 private_key = \"AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=\"\n\
                 address = \"10.66.66.2/24\"\n",
            )
            .unwrap();

            // Invalid profile name rejected.
            let err = add(AddOptions {
                name: "box".into(),
                address: "me@10.66.66.10".into(),
                wireguard: Some("bad profile".into()),
                assume: Some(false),
                ..Default::default()
            })
            .unwrap_err();
            assert!(err.to_string().contains("wireguard profile name"), "{err}");

            // Empty profile name rejected.
            let err = add(AddOptions {
                name: "box".into(),
                address: "me@10.66.66.10".into(),
                wireguard: Some("   ".into()),
                assume: Some(false),
                ..Default::default()
            })
            .unwrap_err();
            assert!(err.to_string().contains("wireguard profile name"), "{err}");

            // Unknown profile rejected clearly.
            let err = add(AddOptions {
                name: "box".into(),
                address: "me@10.66.66.10".into(),
                wireguard: Some("office".into()),
                assume: Some(false),
                ..Default::default()
            })
            .unwrap_err();
            assert!(
                err.to_string().contains("unknown wireguard profile")
                    && err.to_string().contains("home"),
                "{err}"
            );

            // Tailnet + WireGuard rejected (both --tailnet and *.ts.net / ws://).
            let err = add(AddOptions {
                name: "box".into(),
                address: "me@10.66.66.10".into(),
                tailnet: Some("box".into()),
                wireguard: Some("home".into()),
                assume: Some(false),
                ..Default::default()
            })
            .unwrap_err();
            assert!(err.to_string().contains("cannot combine tailnet and wireguard"), "{err}");

            let err = add(AddOptions {
                name: "box".into(),
                address: "bastion.tail1234.ts.net".into(),
                wireguard: Some("home".into()),
                assume: Some(false),
                ..Default::default()
            })
            .unwrap_err();
            assert!(err.to_string().contains("cannot combine tailnet and wireguard"), "{err}");

            // RemoteConfig builder preserves wireguard profile name (never hardcoded None).
            let opts = AddOptions {
                name: "box".into(),
                address: "me@10.66.66.10".into(),
                socket: Some("/run/t.sock".into()),
                icon: Some("server".into()),
                wireguard: Some("home".into()),
                assume: Some(true),
                ..Default::default()
            };
            let entry = build_ssh_remote_config(&opts, "me@10.66.66.10", Some("d1".into()), Some("home"));
            assert_eq!(entry.wireguard.as_deref(), Some("home"));
            thurm_config::edit_remotes(|t| thurm_config::with_remote_added(t, &entry)).unwrap();
            assert_eq!(
                Config::load().unwrap().remote("box").unwrap().wireguard.as_deref(),
                Some("home")
            );
        });
    }

    #[test]
    fn remote_edit_attaches_changes_and_clears_wireguard_and_list_surfaces_it() {
        crate::wireguard::test_support::with_temp_config_dir("remote-edit-wg", |dir| {
            let cfg_file = dir.join("config.toml");
            std::fs::write(
                &cfg_file,
                "[wireguard.home]\n\
                 endpoint = \"vpn.example.com:51820\"\n\
                 server_public_key = \"AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=\"\n\
                 private_key = \"AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=\"\n\
                 address = \"10.66.66.2/24\"\n\n\
                 [wireguard.office]\n\
                 endpoint = \"office.example.com:51820\"\n\
                 server_public_key = \"AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=\"\n\
                 private_key = \"AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=\"\n\
                 address = \"10.77.77.2/24\"\n\n\
                 [[remote]]\n\
                 name = \"box\"\n\
                 host = \"me@10.66.66.10\"\n\n\
                 [[remote]]\n\
                 name = \"tsbox\"\n\
                 tailnet = \"wss://tsbox.tail1234.ts.net/v1/connect\"\n",
            )
            .unwrap();

            // Unknown profile fails before editing.
            let err = edit(EditOptions {
                name: "box".into(),
                wireguard: Some("missing".into()),
                ..Default::default()
            })
            .unwrap_err();
            assert!(err.to_string().contains("unknown wireguard profile"), "{err}");

            // Tailnet remote rejects --wireguard.
            let err = edit(EditOptions {
                name: "tsbox".into(),
                wireguard: Some("home".into()),
                ..Default::default()
            })
            .unwrap_err();
            assert!(err.to_string().contains("cannot combine tailnet and wireguard"), "{err}");

            // Attach `home`.
            let _ = edit(EditOptions {
                name: "box".into(),
                wireguard: Some("home".into()),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(
                Config::load().unwrap().remote("box").unwrap().wireguard.as_deref(),
                Some("home")
            );

            // Change to `office`.
            let _ = edit(EditOptions {
                name: "box".into(),
                wireguard: Some("office".into()),
                ..Default::default()
            })
            .unwrap();
            let cfg = Config::load().unwrap();
            let r = cfg.remote("box").unwrap();
            assert_eq!(r.wireguard.as_deref(), Some("office"));

            // `remote list` table and JSON surface the WireGuard profile name clearly.
            let table = remote_list_table(&[(r.clone(), None)]);
            assert!(table.contains("wireguard (office)"), "{table}");
            let json = remote_list_json_value(r, None);
            assert_eq!(json["wireguard"], "office");
            assert_eq!(json["name"], "box");
            assert_eq!(json["host"], "me@10.66.66.10");

            // Clear with --clear-wireguard.
            let _ = edit(EditOptions {
                name: "box".into(),
                clear_wireguard: true,
                ..Default::default()
            })
            .unwrap();
            assert_eq!(Config::load().unwrap().remote("box").unwrap().wireguard, None);
        });
    }

    const TEST_FP_ED: &str = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU";
    const TEST_FP_ALT: &str = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    fn write_direct_ssh_fixture(
        dir: &Path,
        known_hosts_body: &str,
        ssh_config_extra: &str,
    ) -> ResolveOptions {
        let ssh_cfg = dir.join("ssh_config");
        let kh = dir.join("known_hosts");
        std::fs::write(&kh, known_hosts_body).unwrap();
        std::fs::write(
            &ssh_cfg,
            format!(
                "Host *\n\
                 \tUser alice\n\
                 \tUserKnownHostsFile {}\n\
                 \tGlobalKnownHostsFile none\n\
                 \tIdentityAgent none\n\
                 {ssh_config_extra}",
                kh.display()
            ),
        )
        .unwrap();
        ResolveOptions {
            ssh_program: PathBuf::from("ssh"),
            ssh_keygen_program: PathBuf::from("ssh-keygen"),
            ssh_config: Some(ssh_cfg),
            home: Some(dir.to_path_buf()),
            agent_env: thurm_config::SshAgentEnv {
                home: Some(dir.to_path_buf()),
                xdg_runtime_dir: None,
                ssh_auth_sock: None,
            },
        }
    }

    #[test]
    fn direct_add_security_and_tofu_rules() {
        crate::wireguard::test_support::with_temp_config_dir("direct-add-sec", |dir| {
            let cfg_file = dir.join("config.toml");
            std::fs::write(
                &cfg_file,
                "[wireguard.home]\n\
                 endpoint = \"vpn.example.com:51820\"\n\
                 server_public_key = \"AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=\"\n\
                 private_key = \"AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=\"\n\
                 address = \"10.66.66.2/24\"\n",
            )
            .unwrap();

            // Direct flags rejected when --mode thurmd.
            let err = add(AddOptions {
                name: "d1".into(),
                address: "me@box".into(),
                mode: RemoteMode::Thurmd,
                transport: Some(DirectTransport::Ssh),
                ..Default::default()
            })
            .unwrap_err();
            assert!(err.to_string().contains("require --mode direct"), "{err}");

            // ws://, wss://, --socket, --tailnet, and ssh + mosh_server rejected in direct mode.
            for bad in [
                AddOptions {
                    name: "d1".into(),
                    address: "wss://box.ts.net/v1/connect".into(),
                    mode: RemoteMode::Direct,
                    ..Default::default()
                },
                AddOptions {
                    name: "d1".into(),
                    address: "me@box".into(),
                    mode: RemoteMode::Direct,
                    socket: Some("/tmp/x.sock".into()),
                    ..Default::default()
                },
                AddOptions {
                    name: "d1".into(),
                    address: "me@box".into(),
                    mode: RemoteMode::Direct,
                    tailnet: Some("box".into()),
                    ..Default::default()
                },
                AddOptions {
                    name: "d1".into(),
                    address: "me@box".into(),
                    mode: RemoteMode::Direct,
                    transport: Some(DirectTransport::Ssh),
                    mosh_server: Some("/usr/bin/mosh-server".into()),
                    ..Default::default()
                },
            ] {
                assert!(add(bad).is_err());
            }

            let opts = write_direct_ssh_fixture(dir, "", "");
            let cfg = Config::load().unwrap();

            // mosh_only + wireguard is allowed in direct mode (Mosh runs over thurm-wg UDP).
            let exit = add_direct_with(
                &AddOptions {
                    name: "wg-mosh-only".into(),
                    address: "me@10.66.66.10".into(),
                    mode: RemoteMode::Direct,
                    transport: Some(DirectTransport::MoshOnly),
                    wireguard: Some("home".into()),
                    host_keys: vec![TEST_FP_ED.into()],
                    ..Default::default()
                },
                Some("home"),
                &cfg,
                &opts,
                false,
                |_| ProbeOutcome::Unreachable("offline".into()),
                |_| unreachable!(),
            )
            .expect("mosh_only + wireguard should succeed");
            assert_eq!(exit, ExitCode::SUCCESS);
            let saved_wg = Config::load()
                .unwrap()
                .remote("wg-mosh-only")
                .unwrap()
                .clone();
            assert_eq!(saved_wg.transport, Some(DirectTransport::MoshOnly));
            assert_eq!(saved_wg.wireguard.as_deref(), Some("home"));

            // --yes MUST NEVER auto-trust unknown host keys!
            let err = add_direct_with(
                &AddOptions {
                    name: "d1".into(),
                    address: "alice@[::1]:2222".into(),
                    mode: RemoteMode::Direct,
                    assume: Some(true),
                    ..Default::default()
                },
                None,
                &cfg,
                &opts,
                true,
                |_| {
                    ProbeOutcome::Supported(vec![ProbedHostKey {
                        algorithm: "ssh-ed25519".into(),
                        fingerprint: TEST_FP_ED.into(),
                    }])
                },
                |_| panic!("--yes must not prompt or auto-trust"),
            )
            .unwrap_err();
            assert!(err.to_string().contains("--yes") && err.to_string().contains(TEST_FP_ED), "{err}");
            assert!(Config::load().unwrap().remote("d1").is_none());

            // Non-TTY MUST NEVER auto-trust unknown host keys!
            let err = add_direct_with(
                &AddOptions {
                    name: "d1".into(),
                    address: "alice@[::1]:2222".into(),
                    mode: RemoteMode::Direct,
                    ..Default::default()
                },
                None,
                &cfg,
                &opts,
                false,
                |_| {
                    ProbeOutcome::Supported(vec![ProbedHostKey {
                        algorithm: "ssh-ed25519".into(),
                        fingerprint: TEST_FP_ED.into(),
                    }])
                },
                |_| panic!("non-TTY must not prompt"),
            )
            .unwrap_err();
            assert!(err.to_string().contains("--host-key"), "{err}");

            // Interactive TTY declining TOFU fails closed.
            let err = add_direct_with(
                &AddOptions {
                    name: "d1".into(),
                    address: "alice@[::1]:2222".into(),
                    mode: RemoteMode::Direct,
                    ..Default::default()
                },
                None,
                &cfg,
                &opts,
                true,
                |_| {
                    ProbeOutcome::Supported(vec![ProbedHostKey {
                        algorithm: "ssh-ed25519".into(),
                        fingerprint: TEST_FP_ED.into(),
                    }])
                },
                |_| Ok(false),
            )
            .unwrap_err();
            assert!(err.to_string().contains("not trusted"), "{err}");

            // Unsupported algorithm only (ssh-rsa) fails closed.
            let err = add_direct_with(
                &AddOptions {
                    name: "d1".into(),
                    address: "alice@[::1]:2222".into(),
                    mode: RemoteMode::Direct,
                    ..Default::default()
                },
                None,
                &cfg,
                &opts,
                true,
                |_| ProbeOutcome::UnsupportedAlgorithmOnly(vec!["ssh-rsa".into()]),
                |_| Ok(true),
            )
            .unwrap_err();
            assert!(err.to_string().contains("unsupported host key algorithm"), "{err}");

            // Interactive TTY accepting TOFU pins the fingerprint and sets forward_links = false.
            let _ = add_direct_with(
                &AddOptions {
                    name: "d1".into(),
                    address: "alice@[::1]:2222".into(),
                    mode: RemoteMode::Direct,
                    transport: Some(DirectTransport::Ssh),
                    ..Default::default()
                },
                None,
                &Config::load().unwrap(),
                &opts,
                true,
                |res| {
                    assert_eq!(res.host, "::1");
                    assert_eq!(res.port, 2222);
                    assert!(res.is_loopback);
                    ProbeOutcome::Supported(vec![ProbedHostKey {
                        algorithm: "ssh-ed25519".into(),
                        fingerprint: TEST_FP_ED.into(),
                    }])
                },
                |_| Ok(true),
            )
            .unwrap();
            let saved = Config::load().unwrap();
            let d1 = saved.remote("d1").unwrap();
            assert_eq!(d1.mode, RemoteMode::Direct);
            assert_eq!(d1.transport, Some(DirectTransport::Ssh));
            assert!(!d1.forward_links);
            assert!(!d1.effective_forward_links());
            assert_eq!(d1.host_keys, vec![TEST_FP_ED]);

            // Explicit --host-key rejects live key mismatch, even with --yes!
            let err = add_direct_with(
                &AddOptions {
                    name: "d2".into(),
                    address: "alice@::1".into(),
                    mode: RemoteMode::Direct,
                    host_keys: vec![TEST_FP_ED.into()],
                    assume: Some(true),
                    ..Default::default()
                },
                None,
                &saved,
                &opts,
                false,
                |_| {
                    ProbeOutcome::Supported(vec![ProbedHostKey {
                        algorithm: "ssh-ed25519".into(),
                        fingerprint: TEST_FP_ALT.into(),
                    }])
                },
                |_| unreachable!(),
            )
            .unwrap_err();
            assert!(err.to_string().contains("host key mismatch"), "{err}");

            // Explicit --host-key succeeds offline (unreachable) and saves the pinned key.
            let _ = add_direct_with(
                &AddOptions {
                    name: "d2".into(),
                    address: "alice@::1".into(),
                    mode: RemoteMode::Direct,
                    host_keys: vec![TEST_FP_ED.into()],
                    assume: Some(true),
                    ..Default::default()
                },
                None,
                &saved,
                &opts,
                false,
                |_| ProbeOutcome::Unreachable("connection refused".into()),
                |_| unreachable!(),
            )
            .unwrap();
            assert_eq!(
                Config::load().unwrap().remote("d2").unwrap().host_keys,
                vec![TEST_FP_ED]
            );
        });
    }

    #[test]
    fn direct_known_hosts_revoked_and_proxyjump_fail_closed() {
        crate::wireguard::test_support::with_temp_config_dir("direct-kh-revoked", |dir| {
            std::fs::write(dir.join("config.toml"), "").unwrap();

            let key_path = dir.join("host_ed");
            assert!(
                std::process::Command::new("ssh-keygen")
                    .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                    .arg(&key_path)
                    .status()
                    .unwrap()
                    .success()
            );
            let pub_line = std::fs::read_to_string(key_path.with_extension("pub"))
                .unwrap()
                .trim()
                .to_owned();
            let (fps, _, _) = thurm_remote::direct::parse_ssh_keygen_known_hosts_output(
                &format!("10.20.30.40 {pub_line}"),
            );
            let fp = fps[0].clone();

            // @revoked fails closed immediately.
            let rev_opts = write_direct_ssh_fixture(
                dir,
                &format!("@revoked 10.20.30.40 {pub_line}\n"),
                "",
            );
            let err = add_direct_with(
                &AddOptions {
                    name: "rev".into(),
                    address: "alice@10.20.30.40".into(),
                    mode: RemoteMode::Direct,
                    ..Default::default()
                },
                None,
                &Config::load().unwrap(),
                &rev_opts,
                true,
                |_| panic!("revoked key must fail before probe"),
                |_| panic!("revoked key must not prompt"),
            )
            .unwrap_err();
            assert!(err.to_string().contains("@revoked"), "{err}");

            // Valid known_hosts entry succeeds without prompting (even non-TTY and with --yes).
            let ok_opts = write_direct_ssh_fixture(dir, &format!("10.20.30.40 {pub_line}\n"), "");
            let _ = add_direct_with(
                &AddOptions {
                    name: "khbox".into(),
                    address: "alice@10.20.30.40".into(),
                    mode: RemoteMode::Direct,
                    assume: Some(true),
                    ..Default::default()
                },
                None,
                &Config::load().unwrap(),
                &ok_opts,
                false,
                |_| {
                    ProbeOutcome::Supported(vec![ProbedHostKey {
                        algorithm: "ssh-ed25519".into(),
                        fingerprint: fp.clone(),
                    }])
                },
                |_| unreachable!(),
            )
            .unwrap();
            let r = Config::load().unwrap().remote("khbox").unwrap().clone();
            assert!(r.host_keys.is_empty());

            // status --probe succeeds on matching key and fails on mismatch.
            let ok_code = status_direct_with(
                &Config::load().unwrap(),
                &r,
                None,
                true,
                false,
                &ok_opts,
                |_| {
                    ProbeOutcome::Supported(vec![ProbedHostKey {
                        algorithm: "ssh-ed25519".into(),
                        fingerprint: fp.clone(),
                    }])
                },
            )
            .unwrap();
            assert_eq!(ok_code, ExitCode::SUCCESS);

            let bad_code = status_direct_with(
                &Config::load().unwrap(),
                &r,
                None,
                true,
                false,
                &ok_opts,
                |_| {
                    ProbeOutcome::Supported(vec![ProbedHostKey {
                        algorithm: "ssh-ed25519".into(),
                        fingerprint: TEST_FP_ALT.into(),
                    }])
                },
            )
            .unwrap();
            assert_eq!(bad_code, ExitCode::FAILURE);

            // ProxyJump in ssh config fails closed.
            let proxy_opts = write_direct_ssh_fixture(
                dir,
                &format!("10.20.30.40 {pub_line}\n"),
                "\tProxyJump bastion\n",
            );
            let err = add_direct_with(
                &AddOptions {
                    name: "prox".into(),
                    address: "alice@10.20.30.40".into(),
                    mode: RemoteMode::Direct,
                    ..Default::default()
                },
                None,
                &Config::load().unwrap(),
                &proxy_opts,
                true,
                |_| unreachable!(),
                |_| unreachable!(),
            )
            .unwrap_err();
            assert!(
                err.to_string().to_ascii_lowercase().contains("proxyjump"),
                "{err}"
            );
        });
    }

    #[test]
    fn direct_list_edit_and_daemon_guardrails() {
        crate::wireguard::test_support::with_temp_config_dir("direct-edit-list", |dir| {
            let cfg_file = dir.join("config.toml");
            std::fs::write(
                &cfg_file,
                "[wireguard.home]\n\
                 endpoint = \"vpn.example.com:51820\"\n\
                 server_public_key = \"AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=\"\n\
                 private_key = \"AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=\"\n\
                 address = \"10.66.66.2/24\"\n\n\
                 [[remote]]\n\
                 name = \"thurmbox\"\n\
                 host = \"me@10.0.0.1\"\n\n\
                 [[remote]]\n\
                 name = \"dbox\"\n\
                 host = \"me@10.66.66.10\"\n\
                 mode = \"direct\"\n\
                 transport = \"mosh\"\n\
                 forward_links = false\n",
            )
            .unwrap();

            // `list` table & JSON fields.
            let cfg = Config::load().unwrap();
            let d = cfg.remote("dbox").unwrap();
            let t = cfg.remote("thurmbox").unwrap();
            let table = remote_list_table(&[(d.clone(), None), (t.clone(), None)]);
            assert!(table.contains("direct (mosh)"), "{table}");
            let j_direct = remote_list_json_value(d, None);
            assert_eq!(j_direct["mode"], "direct");
            assert_eq!(j_direct["direct_transport"], "mosh");
            assert_eq!(j_direct["transport"], "direct");
            assert_eq!(j_direct["name"], "dbox");
            let j_thurmd = remote_list_json_value(t, None);
            assert_eq!(j_thurmd["mode"], "thurmd");
            assert_eq!(j_thurmd["direct_transport"], serde_json::Value::Null);
            assert_eq!(j_thurmd["transport"], "ssh");

            // `edit` updates direct fields and validates cross-field constraints.
            let err = edit(EditOptions {
                name: "thurmbox".into(),
                transport: Some(DirectTransport::Ssh),
                ..Default::default()
            })
            .unwrap_err();
            assert!(err.to_string().contains("mode = \"thurmd\""), "{err}");

            let _ = edit(EditOptions {
                name: "dbox".into(),
                ssh: Some("alice@[::1]:2222".into()),
                transport: Some(DirectTransport::MoshOnly),
                user: Some("deploy".into()),
                host_keys: vec![TEST_FP_ED.into()],
                mosh_server: Some("/opt/bin/mosh-server".into()),
                mosh_ports: Some("60000:60100".into()),
                ..Default::default()
            })
            .unwrap();
            let updated = Config::load().unwrap().remote("dbox").unwrap().clone();
            assert_eq!(updated.host, "alice@[::1]:2222");
            assert_eq!(updated.transport, Some(DirectTransport::MoshOnly));
            assert_eq!(updated.user.as_deref(), Some("deploy"));
            assert_eq!(updated.host_keys, vec![TEST_FP_ED]);
            assert_eq!(updated.mosh_server.as_deref(), Some("/opt/bin/mosh-server"));
            assert_eq!(updated.mosh_ports.as_deref(), Some("60000:60100"));

            // Adding wireguard to mosh_only succeeds (Mosh runs over thurm-wg UDP).
            let _ = edit(EditOptions {
                name: "dbox".into(),
                wireguard: Some("home".into()),
                ..Default::default()
            })
            .expect("adding wireguard to mosh_only should succeed");
            let updated_wg = Config::load().unwrap().remote("dbox").unwrap().clone();
            assert_eq!(updated_wg.transport, Some(DirectTransport::MoshOnly));
            assert_eq!(updated_wg.wireguard.as_deref(), Some("home"));

            // Switching to `ssh` + clearing `mosh_server`/`mosh_ports` atomically succeeds.
            let _ = edit(EditOptions {
                name: "dbox".into(),
                transport: Some(DirectTransport::Ssh),
                mosh_server: Some(String::new()),
                mosh_ports: Some(String::new()),
                clear_host_keys: true,
                wireguard: Some("home".into()),
                ..Default::default()
            })
            .unwrap();
            let updated2 = Config::load().unwrap().remote("dbox").unwrap().clone();
            assert_eq!(updated2.transport, Some(DirectTransport::Ssh));
            assert_eq!(updated2.mosh_server, None);
            assert_eq!(updated2.mosh_ports, None);
            assert!(updated2.host_keys.is_empty());
            assert_eq!(updated2.wireguard.as_deref(), Some("home"));

            // Daemon-only guardrails reject `dbox` cleanly.
            let err = connect_remote("dbox")
                .err()
                .expect("direct host must be rejected by connect_remote");
            assert!(
                err.to_string().contains("mode = \"direct\"") && err.to_string().contains("no thurmd daemon"),
                "{err}"
            );
            let err = install_cmd("dbox", Some(false)).unwrap_err();
            assert!(err.to_string().contains("mode = \"direct\""), "{err}");
            let err = doctor_cmd(Some("dbox"), false, None, false).unwrap_err();
            assert!(err.to_string().contains("mode = \"direct\""), "{err}");
            let err = ports_cmd("dbox", false).unwrap_err();
            assert!(err.to_string().contains("mode = \"direct\""), "{err}");
            let err = forward_cmd("dbox", "5173", None, false, false).unwrap_err();
            assert!(err.to_string().contains("mode = \"direct\""), "{err}");
            let err = forward_ssh_agent_cmd("dbox", false).unwrap_err();
            assert!(err.to_string().contains("mode = \"direct\""), "{err}");
            let err = handoff_cmd(
                HandoffOptions {
                    remote: Some("dbox".into()),
                    preset: None,
                    branch: None,
                    path: None,
                    list: false,
                    fetch: None,
                    cleanup: None,
                    force: false,
                },
                false,
            )
            .unwrap_err();
            assert!(err.to_string().contains("mode = \"direct\""), "{err}");
        });
    }

    #[test]
    fn discover_cmd_lists_confirms_and_never_overwrites_colliding_remotes() {
        crate::wireguard::test_support::with_temp_config_dir("discover-cmd", |dir| {
            let cfg_file = dir.join("config.toml");
            std::fs::write(
                &cfg_file,
                "[[remote]]\n\
                 name = \"studio\"\n\
                 host = \"me@studio.example\"\n\
                 daemon_id = \"daemon-studio\"\n\n\
                 [[remote]]\n\
                 name = \"lab\"\n\
                 mode = \"direct\"\n\
                 host = \"me@lab.example\"\n",
            )
            .unwrap();

            let mk_ready_peer = |name: &str, dns: &str, url: &str, did: Option<&str>| {
                DiscoveredPeer {
                    name: name.into(),
                    dns_name: dns.into(),
                    addrs: vec!["100.64.0.10".into()],
                    online: true,
                    status: PeerProbeStatus::Ready,
                    url: Some(url.into()),
                    via: Some("node".into()),
                    protocol: Some(thurm_proto::PROTOCOL_VERSION),
                    build: Some("test".into()),
                    daemon_id: did.map(str::to_owned),
                    already_saved: false,
                    detail: None,
                }
            };

            let mini_peer = mk_ready_peer(
                "mini",
                "mini.tail1234.ts.net",
                "wss://mini.tail1234.ts.net/v1/connect",
                Some("daemon-mini"),
            );
            let studio_collision = mk_ready_peer(
                "studio",
                "studio.tail1234.ts.net",
                "wss://studio.tail1234.ts.net/v1/connect",
                Some("daemon-other"),
            );
            let daemon_collision = mk_ready_peer(
                "studio-alias",
                "studio-alias.tail1234.ts.net",
                "wss://studio-alias.tail1234.ts.net/v1/connect",
                Some("daemon-studio"),
            );
            let direct_collision = mk_ready_peer(
                "lab",
                "lab.tail1234.ts.net",
                "wss://lab.tail1234.ts.net/v1/connect",
                Some("daemon-lab"),
            );

            // 1. Declining confirmation (--no) must leave config untouched.
            assert_eq!(
                discover_with(
                    DiscoverOptions {
                        all: false,
                        include_plain: false,
                        timeout_ms: None,
                        add: Some("mini".into()),
                        assume: Some(false),
                        json: false,
                    },
                    |_| Ok(vec![mini_peer.clone()]),
                    || {},
                )
                .unwrap(),
                ExitCode::SUCCESS
            );
            assert!(Config::load().unwrap().remote("mini").is_none());

            // 2. Non-interactive without --yes/--no requires confirmation when not a terminal,
            //    and explicit --no / prompt must never touch config.
            let non_tty_err = discover_with(
                DiscoverOptions {
                    all: false,
                    include_plain: false,
                    timeout_ms: None,
                    add: Some("mini".into()),
                    assume: if std::io::stdin().is_terminal() {
                        Some(false)
                    } else {
                        None
                    },
                    json: false,
                },
                |_| Ok(vec![mini_peer.clone()]),
                || {},
            );
            if !std::io::stdin().is_terminal() {
                let err = non_tty_err.unwrap_err();
                assert!(
                    err.to_string().contains("--yes") || err.to_string().contains("terminal"),
                    "{err}"
                );
            } else {
                assert_eq!(non_tty_err.unwrap(), ExitCode::SUCCESS);
            }
            assert!(Config::load().unwrap().remote("mini").is_none());

            // 3. Name collision (existing thurmd remote), case-insensitive collision, direct-host collision, and daemon_id collision must refuse cleanly.
            let mut case_collision = mini_peer.clone();
            case_collision.name = "Lab".into();
            case_collision.dns_name = "lab-upper.tail1234.ts.net".into();
            case_collision.url = Some("wss://lab-upper.tail1234.ts.net/v1/connect".into());
            case_collision.daemon_id = Some("daemon-lab-upper".into());
            for colliding in [studio_collision, direct_collision, case_collision, daemon_collision] {
                let name = colliding.name.clone();
                let err = discover_with(
                    DiscoverOptions {
                        all: false,
                        include_plain: false,
                        timeout_ms: None,
                        add: Some(name),
                        assume: Some(true),
                        json: false,
                    },
                    |_| Ok(vec![colliding]),
                    || {},
                )
                .unwrap_err();
                assert!(
                    err.to_string().contains("already")
                        || err.to_string().contains("exists")
                        || err.to_string().contains("studio"),
                    "{err}"
                );
            }
            assert_eq!(
                Config::load().unwrap().remote("studio").unwrap().host,
                "me@studio.example"
            );
            assert_eq!(
                Config::load().unwrap().remote("lab").unwrap().mode,
                RemoteMode::Direct
            );

            // 4. Confirming (--yes) adds new valid ready peer cleanly with daemon_id and tailnet URL.
            let mut reloaded = false;
            assert_eq!(
                discover_with(
                    DiscoverOptions {
                        all: false,
                        include_plain: false,
                        timeout_ms: Some(2500),
                        add: Some("mini".into()),
                        assume: Some(true),
                        json: false,
                    },
                    |opts| {
                        assert_eq!(opts.timeout_ms, Some(2500));
                        Ok(vec![mini_peer.clone()])
                    },
                    || {
                        reloaded = true;
                    },
                )
                .unwrap(),
                ExitCode::SUCCESS
            );
            assert!(reloaded);
            let _ = thurm_config::take_remote_added("mini");
            let saved = Config::load().unwrap().remote("mini").unwrap().clone();
            assert_eq!(
                saved.tailnet.as_deref(),
                Some("wss://mini.tail1234.ts.net/v1/connect")
            );
            assert_eq!(saved.daemon_id.as_deref(), Some("daemon-mini"));

            // 5. Table formatter summarizes status clearly.
            let table = format_discovered_peers_table(&[mini_peer]);
            assert!(table.contains("mini"), "{table}");
            assert!(table.contains("ready"), "{table}");
        });
    }

    #[test]
    fn remote_add_iroh_probes_saves_rejects_duplicates_and_formats_status() {
        struct RemoteDirGuard(Option<std::ffi::OsString>);
        impl Drop for RemoteDirGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => unsafe { std::env::set_var("THURM_REMOTE_DIR", v) },
                    None => unsafe { std::env::remove_var("THURM_REMOTE_DIR") },
                }
            }
        }

        let valid_id = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
        let other_id = "1111111111111111111111111111111111111111111111111111111111111111";
        crate::wireguard::test_support::with_temp_config_dir("iroh-add", |dir| {
            let remote_dir = dir.join("remote-cache");
            std::fs::create_dir_all(&remote_dir).unwrap();
            let _remote_dir_guard = RemoteDirGuard(std::env::var_os("THURM_REMOTE_DIR"));
            unsafe {
                std::env::set_var("THURM_REMOTE_DIR", &remote_dir);
            }

            // 1. Failing probe aborts before saving anything to config.
            let unreachable = add_iroh_with(
                &AddOptions {
                    name: "offline".into(),
                    iroh: Some(valid_id.into()),
                    ..Default::default()
                },
                valid_id,
                None,
                &[],
                |_, _| Err("peer did not answer Hello".into()),
                || false,
            );
            assert!(unreachable.is_err(), "unreachable iroh probe must fail");
            assert!(Config::load().unwrap().remote("offline").is_none());

            // 2. Successful probe saves Iroh-only remote + daemon_id + marks added in isolated dir.
            let mut reloaded = false;
            let code = add_iroh_with(
                &AddOptions {
                    name: "studio".into(),
                    address: String::new(),
                    iroh: Some(valid_id.into()),
                    iroh_relay: Some("https://relay.example.com".into()),
                    ..Default::default()
                },
                valid_id,
                Some("https://relay.example.com"),
                &[],
                |target, _| {
                    assert_eq!(target.endpoint_id, valid_id);
                    assert_eq!(
                        target.relay_url.as_deref(),
                        Some("https://relay.example.com")
                    );
                    Ok(thurm_remote::iroh::Checked {
                        endpoint_id: target.endpoint_id.clone(),
                        relay_url: target.relay_url.clone(),
                        protocol: thurm_proto::PROTOCOL_VERSION,
                        build: thurm_proto::BUILD.into(),
                        daemon_id: Some("daemon-studio-1".into()),
                        compatible: true,
                    })
                },
                || {
                    reloaded = true;
                    false
                },
            )
            .expect("add iroh-only remote");
            assert_eq!(code, ExitCode::SUCCESS);
            assert!(reloaded);
            assert!(remote_dir.join("studio.added").exists());
            assert!(thurm_config::take_remote_added("studio"));

            let saved_cfg = Config::load().unwrap();
            let saved = saved_cfg.remote("studio").unwrap().clone();
            assert!(saved.ssh_target().is_none());
            assert_eq!(saved.daemon_id.as_deref(), Some("daemon-studio-1"));
            let iroh = saved.iroh.as_ref().expect("iroh target saved");
            assert_eq!(iroh.endpoint_id, valid_id);
            assert_eq!(iroh.relay_url.as_deref(), Some("https://relay.example.com"));
            assert_eq!(host_label(&saved), valid_id);
            assert_eq!(transport_label(&saved, None), "iroh");
            let list_json = remote_list_json_value(&saved, None);
            assert_eq!(list_json["transport"], "iroh");
            assert_eq!(list_json["iroh"]["endpoint_id"], valid_id);

            // 3. Named remote status JSON & header include Iroh transport and relay details.
            let status_json = thurmd_status_json(&saved, None);
            assert_eq!(status_json["transport"], "iroh");
            assert_eq!(status_json["iroh"]["endpoint_id"], valid_id);
            assert_eq!(
                status_json["iroh"]["relay_url"],
                "https://relay.example.com"
            );
            let header = format_thurmd_status_header(&saved, None).join("\n");
            assert!(header.contains(&format!("via:      iroh {valid_id}")), "{header}");
            assert!(
                header.contains("relay:    https://relay.example.com"),
                "{header}"
            );

            // 4. Duplicate Iroh endpoint_id under a different name is rejected before probing.
            let mut probe_called = false;
            let dup = add_iroh_with(
                &AddOptions {
                    name: "studio-dup".into(),
                    iroh: Some(valid_id.into()),
                    ..Default::default()
                },
                valid_id,
                None,
                &saved_cfg.remote,
                |_, _| {
                    probe_called = true;
                    unreachable!("duplicate endpoint_id should fail before probing");
                },
                || false,
            );
            let dup_err = dup
                .expect_err("duplicate iroh endpoint_id must be rejected")
                .to_string();
            assert!(
                dup_err.contains("same host") && dup_err.contains("studio"),
                "{dup_err}"
            );
            assert!(!probe_called);

            // 5. Duplicate daemon_id under a different endpoint_id is also rejected.
            let dup_daemon = add_iroh_with(
                &AddOptions {
                    name: "studio-same-daemon".into(),
                    iroh: Some(other_id.into()),
                    ..Default::default()
                },
                other_id,
                None,
                &saved_cfg.remote,
                |target, _| {
                    Ok(thurm_remote::iroh::Checked {
                        endpoint_id: target.endpoint_id.clone(),
                        relay_url: None,
                        protocol: thurm_proto::PROTOCOL_VERSION,
                        build: thurm_proto::BUILD.into(),
                        daemon_id: Some("daemon-studio-1".into()),
                        compatible: true,
                    })
                },
                || false,
            );
            assert!(dup_daemon.is_err(), "duplicate daemon_id must be rejected");

            // 6. Invalid endpoint_id, insecure relay_url, and conflicting flags are rejected.
            assert!(
                add(AddOptions {
                    name: "bad-id".into(),
                    iroh: Some("not-a-hex-id".into()),
                    ..Default::default()
                })
                .is_err()
            );
            assert!(
                add(AddOptions {
                    name: "bad-relay".into(),
                    iroh: Some(valid_id.into()),
                    iroh_relay: Some("http://insecure.example.com".into()),
                    ..Default::default()
                })
                .is_err()
            );
            assert!(
                add(AddOptions {
                    name: "direct-iroh".into(),
                    address: "user@host".into(),
                    mode: RemoteMode::Direct,
                    iroh: Some(valid_id.into()),
                    ..Default::default()
                })
                .is_err()
            );
            assert!(
                add(AddOptions {
                    name: "relay-only".into(),
                    address: "user@host".into(),
                    iroh_relay: Some("https://relay.example.com".into()),
                    ..Default::default()
                })
                .is_err()
            );
        });
    }
}
