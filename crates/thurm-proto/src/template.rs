//! Portable tab layouts. Commands are argument arrays, never shell text.

use serde::{Deserialize, Serialize};

use crate::SplitDir;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayoutTemplate {
    pub version: u32,
    #[serde(default)]
    pub title: Option<String>,
    pub root: TemplateNode,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum TemplateNode {
    Pane {
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        command: Option<Vec<String>>,
        #[serde(default)]
        hold: bool,
    },
    Split {
        dir: SplitDir,
        ratio: f64,
        first: Box<TemplateNode>,
        second: Box<TemplateNode>,
    },
}

impl LayoutTemplate {
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err("unsupported layout template version".into());
        }
        if self
            .title
            .as_ref()
            .is_some_and(|s| s.len() > 1024 || s.chars().any(char::is_control))
        {
            return Err("layout title is too long or has control characters".into());
        }
        self.root.validate(0, &mut 0)
    }
}

impl TemplateNode {
    fn validate(&self, depth: usize, panes: &mut usize) -> Result<(), String> {
        if depth > 16 {
            return Err("layout exceeds 16 split levels".into());
        }
        match self {
            Self::Pane { cwd, command, .. } => {
                *panes += 1;
                if *panes > 64 {
                    return Err("layout exceeds 64 panes".into());
                }
                if cwd
                    .as_ref()
                    .is_some_and(|s| s.is_empty() || s.contains('\0'))
                {
                    return Err("invalid pane directory".into());
                }
                if let Some(argv) = command
                    && (argv.is_empty()
                        || argv[0].is_empty()
                        || argv.len() > 256
                        || argv.iter().any(|s| s.contains('\0'))
                        || argv.iter().map(String::len).sum::<usize>() > 65536)
                {
                    return Err("invalid pane command arguments".into());
                }
                Ok(())
            }
            Self::Split {
                ratio,
                first,
                second,
                ..
            } => {
                if !ratio.is_finite() || !(0.05..=0.95).contains(ratio) {
                    return Err("split ratio must be between 0.05 and 0.95".into());
                }
                first.validate(depth + 1, panes)?;
                second.validate(depth + 1, panes)
            }
        }
    }
}

