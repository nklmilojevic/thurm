//! `thurm wireguard` (alias `wg`): manage userspace WireGuard tunnel profiles (`[wireguard.<name>]`).

use std::process::ExitCode;

use clap::Subcommand;
use thurm_config::{
    Config, WireGuardConfig, WG_DEFAULT_KEEPALIVE_SECS, WG_DEFAULT_MTU, WG_REDACTED_SENTINEL,
};

type R = Result<ExitCode, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub enum WireguardCmd {
    /// List configured WireGuard tunnel profiles (secrets are never shown).
    #[command(alias = "ls")]
    List,
    /// Show one WireGuard profile's configuration with secrets redacted.
    Show { name: String },
    /// Import a `wg-quick` `.conf` file (or `-` for stdin) into `[wireguard.<name>]`.
    Import {
        name: String,
        /// Path to a `wg-quick` `.conf` file, or `-` to read from stdin.
        path: String,
        /// Reference the `.conf` file on disk (`config_file`) instead of copying it into
        /// `settings.toml` (requires `0600`/`0400` permissions; cannot be used with `-`).
        #[arg(long)]
        link: bool,
    },
    /// Remove `[wireguard.<name>]`. Refuses if any `[[remote]]` references it unless `--force`.
    #[command(alias = "rm")]
    Remove {
        name: String,
        /// Detach the profile from referencing `[[remote]]` hosts before removing it.
        #[arg(long)]
        force: bool,
    },
}

pub fn run(action: WireguardCmd, json: bool) -> R {
    match action {
        WireguardCmd::List => list(json),
        WireguardCmd::Show { name } => show(&name, json),
        WireguardCmd::Import { name, path, link } => import(&name, &path, link, json),
        WireguardCmd::Remove { name, force } => remove(&name, force, json),
    }
}

fn split_addresses(wg: &WireGuardConfig) -> Vec<String> {
    wg.address
        .as_deref()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn referencing_remotes(cfg: &Config, name: &str) -> Vec<String> {
    cfg.remote
        .iter()
        .filter(|r| r.wireguard.as_deref() == Some(name))
        .map(|r| r.name.clone())
        .collect()
}

fn list_json_value(name: &str, wg: &WireGuardConfig, remotes: &[String]) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "endpoint": wg.endpoint,
        "addresses": split_addresses(wg),
        "allowed_ips": wg.allowed_ips,
        "mtu": wg.mtu,
        "keepalive_secs": wg.persistent_keepalive_secs,
        "config_file": wg.config_file,
        "has_private_key": wg.private_key.is_some() || wg.private_key_file.is_some(),
        "has_preshared_key": wg.preshared_key.is_some() || wg.preshared_key_file.is_some(),
        "remotes": remotes,
    })
}

fn show_json_value(name: &str, wg: &WireGuardConfig, remotes: &[String]) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "endpoint": wg.endpoint,
        "server_public_key": wg.server_public_key,
        "private_key": wg.private_key.as_ref().map(|_| WG_REDACTED_SENTINEL),
        "private_key_file": wg.private_key_file,
        "has_private_key": wg.private_key.is_some() || wg.private_key_file.is_some(),
        "preshared_key": wg.preshared_key.as_ref().map(|_| WG_REDACTED_SENTINEL),
        "preshared_key_file": wg.preshared_key_file,
        "has_preshared_key": wg.preshared_key.is_some() || wg.preshared_key_file.is_some(),
        "address": wg.address,
        "addresses": split_addresses(wg),
        "allowed_ips": wg.allowed_ips,
        "mtu": wg.mtu,
        "keepalive_secs": wg.persistent_keepalive_secs,
        "config_file": wg.config_file,
        "remotes": remotes,
    })
}

