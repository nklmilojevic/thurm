use std::path::{Path, PathBuf};

use crate::Config;
use crate::edit::{check_edit, replace_file, with_setting};
use crate::notifications::legacy_states_off;
use crate::paths::config_path;

/// Commented default config written on first launch.
pub const DEFAULT_CONFIG_TOML: &str = include_str!("default_config.toml");

/// Settings every existing config gets once, in order, when a Thurm that has them first runs:
/// a feature that is on by default but sits turned off in config files written before it was.
/// Append only; the file records how many it has had in `config_version`, which the default
/// config sets to their number.
const MIGRATIONS: &[(&str, &str)] = &[
    ("window.pane_headers", "\"always\""),
    ("window.auto_balance", "true"),
    ("window.material", "\"theme\""),
    (
        "notifications.working",
        "{ tab_indicator = true, notify = false, badge = false, sound = \"none\" }",
    ),
    (
        "notifications.waiting",
        "{ tab_indicator = true, notify = true, badge = true, sound = \"default\" }",
    ),
    (
        "notifications.blocked",
        "{ tab_indicator = true, notify = true, badge = true, sound = \"default\" }",
    ),
    (
        "notifications.finished",
        "{ tab_indicator = true, notify = true, badge = true, sound = \"default\" }",
    ),
    (
        "notifications.failed",
        "{ tab_indicator = true, notify = true, badge = true, sound = \"default\" }",
    ),
    (
        "notifications.idle",
        "{ tab_indicator = true, notify = false, badge = false, sound = \"none\" }",
    ),
];

/// Returns `text` with the migrations it has not had applied, and `config_version` raised to
/// match (inserted before the first table when missing); `None` when it is current.
fn migrate(text: &str) -> Result<Option<String>, String> {
    let from = Config::parse(text)?.config_version;
    if from >= MIGRATIONS.len() {
        return Ok(None);
    }
    // A row written for a state its legacy switch turns off starts off. The switches stay: rows
    // the file already has (or lacks) are left alone, and parsing lets a row beat its switch.
    let off = legacy_states_off(text);
    let out = MIGRATIONS
        .iter()
        .skip(from)
        .try_fold(text.to_owned(), |t, (key, value)| {
            let state = key.strip_prefix("notifications.");
            let value = match state {
                Some(s) if off.contains(&s) => value.replace("notify = true", "notify = false"),
                _ => value.to_string(),
            };
            with_setting(&t, key, &value)
        })?;
    let mut doc: toml_edit::DocumentMut = out.parse().map_err(|e| format!("{e}"))?;
    let version = toml_edit::value(MIGRATIONS.len() as i64);
    match doc.get_mut("config_version") {
        Some(item) => *item = version,
        None => {
            // Top-level keys print first: the file's opening comment, kept by the first table,
            // moves up above it.
            let mut opening = String::new();
            if let Some(t) = doc.iter_mut().find_map(|(_, item)| item.as_table_mut()) {
                let decor = t.decor_mut();
                opening = decor
                    .prefix()
                    .and_then(|p| p.as_str())
                    .unwrap_or("")
                    .to_owned();
                decor.set_prefix("\n");
            }
            doc.insert("config_version", version);
            if let Some((mut key, _)) = doc.get_key_value_mut("config_version") {
                key.leaf_decor_mut().set_prefix(opening);
            }
        }
    }
    let out = doc.to_string();
    check_edit(text, &out)?;
    Ok(Some(out))
}

/// Write the default config if none exists, else apply the [`MIGRATIONS`] it has not had yet.
/// Returns the path.
pub fn ensure_default_config() -> std::io::Result<PathBuf> {
    let path = config_path();
    if !path.exists() {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, DEFAULT_CONFIG_TOML)?;
    } else {
        migrate_config(&path);
    }
    Ok(path)
}

