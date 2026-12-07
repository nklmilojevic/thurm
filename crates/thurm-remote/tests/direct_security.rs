//! Black-box security tests for `thurm-remote::direct` host key, SSH config, agent socket,
//! identity file, and loopback normalization invariants.

use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use thurm_config::{Config, RemoteConfig, RemoteMode, SshAgentEnv};
use thurm_remote::direct::{
    DirectResolveError, HostKeyTrustStatus, ResolveOptions, is_loopback_host, load_identity_file,
    resolve_agent_socket_with_env, resolve_direct_target_with_options,
};

fn temp_dir(name: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = PathBuf::from(format!(
        "/tmp/thurm-remote-sec-{name}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

fn gen_key(dir: &Path, name: &str, kind: &str) -> String {
    let p = dir.join(name);
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", kind, "-N", "", "-f"])
        .arg(&p)
        .status()
        .expect("ssh-keygen");
    assert!(status.success());
    std::fs::read_to_string(p.with_extension("pub"))
        .unwrap()
        .trim()
        .to_owned()
}

#[test]
fn host_key_matrix_proxy_tokens_agent_and_identity_file_security() {
    let dir = temp_dir("matrix");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let kh_empty = dir.join("kh_empty");
    std::fs::write(&kh_empty, "").unwrap();

    let ed_pub = gen_key(&dir, "host_ed", "ed25519");
    let _ec_pub = gen_key(&dir, "host_ec", "ecdsa");
    let rsa_pub = gen_key(&dir, "host_rsa", "rsa");

    // Sign an OpenSSH host certificate for host_ec.pub using host_ed as CA.
    let cert_ok = Command::new("ssh-keygen")
        .args(["-q", "-s"])
        .arg(dir.join("host_ed"))
        .args(["-I", "cert-host", "-h", "-n", "cert.host"])
        .arg(dir.join("host_ec.pub"))
        .status()
        .unwrap()
        .success();
    assert!(cert_ok);
    let cert_pub = std::fs::read_to_string(dir.join("host_ec-cert.pub"))
        .unwrap()
        .trim()
        .to_owned();

    let kh_matrix = dir.join("kh_matrix");
    std::fs::write(
        &kh_matrix,
        format!(
            "plain.host {ed_pub}\n\
             revoked.host {ed_pub}\n\
             @revoked revoked.host {ed_pub}\n\
             cert.host {cert_pub}\n\
             ca.host @cert-authority {ed_pub}\n\
             @cert-authority caonly.host {ed_pub}\n\
             rsa.host {rsa_pub}\n"
        ),
    )
    .unwrap();

    let id_ok = dir.join("id_ok");
    std::fs::write(&id_ok, b"OPENSSH PRIVATE KEY").unwrap();
    std::fs::set_permissions(&id_ok, std::fs::Permissions::from_mode(0o600)).unwrap();

    let id_bad = dir.join("id_bad");
    std::fs::write(&id_bad, b"OPENSSH PRIVATE KEY").unwrap();
    std::fs::set_permissions(&id_bad, std::fs::Permissions::from_mode(0o644)).unwrap();

    let ssh_cfg = dir.join("ssh_config");
    std::fs::write(
        &ssh_cfg,
        format!(
            "Host unknown-host\n\
             \tHostName 10.20.30.1\n\
             \tUser alice\n\
             \tUserKnownHostsFile {}\n\
             \tGlobalKnownHostsFile none\n\
             \n\
             Host revoked-host\n\
             \tHostName revoked.host\n\
             \tUser alice\n\
             \tUserKnownHostsFile {}\n\
             \tGlobalKnownHostsFile none\n\
             \n\
             Host cert-host\n\
             \tHostName cert.host\n\
             \tUser alice\n\
             \tUserKnownHostsFile {}\n\
             \tGlobalKnownHostsFile none\n\
             \n\
             Host ca-host\n\
             \tHostName caonly.host\n\
             \tUser alice\n\
             \tUserKnownHostsFile {}\n\
             \tGlobalKnownHostsFile none\n\
             \n\
             Host jump-host\n\
             \tHostName 10.20.30.2\n\
             \tUser alice\n\
             \tProxyJump bastion\n\
             \n\
             Host cmd-host\n\
             \tHostName 10.20.30.3\n\
             \tUser alice\n\
             \tProxyCommand nc %h %p\n\
             \n\
             Host pct-id\n\
             \tHostName 10.20.30.4\n\
             \tUser alice\n\
             \tIdentityFile ~/.ssh/%%r_ed25519\n\
             \n\
             Host pct-kh\n\
             \tHostName 10.20.30.5\n\
             \tUser alice\n\
             \tUserKnownHostsFile ~/.ssh/kh_%%h\n",
            kh_empty.display(),
            kh_matrix.display(),
            kh_matrix.display(),
            kh_matrix.display(),
        ),
    )
    .unwrap();

    let opts = ResolveOptions {
        ssh_program: PathBuf::from("ssh"),
        ssh_keygen_program: PathBuf::from("ssh-keygen"),
        ssh_config: Some(ssh_cfg),
        home: Some(dir.clone()),
        agent_env: SshAgentEnv {
            home: Some(dir.clone()),
            xdg_runtime_dir: None,
            ssh_auth_sock: None,
        },
    };
    let cfg = Config::default();

    let mk_remote = |host: &str, host_keys: Vec<String>| RemoteConfig {
        name: "test".into(),
        host: host.into(),
        mode: RemoteMode::Direct,
        forward_links: false,
        host_keys,
        ..Default::default()
    };

    // 1. Empty host_keys + empty known_hosts -> Unknown.
    let res_unknown =
        resolve_direct_target_with_options(&cfg, &mk_remote("unknown-host", vec![]), &opts)
            .unwrap();
    assert_eq!(res_unknown.known_hosts_status, HostKeyTrustStatus::Unknown);
    assert!(res_unknown.host_keys.is_empty());

    // 2. @revoked -> Revoked (even though a valid entry also exists on revoked.host).
    let res_revoked =
        resolve_direct_target_with_options(&cfg, &mk_remote("revoked-host", vec![]), &opts)
            .unwrap();
    assert_eq!(res_revoked.known_hosts_status, HostKeyTrustStatus::Revoked);

    // 3. OpenSSH host cert & @cert-authority -> UnsupportedAlgorithmOnly.
    let res_cert =
        resolve_direct_target_with_options(&cfg, &mk_remote("cert-host", vec![]), &opts).unwrap();
    assert_eq!(
        res_cert.known_hosts_status,
        HostKeyTrustStatus::UnsupportedAlgorithmOnly
    );
    let res_ca =
        resolve_direct_target_with_options(&cfg, &mk_remote("ca-host", vec![]), &opts).unwrap();
    assert_eq!(
        res_ca.known_hosts_status,
        HostKeyTrustStatus::UnsupportedAlgorithmOnly
    );

    // 4. Pinned host_keys overrides known_hosts (even when known_hosts has @revoked or other keys).
    let pin = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU".to_owned();
    let res_pinned = resolve_direct_target_with_options(
        &cfg,
        &mk_remote("revoked-host", vec![pin.clone()]),
        &opts,
    )
    .unwrap();
    assert_eq!(
        res_pinned.known_hosts_status,
        HostKeyTrustStatus::Pinned(vec![pin.clone()])
    );
    assert_eq!(res_pinned.host_keys, vec![pin]);

    // 5. ProxyJump & ProxyCommand fail closed with UnsupportedProxyConfig.
    assert!(matches!(
        resolve_direct_target_with_options(&cfg, &mk_remote("jump-host", vec![]), &opts),
        Err(DirectResolveError::UnsupportedProxyConfig(_))
    ));
    assert!(matches!(
        resolve_direct_target_with_options(&cfg, &mk_remote("cmd-host", vec![]), &opts),
        Err(DirectResolveError::UnsupportedProxyConfig(_))
    ));

    // 6. Unexpanded % tokens in IdentityFile / UserKnownHostsFile fail closed.
    assert!(resolve_direct_target_with_options(&cfg, &mk_remote("pct-id", vec![]), &opts).is_err());
    assert!(resolve_direct_target_with_options(&cfg, &mk_remote("pct-kh", vec![]), &opts).is_err());

    // 7. Permissive 0o644 identity_file rejected; 0o600 accepted.
    assert!(load_identity_file(&id_ok).is_ok());
    assert!(matches!(
        load_identity_file(&id_bad),
        Err(DirectResolveError::UnsafeIdentityFile(_))
    ));

    // 8. Agent socket: 0o666 under 0o777 rejected (UnsafeAgentSocket); 0o666 under 0o700 accepted.
    let open_dir = dir.join("world");
    std::fs::create_dir_all(&open_dir).unwrap();
    std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    let bad_sock = open_dir.join("agent.sock");
    let _l_bad = UnixListener::bind(&bad_sock).unwrap();
    std::fs::set_permissions(&bad_sock, std::fs::Permissions::from_mode(0o666)).unwrap();

    let priv_dir = dir.join("priv");
    std::fs::create_dir_all(&priv_dir).unwrap();
    std::fs::set_permissions(&priv_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let launchd_sock = priv_dir.join("agent.sock");
    let _l_ok = UnixListener::bind(&launchd_sock).unwrap();
    std::fs::set_permissions(&launchd_sock, std::fs::Permissions::from_mode(0o666)).unwrap();

    let env_unset = SshAgentEnv {
        home: Some(dir.clone()),
        xdg_runtime_dir: None,
        ssh_auth_sock: None,
    };
    assert!(matches!(
        resolve_agent_socket_with_env(&cfg, Some(&bad_sock), &env_unset),
        Err(DirectResolveError::UnsafeAgentSocket(_))
    ));
    assert_eq!(
        resolve_agent_socket_with_env(&cfg, Some(&launchd_sock), &env_unset).unwrap(),
        Some(launchd_sock)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn loopback_normalization_covers_v4_v6_mapped_and_localhost_domains() {
    let dir = temp_dir("loopback");
    let ssh_cfg = dir.join("ssh_config");
    std::fs::write(&ssh_cfg, "UserKnownHostsFile none\nGlobalKnownHostsFile none\n").unwrap();
    let opts = ResolveOptions {
        ssh_program: PathBuf::from("ssh"),
        ssh_keygen_program: PathBuf::from("ssh-keygen"),
        ssh_config: Some(ssh_cfg),
        home: Some(dir.clone()),
        agent_env: SshAgentEnv {
            home: Some(dir.clone()),
            xdg_runtime_dir: None,
            ssh_auth_sock: None,
        },
    };
    let cfg = Config::default();

    for raw in [
        "me@127.0.0.1",
        "me@127.0.0.42",
        "me@[::1]:2222",
        "me@[::ffff:127.0.0.1]:2222",
        "me@localhost",
        "me@foo.localhost",
    ] {
        let remote = RemoteConfig {
            name: "lb".into(),
            host: raw.into(),
            mode: RemoteMode::Direct,
            forward_links: false,
            ..Default::default()
        };
        let resolved = resolve_direct_target_with_options(&cfg, &remote, &opts)
            .unwrap_or_else(|e| panic!("failed for {raw}: {e}"));
        assert!(
            resolved.is_loopback && is_loopback_host(&resolved.host),
            "expected is_loopback for {raw} -> {}",
            resolved.host
        );
        assert!(
            !resolved.is_tailscale && !resolved.allow_tailscale_ssh,
            "loopback must never be treated as tailscale for {raw}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn identity_file_and_known_hosts_reject_intermediate_symlinks() {
    let dir = temp_dir("ancestor-sym");
    let real_dir = dir.join("real");
    std::fs::create_dir_all(&real_dir).unwrap();
    std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let key = real_dir.join("id_ed25519");
    std::fs::write(&key, b"PRIVATE KEY DATA").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();

    let kh = real_dir.join("known_hosts");
    std::fs::write(&kh, "").unwrap();

    let sym_dir = dir.join("sym_dir");
    std::os::unix::fs::symlink(&real_dir, &sym_dir).unwrap();

    let res_id = load_identity_file(&sym_dir.join("id_ed25519"));
    assert!(
        matches!(res_id, Err(DirectResolveError::UnsafeIdentityFile(_))),
        "expected UnsafeIdentityFile for intermediate dir symlink, got {res_id:?}"
    );

    let res_kh = thurm_remote::direct::lookup_known_hosts(
        &[sym_dir.join("known_hosts")],
        &["example.com".into()],
        Path::new("ssh-keygen"),
    );
    assert!(
        res_kh.is_err(),
        "expected intermediate dir symlink rejection for known_hosts, got {res_kh:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