fn format_list_table(cfg: &Config) -> String {
    if cfg.wireguard.is_empty() {
        return "no wireguard profiles (import one with `thurm wireguard import <name> <path.conf>`)\n"
            .to_owned();
    }
    struct Row {
        name: String,
        endpoint: String,
        addresses: String,
        allowed_ips: String,
        mtu: String,
        keepalive: String,
        remotes: String,
    }
    let rows: Vec<Row> = cfg
        .wireguard
        .iter()
        .map(|(name, wg)| {
            let endpoint = wg
                .endpoint
                .as_deref()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if wg.config_file.is_some() {
                        "(config_file)".into()
                    } else {
                        "-".into()
                    }
                });
            let addrs = split_addresses(wg);
            let addresses = if addrs.is_empty() {
                "-".into()
            } else {
                addrs.join(", ")
            };
            let allowed_ips = wg
                .allowed_ips
                .as_ref()
                .map(|ips| ips.join(", "))
                .unwrap_or_else(|| {
                    if wg.config_file.is_some() {
                        "-".into()
                    } else {
                        "0.0.0.0/0, ::/0".into()
                    }
                });
            let mtu = wg.mtu.map(|m| m.to_string()).unwrap_or_else(|| {
                if wg.config_file.is_some() {
                    "-".into()
                } else {
                    format!("{WG_DEFAULT_MTU}*")
                }
            });
            let keepalive = match wg.persistent_keepalive_secs {
                Some(0) => "off".into(),
                Some(s) => format!("{s}s"),
                None if wg.config_file.is_some() => "-".into(),
                None => format!("{WG_DEFAULT_KEEPALIVE_SECS}s*"),
            };
            let rem = referencing_remotes(cfg, name);
            let remotes = if rem.is_empty() {
                "-".into()
            } else {
                rem.join(", ")
            };
            Row {
                name: name.clone(),
                endpoint,
                addresses,
                allowed_ips,
                mtu,
                keepalive,
                remotes,
            }
        })
        .collect();

    let w_name = rows.iter().map(|r| r.name.len()).max().unwrap_or(0).max(4);
    let w_ep = rows
        .iter()
        .map(|r| r.endpoint.len())
        .max()
        .unwrap_or(0)
        .max(8);
    let w_addr = rows
        .iter()
        .map(|r| r.addresses.len())
        .max()
        .unwrap_or(0)
        .max(9);
    let w_ips = rows
        .iter()
        .map(|r| r.allowed_ips.len())
        .max()
        .unwrap_or(0)
        .max(11);
    let w_mtu = rows.iter().map(|r| r.mtu.len()).max().unwrap_or(0).max(3);
    let w_ka = rows
        .iter()
        .map(|r| r.keepalive.len())
        .max()
        .unwrap_or(0)
        .max(9);

    let mut out = format!(
        "{:<w_name$}  {:<w_ep$}  {:<w_addr$}  {:<w_ips$}  {:<w_mtu$}  {:<w_ka$}  REMOTES\n",
        "NAME", "ENDPOINT", "ADDRESSES", "ALLOWED_IPS", "MTU", "KEEPALIVE"
    );
    for r in rows {
        out.push_str(&format!(
            "{:<w_name$}  {:<w_ep$}  {:<w_addr$}  {:<w_ips$}  {:<w_mtu$}  {:<w_ka$}  {}\n",
            r.name, r.endpoint, r.addresses, r.allowed_ips, r.mtu, r.keepalive, r.remotes
        ));
    }
    out
}

