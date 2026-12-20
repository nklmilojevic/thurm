//! Declarative plugin badges and inspector panels registry with per-client rate limiting
//! and capacity caps.

use std::collections::HashMap;
use std::io::Write;
use std::time::Instant;

use serde_json::Value;
use thurm_proto::PaneId;
use thurm_proto::ext::{
    BadgeInfo, BadgeSpec, PanelInfo, PanelSpec, WIDGET_MAX_BADGES_PER_PANE,
    WIDGET_MAX_BADGES_PER_PLUGIN, WIDGET_MAX_BADGES_TOTAL, WIDGET_MAX_GLOBAL_BADGES,
    WIDGET_MAX_GLOBAL_PANELS, WIDGET_MAX_PANELS_PER_PANE, WIDGET_MAX_PANELS_PER_PLUGIN,
    WIDGET_MAX_PANELS_TOTAL, WIDGET_RATE_BURST, WIDGET_RATE_PER_SEC, WidgetClear, WidgetNode,
    WidgetsChangedKind, WidgetsChangedNotice, WidgetsSnapshot, validate_badge_spec,
    validate_panel_spec, validate_widget_id,
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WidgetKey {
    client_id: u64,
    id: String,
    pane: Option<PaneId>,
}

pub(super) struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            tokens: WIDGET_RATE_BURST as f64,
            last_refill: now,
        }
    }

    pub(super) fn take(&mut self, now: Instant) -> Result<(), String> {
        let elapsed = now.saturating_duration_since(self.last_refill).as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * (WIDGET_RATE_PER_SEC as f64))
                .min(WIDGET_RATE_BURST as f64);
            self.last_refill = now;
        }
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            Err("widget update rate limit exceeded".into())
        }
    }
}

struct BoundedCounter {
    written: usize,
    max: usize,
}

impl Write for BoundedCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.written.saturating_add(buf.len());
        if next > self.max {
            return Err(std::io::Error::other("exceeded max json bytes"));
        }
        self.written = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Returns `true` if serializing `value` as compact JSON would exceed `max_bytes`.
pub(super) fn json_exceeds_bytes(value: &Value, max_bytes: usize) -> bool {
    let mut counter = BoundedCounter {
        written: 0,
        max: max_bytes,
    };
    serde_json::to_writer(&mut counter, value).is_err()
}

pub(super) struct ResolvedPanelAction {
    pub(super) owner_client_id: u64,
    pub(super) panel_pane: Option<PaneId>,
    pub(super) action: Option<String>,
    pub(super) args: Option<Value>,
}