/// Applies the migrations `path` has not had. The version is in the file itself, so the
/// change and its record land in one atomic write. A config Thurm can't parse, or one that
/// is read-only (the user's, or a link into the Nix store), is left alone and tried again
/// on the next launch.
pub(crate) fn migrate_config(path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(Some(out)) = migrate(&text) else {
        return;
    };
    if std::fs::metadata(path).is_ok_and(|m| !m.permissions().readonly()) {
        let _ = replace_file(path, out.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NoticeState, PaneHeadersMode};

    const OLD_CONFIG: &str = "# Mine.\n\n[window]\n# Headers.\npane_headers = false # off\n";

    #[test]
    fn migrations_turn_features_on_once() {
        let out = migrate(OLD_CONFIG).unwrap().unwrap();
        let cfg = Config::parse(&out).unwrap();
        assert_eq!(cfg.window.pane_headers, PaneHeadersMode::Always);
        assert_eq!(cfg.config_version, MIGRATIONS.len());
        assert!(out.starts_with("# Mine.\n"), "{out}");
        assert!(out.contains("# Headers.") && out.contains("# off"));

        // Turned off again after the migration: the user's choice stays.
        let off = with_setting(&out, "window.pane_headers", "false").unwrap();
        assert_eq!(migrate(&off).unwrap(), None);
    }

    #[test]
    fn auto_balance_comes_on_for_files_from_before_it() {
        let v1 = "config_version = 1\n\n[window]\npane_headers = true\n";
        let out = migrate(v1).unwrap().unwrap();
        assert!(Config::parse(&out).unwrap().window.auto_balance);
        let off = with_setting(&out, "window.auto_balance", "false").unwrap();
        assert_eq!(migrate(&off).unwrap(), None);
        assert!(!Config::parse(&off).unwrap().window.auto_balance);
    }

    #[test]
    fn read_only_configs_are_left_for_later() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("thurm-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, OLD_CONFIG).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        migrate_config(&path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), OLD_CONFIG);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        migrate_config(&path);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(Config::parse(&text).unwrap().window.pane_headers, PaneHeadersMode::Always);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migrations_apply_to_the_default_config() {
        // A new config is current, and every migration matches the shipped default.
        assert_eq!(
            Config::parse_strict(DEFAULT_CONFIG_TOML)
                .unwrap()
                .config_version,
            MIGRATIONS.len()
        );
        assert_eq!(migrate(DEFAULT_CONFIG_TOML).unwrap(), None);
        let all = MIGRATIONS
            .iter()
            .try_fold(DEFAULT_CONFIG_TOML.to_owned(), |t, (k, v)| {
                with_setting(&t, k, v)
            })
            .unwrap();
        assert_eq!(all, DEFAULT_CONFIG_TOML);
    }

    #[test]
    fn migration_leaves_existing_rows_and_switches_alone() {
        let at = MIGRATIONS
            .iter()
            .position(|(key, _)| *key == "notifications.finished")
            .unwrap();
        // `waiting` was written earlier and turned on by hand; `blocked`'s row was removed.
        let old = format!(
            "config_version = {at}\n\n[notifications]\nagent_needs_input = false\nagent_done = false\n\
             waiting = {{ tab_indicator = true, notify = true, badge = true, sound = \"default\" }}\n"
        );
        let out = migrate(&old).unwrap().unwrap();
        assert!(
            out.contains("agent_needs_input = false") && out.contains("agent_done = false"),
            "{out}"
        );
        let (cfg, warnings) = Config::parse_with_warnings(&out).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let n = &cfg.notifications;
        assert!(n.waiting.notify);
        assert!(!n.blocked.notify);
        assert!(!n.finished.notify && !n.failed.notify);
    }

    #[test]
    fn migration_keeps_replaced_switches_off() {
        let text = "[notifications]\nagent_needs_input = false\nagent_done = false\n";
        let out = migrate(text).unwrap().unwrap();
        let (cfg, warnings) = Config::parse_with_warnings(&out).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let n = &cfg.notifications;
        let replaced = [
            NoticeState::Waiting,
            NoticeState::Blocked,
            NoticeState::Finished,
            NoticeState::Failed,
        ];
        for state in replaced {
            assert!(!n.notice(state).notify, "{state:?}");
            assert!(n.notice(state).badge, "{state:?}");
        }
        assert!(!n.notice(NoticeState::Idle).notify);
        assert_eq!(cfg.config_version, MIGRATIONS.len());
    }

    #[test]
    fn example_config_matches_the_defaults() {
        let text = include_str!("../../../config.example.toml");
        let (c, warnings) = Config::parse_with_warnings(text).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        // Copied, it is current: no migration changes what its user set.
        assert_eq!(c.config_version, MIGRATIONS.len());
        assert_eq!(
            Config {
                config_version: 0,
                ..c
            },
            Config::default()
        );
    }
}