fn format_show_text(name: &str, wg: &WireGuardConfig, remotes: &[String]) -> String {
    let mut out = String::new();
    out.push_str(&format!("profile:           {name}\n"));
    if let Some(cf) = &wg.config_file {
        out.push_str(&format!("config_file:       {cf}\n"));
    }
    out.push_str(&format!(
        "endpoint:          {}\n",
        wg.endpoint.as_deref().unwrap_or("-")
    ));
    out.push_str(&format!(
        "server_public_key: {}\n",
        wg.server_public_key.as_deref().unwrap_or("-")
    ));
    let priv_desc = if wg.private_key.is_some() {
        WG_REDACTED_SENTINEL.to_owned()
    } else if let Some(path) = &wg.private_key_file {
        format!("file: {path}")
    } else if wg.config_file.is_some() {
        "(from config_file)".to_owned()
    } else {
        "(none)".to_owned()
    };
    out.push_str(&format!("private_key:       {priv_desc}\n"));
    let has_psk = wg.preshared_key.is_some() || wg.preshared_key_file.is_some();
    let psk_desc = if wg.preshared_key.is_some() {
        WG_REDACTED_SENTINEL.to_owned()
    } else if let Some(path) = &wg.preshared_key_file {
        format!("file: {path}")
    } else {
        "(none)".to_owned()
    };
    out.push_str(&format!("preshared_key:     {psk_desc}\n"));
    out.push_str(&format!("has_preshared_key: {has_psk}\n"));
    out.push_str(&format!(
        "address:           {}\n",
        wg.address.as_deref().unwrap_or("-")
    ));
    let allowed = wg
        .allowed_ips
        .as_ref()
        .map(|ips| ips.join(", "))
        .unwrap_or_else(|| {
            if wg.config_file.is_some() {
                "(from config_file)".to_owned()
            } else {
                "0.0.0.0/0, ::/0 (default)".to_owned()
            }
        });
    out.push_str(&format!("allowed_ips:       {allowed}\n"));
    let mtu = wg.mtu.map(|m| m.to_string()).unwrap_or_else(|| {
        if wg.config_file.is_some() {
            "(from config_file)".to_owned()
        } else {
            format!("{WG_DEFAULT_MTU} (default)")
        }
    });
    out.push_str(&format!("mtu:               {mtu}\n"));
    let keepalive = match wg.persistent_keepalive_secs {
        Some(0) => "off (0s)".to_owned(),
        Some(s) => format!("{s}s"),
        None if wg.config_file.is_some() => "(from config_file)".to_owned(),
        None => format!("{WG_DEFAULT_KEEPALIVE_SECS}s (default)"),
    };
    out.push_str(&format!("keepalive:         {keepalive}\n"));
    out.push_str(&format!(
        "remotes:           {}\n",
        if remotes.is_empty() {
            "(none)".to_owned()
        } else {
            remotes.join(", ")
        }
    ));
    out
}

pub fn list(json: bool) -> R {
    let cfg = Config::load()?;
    if json {
        let items: Vec<_> = cfg
            .wireguard
            .iter()
            .map(|(name, wg)| {
                let remotes = referencing_remotes(&cfg, name);
                list_json_value(name, wg, &remotes)
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items)?);
        return Ok(ExitCode::SUCCESS);
    }
    print!("{}", format_list_table(&cfg));
    Ok(ExitCode::SUCCESS)
}

pub fn show(name: &str, json: bool) -> R {
    thurm_config::validate_wireguard_name(name)?;
    let cfg = Config::load()?;
    let wg = cfg
        .wireguard(name)
        .ok_or_else(|| super::remote::unknown_wireguard_error(&cfg, name))?;
    let remotes = referencing_remotes(&cfg, name);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&show_json_value(name, wg, &remotes))?
        );
    } else {
        print!("{}", format_show_text(name, wg, &remotes));
    }
    Ok(ExitCode::SUCCESS)
}

pub fn import(name: &str, path: &str, link: bool, json: bool) -> R {
    thurm_config::validate_wireguard_name(name)?;
    let config_path = thurm_config::config_path();
    if path == "-" {
        if link {
            return Err("cannot use --link when reading from stdin ('-')".into());
        }
        thurm_remote::wireguard::import_wg_quick_conf_reader(
            &config_path,
            name,
            std::io::stdin().lock(),
        )?;
    } else {
        thurm_remote::wireguard::import_wg_quick_conf_file(&config_path, name, path, link)?;
    }
    let reloaded = super::remote::reload_app();
    if json {
        let cfg = Config::load()?;
        let wg = cfg.wireguard(name);
        let remotes = referencing_remotes(&cfg, name);
        let mut val = wg
            .map(|w| show_json_value(name, w, &remotes))
            .unwrap_or_else(|| serde_json::json!({"name": name}));
        if let Some(obj) = val.as_object_mut() {
            obj.insert("reloaded".into(), serde_json::json!(reloaded));
        }
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        println!(
            "Imported WireGuard profile {name}{} ({}).",
            if link { " (linked)" } else { "" },
            if reloaded {
                "daemon reloaded"
            } else {
                "saved to settings.toml"
            }
        );
    }
    Ok(ExitCode::SUCCESS)
}