fn find_button<'a>(
    nodes: &'a [WidgetNode],
    button_id: &str,
) -> Option<(bool, Option<&'a str>, Option<&'a Value>)> {
    for node in nodes {
        match node {
            WidgetNode::Button {
                id,
                disabled,
                action,
                args,
                ..
            } if id == button_id => {
                return Some((*disabled, action.as_deref(), args.as_ref()));
            }
            WidgetNode::Section { children, .. } | WidgetNode::Row { children } => {
                if let Some(found) = find_button(children, button_id) {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

#[derive(Default)]
pub(super) struct WidgetRegistry {
    badges: HashMap<WidgetKey, BadgeInfo>,
    panels: HashMap<WidgetKey, PanelInfo>,
    rate_limits: HashMap<u64, TokenBucket>,
    seq: u64,
}

impl WidgetRegistry {
    fn take_rate_token(&mut self, client_id: u64, now: Instant) -> Result<(), String> {
        let bucket = self
            .rate_limits
            .entry(client_id)
            .or_insert_with(|| TokenBucket::new(now));
        bucket.take(now)
    }

    pub(super) fn set_badge(
        &mut self,
        client_id: u64,
        plugin: String,
        spec: BadgeSpec,
        now: Instant,
    ) -> Result<(u64, WidgetsChangedNotice), String> {
        validate_badge_spec(&spec)?;
        self.take_rate_token(client_id, now)?;

        let key = WidgetKey {
            client_id,
            id: spec.id.clone(),
            pane: spec.pane,
        };
        if !self.badges.contains_key(&key) {
            if self.badges.len() >= WIDGET_MAX_BADGES_TOTAL {
                return Err(format!(
                    "badge registry limit exceeded (max {WIDGET_MAX_BADGES_TOTAL})"
                ));
            }
            let plugin_count = self
                .badges
                .keys()
                .filter(|k| k.client_id == client_id)
                .count();
            if plugin_count >= WIDGET_MAX_BADGES_PER_PLUGIN {
                return Err(format!(
                    "plugin badge limit exceeded (max {WIDGET_MAX_BADGES_PER_PLUGIN})"
                ));
            }
            match spec.pane {
                Some(pane_id) => {
                    let pane_count = self
                        .badges
                        .keys()
                        .filter(|k| k.pane == Some(pane_id))
                        .count();
                    if pane_count >= WIDGET_MAX_BADGES_PER_PANE {
                        return Err(format!(
                            "pane {pane_id} badge limit exceeded (max {WIDGET_MAX_BADGES_PER_PANE})"
                        ));
                    }
                }
                None => {
                    let global_count = self.badges.keys().filter(|k| k.pane.is_none()).count();
                    if global_count >= WIDGET_MAX_GLOBAL_BADGES {
                        return Err(format!(
                            "global badge limit exceeded (max {WIDGET_MAX_GLOBAL_BADGES})"
                        ));
                    }
                }
            }
        }

        self.seq = self.seq.saturating_add(1);
        let seq = self.seq;
        let info = BadgeInfo {
            plugin: plugin.clone(),
            id: spec.id,
            pane: spec.pane,
            text: spec.text,
            icon: spec.icon,
            tone: spec.tone,
            tooltip: spec.tooltip,
            target: spec.target,
            order: spec.order,
            updated_seq: seq,
        };
        self.badges.insert(key, info);
        Ok((
            seq,
            WidgetsChangedNotice {
                kind: WidgetsChangedKind::Badges,
                seq,
                pane: spec.pane,
                plugin: Some(plugin),
            },
        ))
    }

    pub(super) fn clear_badges(
        &mut self,
        client_id: u64,
        plugin: String,
        clear: WidgetClear,
        now: Instant,
    ) -> Result<(usize, Option<WidgetsChangedNotice>), String> {
        if let Some(ref id) = clear.id {
            validate_widget_id(id)?;
        }
        if !clear.all && clear.id.is_none() && clear.pane.is_none() {
            return Err("ui.badge.clear requires id, pane, or all = true".into());
        }
        self.take_rate_token(client_id, now)?;

        let mut removed = 0usize;
        let mut common_pane: Option<Option<PaneId>> = None;
        self.badges.retain(|k, _| {
            if k.client_id != client_id {
                return true;
            }
            let matches = if clear.all {
                clear.pane.is_none() || k.pane == clear.pane
            } else if let Some(ref id) = clear.id {
                k.id == *id && k.pane == clear.pane
            } else {
                k.pane == clear.pane
            };
            if matches {
                removed += 1;
                common_pane = match common_pane {
                    None => Some(k.pane),
                    Some(prev) if prev == k.pane => Some(prev),
                    Some(_) => Some(None),
                };
                false
            } else {
                true
            }
        });

        if removed == 0 {
            return Ok((0, None));
        }
        self.seq = self.seq.saturating_add(1);
        let seq = self.seq;
        Ok((
            removed,
            Some(WidgetsChangedNotice {
                kind: WidgetsChangedKind::Badges,
                seq,
                pane: common_pane.flatten(),
                plugin: Some(plugin),
            }),
        ))
    }

    pub(super) fn set_panel(
        &mut self,
        client_id: u64,
        plugin: String,
        spec: PanelSpec,
        now: Instant,
    ) -> Result<(u64, WidgetsChangedNotice), String> {
        validate_panel_spec(&spec)?;
        self.take_rate_token(client_id, now)?;

        let key = WidgetKey {
            client_id,
            id: spec.id.clone(),
            pane: spec.pane,
        };
        if !self.panels.contains_key(&key) {
            if self.panels.len() >= WIDGET_MAX_PANELS_TOTAL {
                return Err(format!(
                    "panel registry limit exceeded (max {WIDGET_MAX_PANELS_TOTAL})"
                ));
            }
            let plugin_count = self
                .panels
                .keys()
                .filter(|k| k.client_id == client_id)
                .count();
            if plugin_count >= WIDGET_MAX_PANELS_PER_PLUGIN {
                return Err(format!(
                    "plugin panel limit exceeded (max {WIDGET_MAX_PANELS_PER_PLUGIN})"
                ));
            }
            match spec.pane {
                Some(pane_id) => {
                    let pane_count = self
                        .panels
                        .keys()
                        .filter(|k| k.pane == Some(pane_id))
                        .count();
                    if pane_count >= WIDGET_MAX_PANELS_PER_PANE {
                        return Err(format!(
                            "pane {pane_id} panel limit exceeded (max {WIDGET_MAX_PANELS_PER_PANE})"
                        ));
                    }
                }
                None => {
                    let global_count = self.panels.keys().filter(|k| k.pane.is_none()).count();
                    if global_count >= WIDGET_MAX_GLOBAL_PANELS {
                        return Err(format!(
                            "global panel limit exceeded (max {WIDGET_MAX_GLOBAL_PANELS})"
                        ));
                    }
                }
            }
        }

        self.seq = self.seq.saturating_add(1);
        let seq = self.seq;
        let info = PanelInfo {
            plugin: plugin.clone(),
            id: spec.id,
            pane: spec.pane,
            title: spec.title,
            icon: spec.icon,
            order: spec.order,
            nodes: spec.nodes,
            updated_seq: seq,
        };
        self.panels.insert(key, info);
        Ok((
            seq,
            WidgetsChangedNotice {
                kind: WidgetsChangedKind::Panels,
                seq,
                pane: spec.pane,
                plugin: Some(plugin),
            },
        ))
    }

    pub(super) fn clear_panels(
        &mut self,
        client_id: u64,
        plugin: String,
        clear: WidgetClear,
        now: Instant,
    ) -> Result<(usize, Option<WidgetsChangedNotice>), String> {
        if let Some(ref id) = clear.id {
            validate_widget_id(id)?;
        }
        if !clear.all && clear.id.is_none() && clear.pane.is_none() {
            return Err("ui.panel.clear requires id, pane, or all = true".into());
        }
        self.take_rate_token(client_id, now)?;

        let mut removed = 0usize;
        let mut common_pane: Option<Option<PaneId>> = None;
        self.panels.retain(|k, _| {
            if k.client_id != client_id {
                return true;
            }
            let matches = if clear.all {
                clear.pane.is_none() || k.pane == clear.pane
            } else if let Some(ref id) = clear.id {
                k.id == *id && k.pane == clear.pane
            } else {
                k.pane == clear.pane
            };
            if matches {
                removed += 1;
                common_pane = match common_pane {
                    None => Some(k.pane),
                    Some(prev) if prev == k.pane => Some(prev),
                    Some(_) => Some(None),
                };
                false
            } else {
                true
            }
        });

        if removed == 0 {
            return Ok((0, None));
        }
        self.seq = self.seq.saturating_add(1);
        let seq = self.seq;
        Ok((
            removed,
            Some(WidgetsChangedNotice {
                kind: WidgetsChangedKind::Panels,
                seq,
                pane: common_pane.flatten(),
                plugin: Some(plugin),
            }),
        ))
    }

    pub(super) fn snapshot(&self, pane: Option<PaneId>) -> WidgetsSnapshot {
        let mut badges: Vec<BadgeInfo> = self
            .badges
            .values()
            .filter(|b| match pane {
                Some(p) => b.pane == Some(p) || b.pane.is_none(),
                None => true,
            })
            .cloned()
            .collect();
        badges.sort_by(|a, b| {
            a.order
                .cmp(&b.order)
                .then_with(|| a.plugin.cmp(&b.plugin))
                .then_with(|| a.id.cmp(&b.id))
                .then_with(|| a.pane.cmp(&b.pane))
        });

        let mut panels: Vec<PanelInfo> = self
            .panels
            .values()
            .filter(|p| match pane {
                Some(pid) => p.pane == Some(pid) || p.pane.is_none(),
                None => true,
            })
            .cloned()
            .collect();
        panels.sort_by(|a, b| {
            a.order
                .cmp(&b.order)
                .then_with(|| a.plugin.cmp(&b.plugin))
                .then_with(|| a.id.cmp(&b.id))
                .then_with(|| a.pane.cmp(&b.pane))
        });

        WidgetsSnapshot {
            badges,
            panels,
            seq: self.seq,
        }
    }

    pub(super) fn resolve_action(
        &self,
        plugin: &str,
        panel_id: &str,
        button_id: &str,
        pane: Option<PaneId>,
    ) -> Result<ResolvedPanelAction, String> {
        let found = match pane {
            Some(p) => self
                .panels
                .iter()
                .find(|(_, info)| {
                    info.plugin == plugin && info.id == panel_id && info.pane == Some(p)
                })
                .or_else(|| {
                    self.panels.iter().find(|(_, info)| {
                        info.plugin == plugin && info.id == panel_id && info.pane.is_none()
                    })
                }),
            None => self.panels.iter().find(|(_, info)| {
                info.plugin == plugin && info.id == panel_id && info.pane.is_none()
            }),
        };

        let Some((key, panel)) = found else {
            return Err(format!("no panel {panel_id:?} for {plugin:?}"));
        };
        let (disabled, action, args) = find_button(&panel.nodes, button_id)
            .ok_or_else(|| format!("no button {button_id:?} in panel {panel_id:?}"))?;
        if disabled {
            return Err(format!("button {button_id:?} is disabled"));
        }
        Ok(ResolvedPanelAction {
            owner_client_id: key.client_id,
            panel_pane: panel.pane,
            action: action.map(str::to_owned),
            args: args.cloned(),
        })
    }

    pub(super) fn client_gone(&mut self, client_id: u64) -> Option<WidgetsChangedNotice> {
        self.rate_limits.remove(&client_id);
        let before_badges = self.badges.len();
        let before_panels = self.panels.len();
        let mut removed_plugin: Option<String> = None;
        self.badges.retain(|k, v| {
            if k.client_id == client_id {
                if removed_plugin.is_none() {
                    removed_plugin = Some(v.plugin.clone());
                }
                false
            } else {
                true
            }
        });
        self.panels.retain(|k, v| {
            if k.client_id == client_id {
                if removed_plugin.is_none() {
                    removed_plugin = Some(v.plugin.clone());
                }
                false
            } else {
                true
            }
        });
        if self.badges.len() == before_badges && self.panels.len() == before_panels {
            return None;
        }
        self.seq = self.seq.saturating_add(1);
        Some(WidgetsChangedNotice {
            kind: WidgetsChangedKind::All,
            seq: self.seq,
            pane: None,
            plugin: removed_plugin,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use thurm_proto::ext::{BadgeTarget, BadgeTone, ButtonStyle};

    use super::*;

    fn badge(id: &str, pane: Option<PaneId>, order: i32) -> BadgeSpec {
        BadgeSpec {
            id: id.into(),
            pane,
            text: format!("Badge {id}"),
            icon: None,
            tone: BadgeTone::Neutral,
            tooltip: None,
            target: BadgeTarget::Both,
            order,
        }
    }

    fn panel(id: &str, pane: Option<PaneId>, order: i32, nodes: Vec<WidgetNode>) -> PanelSpec {
        PanelSpec {
            id: id.into(),
            pane,
            title: format!("Panel {id}"),
            icon: None,
            order,
            nodes,
        }
    }

    #[test]
    fn upsert_does_not_double_count_and_respects_caps() {
        let mut reg = WidgetRegistry::default();
        let t0 = Instant::now();

        // Fill pane 1 up to WIDGET_MAX_BADGES_PER_PANE (4).
        for i in 0..WIDGET_MAX_BADGES_PER_PANE {
            reg.set_badge(1, "plugin:a".into(), badge(&format!("b{i}"), Some(1), i as i32), t0)
                .unwrap();
        }
        // 5th distinct badge on pane 1 is rejected.
        assert!(
            reg.set_badge(1, "plugin:a".into(), badge("b4", Some(1), 4), t0)
                .is_err()
        );
        // Upserting existing key b0 succeeds without consuming another slot.
        reg.set_badge(1, "plugin:a".into(), badge("b0", Some(1), 0), t0)
            .unwrap();

        // Fill global panels up to WIDGET_MAX_GLOBAL_PANELS (8).
        for i in 0..WIDGET_MAX_GLOBAL_PANELS {
            reg.set_panel(
                1,
                "plugin:a".into(),
                panel(&format!("p{i}"), None, i as i32, vec![]),
                t0,
            )
            .unwrap();
        }
        assert!(
            reg.set_panel(1, "plugin:a".into(), panel("p8", None, 8, vec![]), t0)
                .is_err()
        );
        // Upserting p0 succeeds.
        reg.set_panel(1, "plugin:a".into(), panel("p0", None, 0, vec![]), t0)
            .unwrap();
    }

    #[test]
    fn token_bucket_allows_burst_and_refills_over_time() {
        let mut reg = WidgetRegistry::default();
        let t0 = Instant::now();

        for i in 0..WIDGET_RATE_BURST {
            reg.set_badge(
                1,
                "plugin:a".into(),
                badge("burst", Some(1), i as i32),
                t0,
            )
            .unwrap();
        }
        let err = reg
            .set_badge(1, "plugin:a".into(), badge("burst", Some(1), 99), t0)
            .unwrap_err();
        assert!(err.contains("rate limit"), "{err}");

        // Another client has an independent bucket.
        reg.set_badge(2, "plugin:b".into(), badge("other", Some(2), 0), t0)
            .unwrap();

        // After 100ms at 10/s, 1 token refills.
        reg.set_badge(
            1,
            "plugin:a".into(),
            badge("burst", Some(1), 100),
            t0 + Duration::from_millis(100),
        )
        .unwrap();
    }

    #[test]
    fn resolve_action_prefers_exact_pane_and_never_falls_back_from_global_to_pane() {
        let mut reg = WidgetRegistry::default();
        let t0 = Instant::now();

        let pane_btn = WidgetNode::Section {
            title: Some("Actions".into()),
            children: vec![WidgetNode::Button {
                id: "go".into(),
                label: "Pane Go".into(),
                icon: None,
                style: ButtonStyle::Primary,
                disabled: false,
                action: Some("pane.act".into()),
                args: Some(serde_json::json!({"scope": "pane"})),
            }],
        };
        let global_btn = WidgetNode::Button {
            id: "go".into(),
            label: "Global Go".into(),
            icon: None,
            style: ButtonStyle::Secondary,
            disabled: false,
            action: Some("global.act".into()),
            args: Some(serde_json::json!({"scope": "global"})),
        };

        reg.set_panel(1, "plugin:a".into(), panel("p", Some(5), 0, vec![pane_btn]), t0)
            .unwrap();
        // Calling with pane=None must NOT fall back to pane 5's panel.
        assert!(reg.resolve_action("plugin:a", "p", "go", None).is_err());

        // Calling with pane=Some(5) matches exact pane panel.
        let r5 = reg.resolve_action("plugin:a", "p", "go", Some(5)).unwrap();
        assert_eq!(r5.panel_pane, Some(5));
        assert_eq!(r5.action.as_deref(), Some("pane.act"));

        // Register global panel too.
        reg.set_panel(1, "plugin:a".into(), panel("p", None, 0, vec![global_btn]), t0)
            .unwrap();

        // Calling with pane=Some(9) falls back to global panel.
        let r9 = reg.resolve_action("plugin:a", "p", "go", Some(9)).unwrap();
        assert_eq!(r9.panel_pane, None);
        assert_eq!(r9.action.as_deref(), Some("global.act"));

        // Calling with pane=None matches global panel.
        let rg = reg.resolve_action("plugin:a", "p", "go", None).unwrap();
        assert_eq!(rg.panel_pane, None);
        assert_eq!(rg.action.as_deref(), Some("global.act"));
    }

    #[test]
    fn json_exceeds_bytes_detects_oversized_payloads() {
        let small = serde_json::json!({"id": "a", "title": "hi"});
        assert!(!json_exceeds_bytes(&small, 128));
        let large = serde_json::json!({"blob": "x".repeat(200)});
        assert!(json_exceeds_bytes(&large, 128));
    }
}
