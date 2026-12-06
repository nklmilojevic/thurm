//! Who provides which action, which keys run them, and who hears which events.

use std::collections::{BTreeMap, HashMap, HashSet};

use thurm_proto::ext::{ActionInfo, Binding, ModeInfo};

/// Maximum number of modal keymaps allowed in a daemon registry.
const MAX_MODES: usize = 64;
/// Maximum number of bindings inside a single modal keymap.
const MAX_MODE_BINDINGS: usize = 128;
/// Maximum optional auto-exit timeout for a modal keymap (10 minutes).
const MAX_MODE_TIMEOUT_MS: u64 = 600_000;
/// Maximum length of a mode title or mode binding title.
const MAX_TITLE_CHARS: usize = 128;
/// Maximum serialized byte size of binding `args`.
const MAX_BINDING_ARGS_BYTES: usize = 16 * 1024;

fn validate_binding_title(title: &str) -> Result<(), String> {
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(format!("title exceeds {MAX_TITLE_CHARS} characters"));
    }
    if title
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("title must not contain control characters".into());
    }
    Ok(())
}

fn validate_binding_args(args: &serde_json::Value) -> Result<(), String> {
    if !args.is_null() && args.to_string().len() > MAX_BINDING_ARGS_BYTES {
        return Err(format!(
            "binding args exceed {MAX_BINDING_ARGS_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Who carries out an action or bound a key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Provider {
    /// A `[[commands]]` entry: the daemon runs it itself.
    Config,
    /// A client of the extension API (an app, a plugin, a script), by its client id.
    Client(u64),
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub info: ActionInfo,
    pub provider: Provider,
}

#[derive(Default)]
pub struct Registry {
    /// Clients' actions. One of the config's of the same name hides it while it exists.
    actions: BTreeMap<String, Entry>,
    /// The config's `[[commands]]`.
    config: BTreeMap<String, Entry>,
    /// In the order they were bound: of two bindings of one key, the later one counts.
    bindings: Vec<(Binding, Provider)>,
    /// Named modal keymaps (`thurm.mode`), keyed by mode name.
    modes: BTreeMap<String, (ModeInfo, Provider)>,
    /// Per client, the events it hears (`*` for all).
    subscriptions: HashMap<u64, HashSet<String>>,
}

impl Registry {
    /// Replaces the config's actions and keys with `commands`' (name, key).
    pub fn set_config(&mut self, commands: &[thurm_config::CommandConfig]) {
        self.config.clear();
        self.bindings.retain(|(_, p)| *p != Provider::Config);
        for c in commands {
            // A client's action of the same name gives way while this one exists: the file is
            // the user's own word.
            self.config.insert(
                c.name.clone(),
                Entry {
                    info: ActionInfo {
                        name: c.name.clone(),
                        category: "Commands".into(),
                        source: "config".into(),
                        ..Default::default()
                    },
                    provider: Provider::Config,
                },
            );
            if !c.key.trim().is_empty() {
                // Config keys go first: anything bound later, by a plugin, wins over them.
                self.bindings.insert(
                    0,
                    (
                        Binding {
                            key: c.key.trim().to_owned(),
                            action: c.name.clone(),
                            source: "config".into(),
                            ..Default::default()
                        },
                        Provider::Config,
                    ),
                );
            }
        }
    }

    /// Adds `actions` for `client`, all or none: a name taken by the config or another client
    /// refuses the lot.
    pub fn register(
        &mut self,
        client: u64,
        source: &str,
        actions: Vec<ActionInfo>,
    ) -> Result<(), String> {
        let mut seen = HashSet::new();
        for a in &actions {
            if !thurm_proto::ext::valid_action_name(&a.name) {
                return Err(format!("{:?} is not a valid action name", a.name));
            }
            if !seen.insert(a.name.as_str()) {
                return Err(format!("{:?} is registered twice", a.name));
            }
            if let Some(e) = self.get(&a.name)
                && e.provider != Provider::Client(client)
            {
                return Err(format!(
                    "the action {:?} is provided by {} already",
                    a.name, e.info.source
                ));
            }
        }
        for mut info in actions {
            info.source = source.to_owned();
            self.actions.insert(
                info.name.clone(),
                Entry {
                    info,
                    provider: Provider::Client(client),
                },
            );
        }
        Ok(())
    }

    /// Drops `names` of `client`'s actions; returns whether any went.
    pub fn unregister(&mut self, client: u64, names: &[String]) -> bool {
        let before = self.actions.len();
        for n in names {
            if self
                .actions
                .get(n)
                .is_some_and(|e| e.provider == Provider::Client(client))
            {
                self.actions.remove(n);
            }
        }
        self.actions.len() != before
    }

    pub fn bind(&mut self, client: u64, source: &str, mut binding: Binding) -> Result<(), String> {
        let norm = thurm_config::normalize_key_sequence(&binding.key)?;
        if !thurm_proto::ext::valid_action_name(&binding.action) {
            return Err(format!("{:?} is not a valid action name", binding.action));
        }
        validate_binding_args(&binding.args)?;
        binding.key = norm;
        binding.source = source.to_owned();
        self.unbind(client, &binding.key);
        self.bindings.push((binding, Provider::Client(client)));
        Ok(())
    }

    pub fn unbind(&mut self, client: u64, key: &str) -> bool {
        let before = self.bindings.len();
        let key = normalize_key(key);
        self.bindings
            .retain(|(b, p)| !(*p == Provider::Client(client) && normalize_key(&b.key) == key));
        self.bindings.len() != before
    }

    pub fn define_mode(
        &mut self,
        client: u64,
        source: &str,
        mut mode: ModeInfo,
    ) -> Result<(), String> {
        mode.name = mode.name.trim().to_owned();
        if !thurm_proto::ext::valid_mode_name(&mode.name) {
            return Err(format!("{:?} is not a valid mode name", mode.name));
        }
        mode.title = mode.title.trim().to_owned();
        validate_binding_title(&mode.title)?;
        if mode.bindings.len() > MAX_MODE_BINDINGS {
            return Err(format!(
                "mode {:?} has {} bindings (at most {MAX_MODE_BINDINGS})",
                mode.name,
                mode.bindings.len()
            ));
        }
        if let Some(ms) = mode.timeout_ms
            && (ms == 0 || ms > MAX_MODE_TIMEOUT_MS)
        {
            return Err(format!(
                "mode {:?} timeout_ms={ms} must be 1..={MAX_MODE_TIMEOUT_MS}",
                mode.name
            ));
        }
        if let Some((_, owner)) = self.modes.get(&mode.name)
            && *owner != Provider::Client(client)
        {
            return Err(format!("the mode {:?} is defined already", mode.name));
        }
        if !self.modes.contains_key(&mode.name) && self.modes.len() >= MAX_MODES {
            return Err(format!("too many modes (at most {MAX_MODES})"));
        }
        let mut deduped = Vec::with_capacity(mode.bindings.len());
        let mut seen_keys = HashMap::new();
        for mut b in mode.bindings {
            let norm = thurm_config::normalize_key_sequence(&b.key)?;
            if !thurm_proto::ext::valid_action_name(&b.action) {
                return Err(format!("{:?} is not a valid action name", b.action));
            }
            b.title = b.title.trim().to_owned();
            validate_binding_title(&b.title)?;
            validate_binding_args(&b.args)?;
            b.key = norm.clone();
            if let Some(&prev_idx) = seen_keys.get(&norm) {
                deduped[prev_idx] = b;
            } else {
                seen_keys.insert(norm, deduped.len());
                deduped.push(b);
            }
        }
        mode.bindings = deduped;
        mode.source = source.to_owned();
        self.modes
            .insert(mode.name.clone(), (mode, Provider::Client(client)));
        Ok(())
    }

    pub fn remove_mode(&mut self, client: u64, name: &str) -> bool {
        if self
            .modes
            .get(name)
            .is_some_and(|(_, p)| *p == Provider::Client(client))
        {
            self.modes.remove(name);
            true
        } else {
            false
        }
    }

    pub fn has_mode(&self, name: &str) -> bool {
        self.modes.contains_key(name)
    }

    pub fn modes(&self) -> Vec<ModeInfo> {
        self.modes.values().map(|(m, _)| m.clone()).collect()
    }

    /// Forgets everything `client` provided and heard; returns whether actions, keys, or modes went.
    pub fn client_gone(&mut self, client: u64) -> bool {
        self.subscriptions.remove(&client);
        let before = (self.actions.len(), self.bindings.len(), self.modes.len());
        self.actions
            .retain(|_, e| e.provider != Provider::Client(client));
        self.bindings
            .retain(|(_, p)| *p != Provider::Client(client));
        self.modes.retain(|_, (_, p)| *p != Provider::Client(client));
        before != (self.actions.len(), self.bindings.len(), self.modes.len())
    }

    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.config.get(name).or_else(|| self.actions.get(name))
    }

    pub fn actions(&self) -> Vec<ActionInfo> {
        let mut all: BTreeMap<&String, &Entry> = self.actions.iter().collect();
        all.extend(self.config.iter());
        all.into_values().map(|e| e.info.clone()).collect()
    }

    /// The binding that counts for each key (the last one made), in key order.
    pub fn bindings(&self) -> Vec<Binding> {
        let mut by_key: BTreeMap<String, Binding> = BTreeMap::new();
        for (b, _) in &self.bindings {
            by_key.insert(normalize_key(&b.key), b.clone());
        }
        by_key.into_values().collect()
    }

    pub fn subscribe(&mut self, client: u64, names: Vec<String>) -> Result<(), String> {
        for n in &names {
            if n != "*" && !n.contains('.') && !thurm_proto::ext::EVENTS.contains(&n.as_str()) {
                return Err(format!(
                    "unknown event {n:?} (known: {})",
                    thurm_proto::ext::EVENTS.join(", ")
                ));
            }
        }
        self.subscriptions.entry(client).or_default().extend(names);
        Ok(())
    }

    pub fn unsubscribe(&mut self, client: u64, names: &[String]) {
        if names.is_empty() {
            self.subscriptions.remove(&client);
        } else if let Some(s) = self.subscriptions.get_mut(&client) {
            for n in names {
                s.remove(n);
            }
        }
    }

    /// Whether a client subscribed to `event` by its name (not only with `*`).
    pub fn named(&self, event: &str) -> bool {
        self.subscriptions.values().any(|s| s.contains(event))
    }

    /// Whether `client` subscribed to `event` by its name.
    pub fn has(&self, client: u64, event: &str) -> bool {
        self.subscriptions
            .get(&client)
            .is_some_and(|s| s.contains(event))
    }

    /// The clients that hear `event`.
    pub fn listeners(&self, event: &str) -> Vec<u64> {
        self.subscriptions
            .iter()
            .filter(|(_, s)| s.contains(event) || s.contains("*"))
            .map(|(c, _)| *c)
            .collect()
    }
}

/// A chord or `>`-separated key sequence as a comparable string: modifiers in a fixed order,
/// lower case (`Shift+Cmd+L` and `cmd+shift+l` are one key).
pub fn normalize_key(key: &str) -> String {
    thurm_config::normalize_key_sequence(key).unwrap_or_else(|_| fallback_normalize_key(key))
}

fn fallback_normalize_key(key: &str) -> String {
    if key.contains('>') {
        return key
            .split('>')
            .map(normalize_single_chord)
            .collect::<Vec<_>>()
            .join(">");
    }
    normalize_single_chord(key)
}

fn normalize_single_chord(key: &str) -> String {
    let parts: Vec<String> = key
        .split('+')
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    let Some((last, mods)) = parts.split_last() else {
        return String::new();
    };
    let rank = |m: &str| match m {
        "ctrl" | "control" => 0,
        "alt" | "opt" | "option" => 1,
        "shift" => 2,
        "cmd" | "command" | "super" => 3,
        _ => 4,
    };
    let mut mods: Vec<&String> = mods.iter().collect();
    mods.sort_by_key(|m| (rank(m), m.to_string()));
    mods.dedup();
    let mut out: Vec<&str> = mods.iter().map(|m| m.as_str()).collect();
    out.push(last);
    out.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(name: &str) -> ActionInfo {
        ActionInfo {
            name: name.into(),
            ..Default::default()
        }
    }

    fn command(name: &str, key: &str) -> thurm_config::CommandConfig {
        thurm_config::CommandConfig {
            name: name.into(),
            exec: vec!["true".into()],
            key: key.into(),
        }
    }

    #[test]
    fn a_taken_name_refuses_the_whole_registration() {
        let mut r = Registry::default();
        r.set_config(&[command("Deploy", "")]);
        r.register(1, "plugin:a", vec![action("a.one")]).unwrap();
        let e = r
            .register(2, "plugin:b", vec![action("b.one"), action("a.one")])
            .unwrap_err();
        assert!(e.contains("plugin:a"), "{e}");
        assert!(r.get("b.one").is_none());
        assert!(r.register(2, "plugin:b", vec![action("Deploy")]).is_err());
        // The same client registering again replaces its own.
        r.register(1, "plugin:a", vec![action("a.one")]).unwrap();
        assert_eq!(r.get("a.one").unwrap().info.source, "plugin:a");
    }

    #[test]
    fn a_client_leaving_takes_its_actions_keys_and_subscriptions() {
        let mut r = Registry::default();
        r.register(1, "app", vec![action("split_down")]).unwrap();
        r.bind(
            1,
            "app",
            Binding {
                key: "cmd+d".into(),
                action: "split_down".into(),
                ..Default::default()
            },
        )
        .unwrap();
        r.subscribe(1, vec!["*".into()]).unwrap();
        assert_eq!(r.listeners("bell"), vec![1]);
        assert!(r.client_gone(1));
        assert!(r.actions().is_empty());
        assert!(r.bindings().is_empty());
        assert!(r.listeners("bell").is_empty());
    }

    #[test]
    fn the_last_binding_of_a_key_counts_and_the_earlier_comes_back() {
        let mut r = Registry::default();
        r.set_config(&[command("Deploy", "cmd+shift+d")]);
        let bind = |r: &mut Registry, c, key: &str, action: &str| {
            r.bind(
                c,
                "p",
                Binding {
                    key: key.into(),
                    action: action.into(),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        bind(&mut r, 2, "Shift+Cmd+D", "other");
        assert_eq!(r.bindings().len(), 1);
        assert_eq!(r.bindings()[0].action, "other");
        r.client_gone(2);
        assert_eq!(r.bindings()[0].action, "Deploy");
        // Reloading the config keeps a plugin's binding on top.
        bind(&mut r, 3, "cmd+shift+d", "third");
        r.set_config(&[command("Deploy", "cmd+shift+d")]);
        assert_eq!(r.bindings()[0].action, "third");
    }

    #[test]
    fn a_config_command_hides_a_clients_action_only_while_it_exists() {
        let mut r = Registry::default();
        r.register(1, "plugin:a", vec![action("Deploy")]).unwrap();
        r.set_config(&[command("Deploy", "")]);
        assert_eq!(r.get("Deploy").unwrap().provider, Provider::Config);
        assert_eq!(r.actions().len(), 1);
        r.set_config(&[]);
        assert_eq!(r.get("Deploy").unwrap().provider, Provider::Client(1));
    }

    #[test]
    fn a_key_is_one_key_however_it_is_spelled() {
        let mut r = Registry::default();
        let bind = |r: &mut Registry, key: &str, action: &str| {
            r.bind(
                1,
                "p",
                Binding {
                    key: key.into(),
                    action: action.into(),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        bind(&mut r, "cmd+shift+l", "first");
        bind(&mut r, "Shift+Cmd+L", "second");
        assert_eq!(r.bindings.len(), 1);
        assert!(r.unbind(1, "SHIFT+cmd+l"));
        assert!(r.bindings().is_empty());
    }

    #[test]
    fn subscriptions_check_their_events() {
        let mut r = Registry::default();
        assert!(r.subscribe(1, vec!["agent_finshed".into()]).is_err());
        r.subscribe(1, vec!["agent_finished".into(), "git.changed".into()])
            .unwrap();
        assert_eq!(r.listeners("git.changed"), vec![1]);
        r.unsubscribe(1, &["git.changed".into()]);
        assert!(r.listeners("git.changed").is_empty());
        assert_eq!(r.listeners("agent_finished"), vec![1]);
    }

    #[test]
    fn keys_compare_whatever_their_spelling() {
        assert_eq!(normalize_key("Shift+Cmd+L"), "shift+cmd+l");
        assert_eq!(normalize_key("cmd+shift+l"), "shift+cmd+l");
        assert_eq!(normalize_key("ctrl+alt+x"), normalize_key("alt+ctrl+X"));
        assert_eq!(
            normalize_key("Ctrl+A > Shift+Cmd+L"),
            normalize_key("ctrl+a>cmd+shift+l")
        );
    }

    #[test]
    fn sequence_bindings_and_modes_validate_bounds_and_cleanup() {
        use thurm_proto::ext::ModeBinding;
        let mut r = Registry::default();
        assert!(r
            .bind(
                1,
                "plugin:a",
                Binding {
                    key: "ctrl+a>".into(),
                    action: "new_tab".into(),
                    ..Default::default()
                },
            )
            .is_err());
        assert!(r
            .bind(
                1,
                "plugin:a",
                Binding {
                    key: "ctrl+a>b>c>d>e".into(),
                    action: "new_tab".into(),
                    ..Default::default()
                },
            )
            .is_err());
        r.bind(
            1,
            "plugin:a",
            Binding {
                key: "ctrl+a>c".into(),
                action: "new_tab".into(),
                ..Default::default()
            },
        )
        .unwrap();

        r.define_mode(
            1,
            "plugin:a",
            ModeInfo {
                name: "resize".into(),
                bindings: vec![ModeBinding {
                    key: "h".into(),
                    action: "resize_left".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .unwrap();
        assert!(r.has_mode("resize"));
        assert_eq!(r.modes().len(), 1);
        // Another client cannot hijack an existing mode name.
        assert!(r
            .define_mode(
                2,
                "plugin:b",
                ModeInfo {
                    name: "resize".into(),
                    ..Default::default()
                },
            )
            .is_err());
        // Reserved mode name "exit" is refused.
        assert!(r
            .define_mode(
                1,
                "plugin:a",
                ModeInfo {
                    name: "exit".into(),
                    ..Default::default()
                },
            )
            .is_err());
        // Disconnecting cleans up modes as well as bindings.
        assert!(r.client_gone(1));
        assert!(!r.has_mode("resize"));
        assert!(r.modes().is_empty());
        assert!(r.bindings().is_empty());
    }

    #[test]
    fn define_mode_handles_three_duplicate_and_interleaved_keys_without_panic() {
        use thurm_proto::ext::ModeBinding;
        let mut r = Registry::default();
        r.define_mode(
            1,
            "plugin:a",
            ModeInfo {
                name: "resize".into(),
                bindings: vec![
                    ModeBinding {
                        key: "h".into(),
                        action: "first".into(),
                        ..Default::default()
                    },
                    ModeBinding {
                        key: "H".into(),
                        action: "second".into(),
                        ..Default::default()
                    },
                    ModeBinding {
                        key: "j".into(),
                        action: "down".into(),
                        ..Default::default()
                    },
                    ModeBinding {
                        key: "h".into(),
                        action: "third".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        )
        .unwrap();
        let modes = r.modes();
        assert_eq!(modes.len(), 1);
        assert_eq!(modes[0].bindings.len(), 2);
        assert_eq!(modes[0].bindings[0].key, "h");
        assert_eq!(modes[0].bindings[0].action, "third");
        assert_eq!(modes[0].bindings[1].key, "j");
        assert_eq!(modes[0].bindings[1].action, "down");

        // Oversized title, control chars in title, and oversized args are rejected.
        assert!(
            r.define_mode(
                1,
                "plugin:a",
                ModeInfo {
                    name: "badtitle".into(),
                    title: "x".repeat(129),
                    ..Default::default()
                },
            )
            .is_err()
        );
        assert!(
            r.define_mode(
                1,
                "plugin:a",
                ModeInfo {
                    name: "badctrl".into(),
                    title: "Resize\nMode".into(),
                    ..Default::default()
                },
            )
            .is_err()
        );
        assert!(
            r.bind(
                1,
                "plugin:a",
                Binding {
                    key: "cmd+k".into(),
                    action: "a.b".into(),
                    args: serde_json::json!({ "blob": "x".repeat(20_000) }),
                    ..Default::default()
                },
            )
            .is_err()
        );
    }
}