pub fn remove(name: &str, force: bool, json: bool) -> R {
    thurm_config::validate_wireguard_name(name)?;
    let config_path = thurm_config::config_path();
    let detached = if force {
        thurm_config::remove_wireguard_profile_force(&config_path, name)?
    } else {
        if let Err(e) = thurm_config::remove_wireguard_profile(&config_path, name) {
            if e.contains("still used by remote host") || e.contains("still referenced in config.toml")
            {
                return Err(format!("{e} (pass --force to detach and remove)").into());
            }
            return Err(e.into());
        }
        Vec::new()
    };
    let reloaded = super::remote::reload_app();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "name": name,
                "removed": true,
                "detached_remotes": detached,
                "reloaded": reloaded,
            }))?
        );
    } else if detached.is_empty() {
        println!("Removed WireGuard profile {name}.");
    } else {
        println!(
            "Detached {} and removed WireGuard profile {name}.",
            detached.join(", ")
        );
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::ffi::OsString;
    use std::sync::Mutex;

    pub static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct ConfigDirGuard(Option<OsString>);
    impl Drop for ConfigDirGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.0 {
                    Some(prev) => std::env::set_var("THURM_CONFIG_DIR", prev),
                    None => std::env::remove_var("THURM_CONFIG_DIR"),
                }
            }
        }
    }

    pub fn with_temp_config_dir<T>(name: &str, f: impl FnOnce(&std::path::Path) -> T) -> T {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("thurm-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = ConfigDirGuard(std::env::var_os("THURM_CONFIG_DIR"));
        unsafe {
            std::env::set_var("THURM_CONFIG_DIR", &dir);
        }
        let res = f(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_support::with_temp_config_dir;

    const TEST_PRIV_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const TEST_PUB_KEY: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=";
    const TEST_PSK: &str = "CAkKCwwNDg8QERITFBUWFxgZGhscHR4fICEiIyQlJic=";

    fn sample_conf() -> String {
        format!(
            "[Interface]\nPrivateKey = {TEST_PRIV_KEY}\nAddress = 10.66.66.2/24, fd00::2/64\nMTU = 1380\n\n\
             [Peer]\nPublicKey = {TEST_PUB_KEY}\nPresharedKey = {TEST_PSK}\n\
             Endpoint = vpn.example.com:51820\nAllowedIPs = 10.66.66.0/24, 192.168.1.0/24\n\
             PersistentKeepalive = 20\n"
        )
    }

    #[test]
    fn list_and_show_never_leak_private_or_preshared_keys() {
        let cfg = Config::parse(&format!(
            "[wireguard.home]\n\
             endpoint = \"vpn.example.com:51820\"\n\
             server_public_key = \"{TEST_PUB_KEY}\"\n\
             private_key = \"{TEST_PRIV_KEY}\"\n\
             preshared_key = \"{TEST_PSK}\"\n\
             address = \"10.66.66.2/24\"\n\
             mtu = 1380\n\
             persistent_keepalive_secs = 20\n\
             allowed_ips = [\"10.66.66.0/24\"]\n\n\
             [[remote]]\n\
             name = \"homelab\"\n\
             host = \"me@10.66.66.10\"\n\
             wireguard = \"home\"\n"
        ))
        .unwrap();

        let table = format_list_table(&cfg);
        assert!(table.contains("home"), "{table}");
        assert!(table.contains("vpn.example.com:51820"), "{table}");
        assert!(table.contains("10.66.66.2/24"), "{table}");
        assert!(table.contains("10.66.66.0/24"), "{table}");
        assert!(table.contains("1380"), "{table}");
        assert!(table.contains("20s"), "{table}");
        assert!(table.contains("homelab"), "{table}");
        assert!(
            !table.contains(TEST_PRIV_KEY),
            "leaked private key: {table}"
        );
        assert!(!table.contains(TEST_PSK), "leaked preshared key: {table}");

        let wg = cfg.wireguard("home").unwrap();
        let remotes = referencing_remotes(&cfg, "home");

        let list_json =
            serde_json::to_string_pretty(&list_json_value("home", wg, &remotes)).unwrap();
        assert!(
            !list_json.contains(TEST_PRIV_KEY),
            "leaked private key in list JSON: {list_json}"
        );
        assert!(
            !list_json.contains(TEST_PSK),
            "leaked preshared key in list JSON: {list_json}"
        );
        assert!(
            !list_json.contains("\"private_key\""),
            "list JSON must not expose private_key field: {list_json}"
        );
        assert!(
            !list_json.contains("\"preshared_key\""),
            "list JSON must not expose preshared_key field: {list_json}"
        );
        let lv: serde_json::Value = serde_json::from_str(&list_json).unwrap();
        assert_eq!(lv["has_private_key"], true);
        assert_eq!(lv["has_preshared_key"], true);
        assert_eq!(lv["remotes"], serde_json::json!(["homelab"]));

        let show_text = format_show_text("home", wg, &remotes);
        assert!(show_text.contains(WG_REDACTED_SENTINEL), "{show_text}");
        assert!(show_text.contains("has_preshared_key: true"), "{show_text}");
        assert!(
            !show_text.contains(TEST_PRIV_KEY),
            "leaked private key: {show_text}"
        );
        assert!(
            !show_text.contains(TEST_PSK),
            "leaked preshared key: {show_text}"
        );

        let show_json =
            serde_json::to_string_pretty(&show_json_value("home", wg, &remotes)).unwrap();
        assert!(
            !show_json.contains(TEST_PRIV_KEY),
            "leaked private key in show JSON: {show_json}"
        );
        assert!(
            !show_json.contains(TEST_PSK),
            "leaked preshared key in show JSON: {show_json}"
        );
        let sv: serde_json::Value = serde_json::from_str(&show_json).unwrap();
        assert_eq!(sv["private_key"], WG_REDACTED_SENTINEL);
        assert_eq!(sv["preshared_key"], WG_REDACTED_SENTINEL);
        assert_eq!(sv["has_private_key"], true);
        assert_eq!(sv["has_preshared_key"], true);
        assert_eq!(sv["remotes"], serde_json::json!(["homelab"]));
    }

    #[test]
    fn import_show_and_remove_with_force_guard() {
        use std::os::unix::fs::PermissionsExt;

        with_temp_config_dir("lifecycle", |dir| {
            let cfg_file = dir.join("config.toml");
            std::fs::write(&cfg_file, "").unwrap();

            // Import from a file with safe permissions.
            let conf_path = dir.join("office.conf");
            std::fs::write(&conf_path, sample_conf()).unwrap();
            std::fs::set_permissions(&conf_path, std::fs::Permissions::from_mode(0o600)).unwrap();

            let _ = import("office", conf_path.to_str().unwrap(), false, false).unwrap();

            // Symlink import (without --link) must be rejected.
            let sym_path = dir.join("link.conf");
            std::os::unix::fs::symlink(&conf_path, &sym_path).unwrap();
            let err = import("office2", sym_path.to_str().unwrap(), false, false).unwrap_err();
            assert!(err.to_string().contains("symlink"), "{err}");

            // Reading stdin with --link must be rejected.
            let err = import("office2", "-", true, false).unwrap_err();
            assert!(err.to_string().contains("--link"), "{err}");

            // Bind a remote host to `office`.
            let remote = thurm_config::RemoteConfig {
                name: "buildbox".into(),
                host: "me@10.66.66.5".into(),
                socket: None,
                enabled: true,
                clipboard_read: thurm_config::ClipboardRead::Ask,
                tailnet: None,
                forward_links: true,
                daemon_id: None,
                icon: None,
                wireguard: Some("office".into()),
            };
            thurm_config::edit_remotes(|t| thurm_config::with_remote_added(t, &remote)).unwrap();

            // Remove without --force must fail and list the referencing remote.
            let err = remove("office", false, false).unwrap_err().to_string();
            assert!(err.contains("buildbox"), "{err}");
            assert!(Config::load().unwrap().wireguard("office").is_some());

            // Remove with --force detaches `buildbox` and removes `office`.
            let _ = remove("office", true, false).unwrap();
            let after = Config::load().unwrap();
            assert!(after.wireguard("office").is_none());
            assert_eq!(after.remote("buildbox").unwrap().wireguard, None);

            // Removing nonexistent profile errors cleanly.
            let err = remove("office", false, false).unwrap_err().to_string();
            assert!(err.contains("no wireguard profile"), "{err}");
        });
    }

    #[test]
    fn remove_force_detaches_writable_config_when_settings_holds_other_profile() {
        use std::os::unix::fs::PermissionsExt;

        with_temp_config_dir("force-writable-base", |dir| {
            let cfg_file = dir.join("config.toml");
            std::fs::write(
                &cfg_file,
                format!(
                    "[wireguard.home]\n\
                     endpoint = \"vpn.example.com:51820\"\n\
                     server_public_key = \"{TEST_PUB_KEY}\"\n\
                     private_key = \"{TEST_PRIV_KEY}\"\n\
                     address = \"10.66.66.2/24\"\n\n\
                     [[remote]]\n\
                     name = \"box\"\n\
                     host = \"me@10.0.0.1\"\n\
                     wireguard = \"home\"\n"
                ),
            )
            .unwrap();

            let office_conf = dir.join("office.conf");
            std::fs::write(&office_conf, sample_conf()).unwrap();
            std::fs::set_permissions(&office_conf, std::fs::Permissions::from_mode(0o600)).unwrap();
            let _ = import("office", office_conf.to_str().unwrap(), false, false).unwrap();

            let _ = remove("home", true, false).unwrap();

            let cfg = Config::load().unwrap();
            assert!(cfg.wireguard("home").is_none());
            assert!(cfg.wireguard("office").is_some());
            assert_eq!(cfg.remote("box").unwrap().wireguard, None);

            let standalone = Config::parse(&std::fs::read_to_string(&cfg_file).unwrap()).unwrap();
            assert!(standalone.wireguard("home").is_none());
            assert_eq!(standalone.remote("box").unwrap().wireguard, None);
        });
    }

    #[test]
    fn remove_force_readonly_base_with_overlay_override_resets_override_only() {
        use std::os::unix::fs::PermissionsExt;

        with_temp_config_dir("force-ro-override", |dir| {
            let cfg_file = dir.join("config.toml");
            std::fs::write(
                &cfg_file,
                format!(
                    "[wireguard.home]\n\
                     endpoint = \"vpn.example.com:51820\"\n\
                     server_public_key = \"{TEST_PUB_KEY}\"\n\
                     private_key = \"{TEST_PRIV_KEY}\"\n\
                     address = \"10.66.66.2/24\"\n\n\
                     [[remote]]\n\
                     name = \"box\"\n\
                     host = \"me@10.0.0.1\"\n\
                     wireguard = \"home\"\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&cfg_file, std::fs::Permissions::from_mode(0o444)).unwrap();

            let override_conf = dir.join("override.conf");
            std::fs::write(&override_conf, sample_conf()).unwrap();
            std::fs::set_permissions(&override_conf, std::fs::Permissions::from_mode(0o600))
                .unwrap();
            let _ = import("home", override_conf.to_str().unwrap(), false, false).unwrap();

            // `remove --force` resets only the settings.toml override and keeps config.toml intact.
            let _ = remove("home", true, false).unwrap();
            let cfg = Config::load().unwrap();
            assert_eq!(
                cfg.wireguard("home").unwrap().endpoint.as_deref(),
                Some("vpn.example.com:51820")
            );
            assert_eq!(cfg.remote("box").unwrap().wireguard.as_deref(), Some("home"));

            // A second `remove --force` fails closed with the read-only config.toml error.
            let err = remove("home", true, false).unwrap_err().to_string();
            assert!(err.contains("read-only config.toml"), "{err}");

            std::fs::set_permissions(&cfg_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        });
    }

    #[test]
    fn import_show_remove_reject_invalid_and_traversal_profile_names() {
        with_temp_config_dir("invalid-names", |dir| {
            let conf_path = dir.join("valid.conf");
            std::fs::write(&conf_path, sample_conf()).unwrap();
            let long_name = "a".repeat(33);
            for bad in ["../evil", "a/b", "", long_name.as_str()] {
                assert!(
                    import(bad, conf_path.to_str().unwrap(), false, false).is_err(),
                    "import accepted invalid profile name {bad:?}"
                );
                assert!(
                    show(bad, false).is_err(),
                    "show accepted invalid profile name {bad:?}"
                );
                assert!(
                    remove(bad, false, false).is_err(),
                    "remove accepted invalid profile name {bad:?}"
                );
            }
        });
    }
}