/// Check the layout before a desktop client receives it.
pub fn validate_tab(tab: &crate::TabLayout) -> Result<Vec<crate::PaneId>, String> {
    fn walk<'a>(
        node: &'a crate::LayoutNode,
        depth: usize,
        ids: &mut Vec<crate::PaneId>,
        browser_ids: &mut Vec<&'a str>,
        block_ids: &mut Vec<&'a str>,
    ) -> Result<(), String> {
        if depth > 16 {
            return Err("layout exceeds 16 split levels".into());
        }
        match node {
            crate::LayoutNode::Pane { id, host } => {
                if host.is_some()
                    || ids.contains(id)
                    || ids.len() + browser_ids.len() + block_ids.len() >= 64
                {
                    return Err("layout must contain up to 64 unique surfaces".into());
                }
                ids.push(*id);
            }
            crate::LayoutNode::Browser { id, url, .. } => {
                crate::validate_browser_id(id)?;
                crate::validate_browser_url(url)?;
                if browser_ids.contains(&id.as_str())
                    || ids.len() + browser_ids.len() + block_ids.len() >= 64
                {
                    return Err("layout must contain up to 64 unique surfaces".into());
                }
                browser_ids.push(id.as_str());
            }
            crate::LayoutNode::PluginBlock {
                id,
                plugin,
                kind,
                title,
                icon,
                host,
                ..
            } => {
                crate::layout::validate_plugin_block_fields(
                    id,
                    plugin,
                    kind,
                    title,
                    icon.as_deref(),
                    host.as_deref(),
                )?;
                if block_ids.contains(&id.as_str())
                    || ids.len() + browser_ids.len() + block_ids.len() >= 64
                {
                    return Err("layout must contain up to 64 unique surfaces".into());
                }
                block_ids.push(id.as_str());
            }
            crate::LayoutNode::Split {
                ratio,
                first,
                second,
                ..
            } => {
                if !ratio.is_finite() || !(0.05..=0.95).contains(ratio) {
                    return Err("split ratio must be between 0.05 and 0.95".into());
                }
                walk(first, depth + 1, ids, browser_ids, block_ids)?;
                walk(second, depth + 1, ids, browser_ids, block_ids)?;
            }
            crate::LayoutNode::Unknown(_) => {
                return Err("unknown layout node type".into());
            }
        }
        Ok(())
    }
    let mut ids = Vec::new();
    let mut browser_ids: Vec<&str> = Vec::new();
    let mut block_ids: Vec<&str> = Vec::new();
    walk(&tab.root, 0, &mut ids, &mut browser_ids, &mut block_ids)?;
    let tiled = ids.len();
    let tiled_browsers = browser_ids.len();
    let tiled_blocks = block_ids.len();
    for f in &tab.floating {
        if f.host.is_some()
            || ids.contains(&f.id)
            || ids.len() + browser_ids.len() + block_ids.len() >= 64
        {
            return Err("layout must contain up to 64 unique surfaces".into());
        }
        if !crate::layout::valid_floating_frame(f.frame, f.chip) {
            return Err("floating panes need frame fractions in 0..=1".into());
        }
        ids.push(f.id);
    }
    for b in &tab.floating_browsers {
        crate::validate_browser_id(&b.id)?;
        crate::validate_browser_url(&b.url)?;
        if browser_ids.contains(&b.id.as_str())
            || ids.len() + browser_ids.len() + block_ids.len() >= 64
        {
            return Err("layout must contain up to 64 unique surfaces".into());
        }
        if !crate::layout::valid_browser_frame(b.frame, b.chip) {
            return Err("floating browsers need positive finite frame sizes and finite chip coordinates".into());
        }
        browser_ids.push(b.id.as_str());
    }
    for b in &tab.floating_plugin_blocks {
        crate::layout::validate_plugin_block_fields(
            &b.id,
            &b.plugin,
            &b.kind,
            &b.title,
            b.icon.as_deref(),
            b.host.as_deref(),
        )?;
        if block_ids.contains(&b.id.as_str())
            || ids.len() + browser_ids.len() + block_ids.len() >= 64
        {
            return Err("layout must contain up to 64 unique surfaces".into());
        }
        if !crate::layout::valid_floating_frame(b.frame, b.chip) {
            return Err("floating plugin blocks need frame fractions in 0..=1".into());
        }
        block_ids.push(b.id.as_str());
    }
    if let Some(pid) = tab.focused_plugin_block.as_deref() {
        if !block_ids.contains(&pid) {
            return Err("focused plugin block must belong to the layout".into());
        }
    } else if let Some(bid) = tab.focused_browser.as_deref() {
        if !browser_ids.contains(&bid) {
            return Err("focused browser must belong to the layout".into());
        }
    } else if !ids.contains(&tab.focused) {
        return Err("focused and zoomed panes must belong to the layout".into());
    }
    let zoom_count = usize::from(tab.zoomed.is_some())
        + usize::from(tab.zoomed_browser.is_some())
        + usize::from(tab.zoomed_plugin_block.is_some());
    if zoom_count > 1 {
        return Err("cannot zoom more than one surface".into());
    }
    if tab.zoomed.is_some_and(|id| !ids[..tiled].contains(&id)) {
        return Err("focused and zoomed panes must belong to the layout".into());
    }
    if tab
        .zoomed_browser
        .as_deref()
        .is_some_and(|id| !browser_ids[..tiled_browsers].contains(&id))
    {
        return Err("zoomed browser must belong to the tiled layout".into());
    }
    if tab
        .zoomed_plugin_block
        .as_deref()
        .is_some_and(|id| !block_ids[..tiled_blocks].contains(&id))
    {
        return Err("zoomed plugin block must belong to the tiled layout".into());
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_commands_and_ratios_before_creation() {
        for json in [
            r#"{"version":2,"root":{"type":"pane"}}"#,
            r#"{"version":1,"root":{"type":"pane","command":[]}}"#,
            r#"{"version":1,"root":{"type":"split","dir":"right","ratio":1,"first":{"type":"pane"},"second":{"type":"pane"}}}"#,
        ] {
            assert!(
                serde_json::from_str::<LayoutTemplate>(json)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
    }

    #[test]
    fn commands_keep_literal_arguments() {
        let t: LayoutTemplate = serde_json::from_str(
            r#"{"version":1,"root":{"type":"pane","command":["printf","%s","$(touch /tmp/no)"]}}"#,
        )
        .unwrap();
        t.validate().unwrap();
        let json = serde_json::to_string(&t).unwrap();
        assert!(json.contains("$(touch /tmp/no)"));
    }

    #[test]
    fn ui_layout_rejects_duplicate_panes_and_invalid_focus() {
        let mut tab = crate::TabLayout {
            title: None,
            root: crate::LayoutNode::local(7),
            focused: 7,
            zoomed: None,
            handoff: None,
            wall: None,
            floating: Vec::new(),
            floating_hidden: false,
            pinned: false,
            muted: false,
            unread: false,
            floating_browsers: Vec::new(),
            focused_browser: None,
            zoomed_browser: None,
            floating_plugin_blocks: Vec::new(),
            focused_plugin_block: None,
            zoomed_plugin_block: None,
            floating_order: Vec::new(),
            focused_plugin_block_host: None,
            zoomed_plugin_block_host: None,
        };
        assert_eq!(validate_tab(&tab).unwrap(), vec![7]);
        tab.focused = 8;
        assert!(validate_tab(&tab).is_err());
        tab.focused = 7;
        tab.root = crate::LayoutNode::Split {
            dir: SplitDir::Right,
            ratio: 0.5,
            first: Box::new(crate::LayoutNode::local(7)),
            second: Box::new(crate::LayoutNode::local(7)),
        };
        assert!(validate_tab(&tab).is_err());
    }

    #[test]
    fn ui_layout_checks_floating_panes() {
        let card = |id, frame| crate::FloatingPane {
            id,
            host: None,
            frame,
            zoomed: false,
            cells: None,
            minimized: false,
            chip: None,
        };
        let mut tab = crate::TabLayout {
            title: None,
            root: crate::LayoutNode::local(7),
            focused: 8,
            zoomed: None,
            handoff: None,
            wall: None,
            floating: vec![card(8, [0.1, 0.1, 0.5, 0.5])],
            floating_hidden: false,
            pinned: false,
            muted: false,
            unread: false,
            floating_browsers: Vec::new(),
            focused_browser: None,
            zoomed_browser: None,
            floating_plugin_blocks: Vec::new(),
            focused_plugin_block: None,
            zoomed_plugin_block: None,
            floating_order: Vec::new(),
            focused_plugin_block_host: None,
            zoomed_plugin_block_host: None,
        };
        assert_eq!(validate_tab(&tab).unwrap(), vec![7, 8]);
        // Only a pane of the splits can be zoomed.
        tab.zoomed = Some(8);
        assert!(validate_tab(&tab).is_err());
        tab.zoomed = None;
        for bad in [
            card(7, [0.1, 0.1, 0.5, 0.5]),
            card(9, [0.1, 0.1, 0.0, 0.5]),
            card(9, [f64::NAN, 0.1, 0.5, 0.5]),
        ] {
            tab.floating.push(bad);
            assert!(validate_tab(&tab).is_err());
            tab.floating.pop();
        }
    }

    #[test]
    fn ui_layout_validates_browser_surfaces() {
        let mut tab = crate::TabLayout {
            title: None,
            root: crate::LayoutNode::Split {
                dir: SplitDir::Right,
                ratio: 0.5,
                first: Box::new(crate::LayoutNode::local(7)),
                second: Box::new(crate::LayoutNode::Browser {
                    id: "b1".into(),
                    url: "http://localhost:5173".into(),
                    title: None,
                    host: None,
                    pane: Some(7),
                    hide_address_bar: false,
                }),
            },
            focused: 7,
            zoomed: None,
            handoff: None,
            wall: None,
            floating: Vec::new(),
            floating_hidden: false,
            pinned: false,
            muted: false,
            unread: false,
            floating_browsers: vec![crate::FloatingBrowser {
                id: "fb1".into(),
                url: "https://example.com".into(),
                title: None,
                host: None,
                pane: None,
                hide_address_bar: false,
                frame: [0.1, 0.1, 0.4, 0.4],
                zoomed: false,
                minimized: false,
                chip: None,
            }],
            focused_browser: Some("fb1".into()),
            zoomed_browser: Some("b1".into()),
            floating_plugin_blocks: Vec::new(),
            focused_plugin_block: None,
            zoomed_plugin_block: None,
            floating_order: Vec::new(),
            focused_plugin_block_host: None,
            zoomed_plugin_block_host: None,
        };
        assert_eq!(validate_tab(&tab).unwrap(), vec![7]);

        // Cannot zoom both pane and browser.
        tab.zoomed = Some(7);
        assert!(validate_tab(&tab).is_err());
        tab.zoomed = None;

        // Floating browser cannot be zoomed via zoomed_browser.
        tab.zoomed_browser = Some("fb1".into());
        assert!(validate_tab(&tab).is_err());
        tab.zoomed_browser = None;

        // Invalid browser URL rejected.
        tab.floating_browsers[0].url = "javascript:alert(1)".into();
        assert!(validate_tab(&tab).is_err());
        tab.floating_browsers[0].url = "https://example.com".into();

        // Duplicate browser ID rejected.
        tab.floating_browsers[0].id = "b1".into();
        assert!(validate_tab(&tab).is_err());
    }

    #[test]
    fn ui_layout_validates_plugin_block_surfaces() {
        let mut tab = crate::TabLayout {
            title: None,
            root: crate::LayoutNode::Split {
                dir: SplitDir::Right,
                ratio: 0.5,
                first: Box::new(crate::LayoutNode::local(7)),
                second: Box::new(crate::LayoutNode::Split {
                    dir: SplitDir::Down,
                    ratio: 0.5,
                    first: Box::new(crate::LayoutNode::PluginBlock {
                        id: "pb1".into(),
                        plugin: "plugin:demo".into(),
                        kind: "board".into(),
                        title: "Board".into(),
                        icon: Some("chart.bar".into()),
                        host: None,
                        pane: Some(7),
                    }),
                    second: Box::new(crate::LayoutNode::Browser {
                        id: "b1".into(),
                        url: "http://localhost:5173".into(),
                        title: None,
                        host: None,
                        pane: Some(7),
                        hide_address_bar: false,
                    }),
                }),
            },
            focused: 7,
            zoomed: None,
            handoff: None,
            wall: None,
            floating: Vec::new(),
            floating_hidden: false,
            pinned: false,
            muted: false,
            unread: false,
            floating_browsers: Vec::new(),
            focused_browser: None,
            zoomed_browser: None,
            floating_plugin_blocks: vec![crate::layout::FloatingPluginBlock {
                id: "fpb1".into(),
                plugin: "plugin:demo".into(),
                kind: "notes".into(),
                title: "Notes".into(),
                icon: None,
                host: None,
                pane: None,
                frame: [0.1, 0.1, 0.4, 0.4],
                zoomed: false,
                minimized: false,
                chip: Some([0.2, 0.8]),
            }],
            focused_plugin_block: Some("fpb1".into()),
            zoomed_plugin_block: Some("pb1".into()),
            floating_order: Vec::new(),
            focused_plugin_block_host: None,
            zoomed_plugin_block_host: None,
        };
        assert_eq!(validate_tab(&tab).unwrap(), vec![7]);

        // Focused plugin block must belong to the layout.
        tab.focused_plugin_block = Some("missing".into());
        assert!(validate_tab(&tab).is_err());
        tab.focused_plugin_block = Some("fpb1".into());

        // Cannot zoom both pane and plugin block, or browser and plugin block.
        tab.zoomed = Some(7);
        assert!(validate_tab(&tab).is_err());
        tab.zoomed = None;
        tab.zoomed_browser = Some("b1".into());
        assert!(validate_tab(&tab).is_err());
        tab.zoomed_browser = None;

        // Floating plugin block cannot be zoomed via zoomed_plugin_block.
        tab.zoomed_plugin_block = Some("fpb1".into());
        assert!(validate_tab(&tab).is_err());
        tab.zoomed_plugin_block = Some("pb1".into());

        // Duplicate plugin block ID rejected.
        tab.floating_plugin_blocks[0].id = "pb1".into();
        assert!(validate_tab(&tab).is_err());
        tab.floating_plugin_blocks[0].id = "fpb1".into();

        // Out-of-range floating frame or chip rejected.
        tab.floating_plugin_blocks[0].frame = [-0.1, 0.1, 0.4, 0.4];
        assert!(validate_tab(&tab).is_err());
        tab.floating_plugin_blocks[0].frame = [0.1, 0.1, 1.5, 0.4];
        assert!(validate_tab(&tab).is_err());
        tab.floating_plugin_blocks[0].frame = [0.1, 0.1, 0.0, 0.4];
        assert!(validate_tab(&tab).is_err());
        tab.floating_plugin_blocks[0].frame = [0.1, 0.1, 0.4, 0.4];
        tab.floating_plugin_blocks[0].chip = Some([1.2, 0.5]);
        assert!(validate_tab(&tab).is_err());
        tab.floating_plugin_blocks[0].chip = Some([0.2, 0.8]);

        // Empty plugin name rejected.
        tab.floating_plugin_blocks[0].plugin = "".into();
        assert!(validate_tab(&tab).is_err());
        tab.floating_plugin_blocks[0].plugin = "plugin:demo".into();

        // Unknown layout node rejected on apply-layout.
        tab.root = crate::LayoutNode::Unknown(serde_json::json!({ "type": "future" }));
        tab.zoomed_plugin_block = None;
        assert!(validate_tab(&tab).is_err());
    }
}
