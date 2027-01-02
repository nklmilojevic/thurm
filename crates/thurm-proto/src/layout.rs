//! Window / tab / split layout. Owned by the GUI, persisted by the daemon.
//!
//! The local daemon stores the app's whole layout, remote workspaces included: a leaf with a
//! `host` is a pane of that `[[remote]]` host's daemon, which this daemon knows nothing about
//! and keeps as is.
//!
//! Always serialized as JSON (it crosses the FFI boundary to Swift as JSON and is stored
//! on disk as JSON), so internally tagged enums are fine here.

use serde::{Deserialize, Serialize};

use crate::PaneId;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Layout {
    #[serde(default)]
    pub windows: Vec<WindowLayout>,
    /// Every workspace (a named set of tabs; a window shows one at a time). Tabs of a
    /// workspace shown in a window are in that window; the rest keep theirs here, with their
    /// panes still running.
    #[serde(default)]
    pub workspaces: Vec<Workspace>,
    /// The quick terminal's tab (shown on a global hotkey, outside any window or workspace).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quick: Option<TabLayout>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Workspace {
    pub id: u64,
    #[serde(default)]
    pub name: String,
    /// Unix seconds this workspace was last shown.
    #[serde(default)]
    pub last_active: u64,
    /// Its tabs while no window shows it.
    #[serde(default)]
    pub tabs: Vec<TabLayout>,
    #[serde(default)]
    pub selected_tab: usize,
    /// The `[[remote]]` host whose panes it shows (a remote workspace); `None` for this
    /// machine's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct WindowLayout {
    /// `[x, y, width, height]` in screen points.
    #[serde(default)]
    pub frame: Option<[f64; 4]>,
    #[serde(default)]
    pub tabs: Vec<TabLayout>,
    #[serde(default)]
    pub selected_tab: usize,
    #[serde(default)]
    pub fullscreen: bool,
    /// The workspace this window shows (0 = none yet; one is assigned on restore).
    #[serde(default)]
    pub workspace: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TabLayout {
    /// User supplied tab title; `None` follows the focused pane's title.
    #[serde(default)]
    pub title: Option<String>,
    pub root: LayoutNode,
    /// A pane of `root` or a floating one (ids are unique per host, and a tab's panes share
    /// one host).
    pub focused: PaneId,
    /// Pane of `root` shown zoomed (maximized within the tab).
    #[serde(default)]
    pub zoomed: Option<PaneId>,
    /// A handoff tab: a remote agent working on a local repository (see `thurm handoff`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<String>,
    /// The agent wall: the app gathered the agents of these tabs here, and puts them back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall: Option<Vec<WallOrigin>>,
    /// Panes floating above `root`, back to front.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub floating: Vec<FloatingPane>,
    /// The floating panes are hidden (their programs keep running) until shown again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub floating_hidden: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub muted: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    /// Browser surfaces floating above `root`, back to front.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub floating_browsers: Vec<FloatingBrowser>,
    /// When set, names the focused browser surface in this tab (takes precedence over `focused`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_browser: Option<String>,
    /// Browser surface of `root` shown zoomed within the tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoomed_browser: Option<String>,
    /// Plugin block surfaces floating above `root`, back to front.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub floating_plugin_blocks: Vec<FloatingPluginBlock>,
    /// Optional back-to-front stacking order across floating panes, browsers, and plugin blocks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub floating_order: Vec<FloatingSurfaceRef>,
    /// When set, names the focused plugin block surface in this tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_plugin_block: Option<String>,
    /// Optional host qualifier for `focused_plugin_block` (`None` = local host or legacy layout).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_plugin_block_host: Option<String>,
    /// Plugin block surface of `root` shown zoomed within the tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoomed_plugin_block: Option<String>,
    /// Optional host qualifier for `zoomed_plugin_block` (`None` = local host or legacy layout).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoomed_plugin_block_host: Option<String>,
}

/// Identifies a floating card in [`TabLayout::floating_order`] (back to front).
#[derive(Clone, Debug, PartialEq)]
pub enum FloatingSurfaceRef {
    Pane {
        id: PaneId,
        host: Option<String>,
    },
    Browser {
        id: String,
    },
    PluginBlock {
        id: String,
        host: Option<String>,
    },
    /// Unrecognized future floating surface reference preserved losslessly on disk.
    Unknown(serde_json::Value),
}

impl Serialize for FloatingSurfaceRef {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum KnownRef<'a> {
            Pane {
                id: PaneId,
                #[serde(skip_serializing_if = "Option::is_none")]
                host: &'a Option<String>,
            },
            Browser {
                id: &'a str,
            },
            PluginBlock {
                id: &'a str,
                #[serde(skip_serializing_if = "Option::is_none")]
                host: &'a Option<String>,
            },
        }
        match self {
            FloatingSurfaceRef::Pane { id, host } => {
                KnownRef::Pane { id: *id, host }.serialize(serializer)
            }
            FloatingSurfaceRef::Browser { id } => KnownRef::Browser { id }.serialize(serializer),
            FloatingSurfaceRef::PluginBlock { id, host } => {
                KnownRef::PluginBlock { id, host }.serialize(serializer)
            }
            FloatingSurfaceRef::Unknown(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for FloatingSurfaceRef {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let Some(tag) = value
            .as_object()
            .and_then(|o| o.get("type"))
            .and_then(serde_json::Value::as_str)
        else {
            return Err(serde::de::Error::custom(
                "floating surface ref must be an object with a string \"type\" field",
            ));
        };
        match tag {
            "pane" | "browser" | "plugin_block" => {
                #[derive(Deserialize)]
                #[serde(tag = "type", rename_all = "snake_case")]
                enum Known {
                    Pane {
                        id: PaneId,
                        #[serde(default)]
                        host: Option<String>,
                    },
                    Browser {
                        id: String,
                    },
                    PluginBlock {
                        id: String,
                        #[serde(default)]
                        host: Option<String>,
                    },
                }
                let known: Known =
                    serde_json::from_value(value).map_err(serde::de::Error::custom)?;
                Ok(match known {
                    Known::Pane { id, host } => FloatingSurfaceRef::Pane { id, host },
                    Known::Browser { id } => FloatingSurfaceRef::Browser { id },
                    Known::PluginBlock { id, host } => FloatingSurfaceRef::PluginBlock { id, host },
                })
            }
            _ => Ok(FloatingSurfaceRef::Unknown(value)),
        }
    }
}

/// A full-pane plugin block surface lifted out of a tab's splits, shown as a card above them.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FloatingPluginBlock {
    pub id: String,
    pub plugin: String,
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<PaneId>,
    /// `[x, y, width, height]` as fractions of the tab's area, from its top left corner.
    pub frame: [f64; 4],
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub zoomed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub minimized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chip: Option<[f64; 2]>,
}

/// A browser preview surface lifted out of a tab's splits, shown as a card above them.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FloatingBrowser {
    pub id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Logical `[[remote]]` host for automatic `localhost` tunneling (`None` = local Mac).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Paired terminal/agent pane id for "Pick Element -> Send to Agent".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<PaneId>,
    /// Hide the browser address bar and toolbar chrome.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide_address_bar: bool,
    /// `[x, y, width, height]` as fractions of the tab's area, from its top left corner.
    pub frame: [f64; 4],
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub zoomed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub minimized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chip: Option<[f64; 2]>,
}

/// A pane lifted out of a tab's splits, shown as a card above them.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FloatingPane {
    pub id: PaneId,
    /// The `[[remote]]` host whose daemon runs the pane; `None` for this daemon's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// `[x, y, width, height]` as fractions of the tab's area, from its top left corner.
    pub frame: [f64; 4],
    /// Shown over the whole tab.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub zoomed: bool,
    /// `[cols, rows]`: its terminal's size in cells, for a card placed in cells
    /// ([`crate::FloatPlace::Cells`]). The app sizes the card to it whatever the tab's size (only
    /// its position follows `frame`), and lets it be smaller than a card made by hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cells: Option<[u16; 2]>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub minimized: bool,
    /// `[x, y]`: where its chip sits while minimized, dragged out of the row of chips: the
    /// chip's top left corner as fractions of the tab's area. `None` in the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chip: Option<[f64; 2]>,
}

impl TabLayout {
    /// This daemon's panes: the leaves of `root`, then the floating ones.
    pub fn panes(&self, out: &mut Vec<PaneId>) {
        self.root.panes(out);
        out.extend(
            self.floating
                .iter()
                .filter(|f| f.host.is_none())
                .map(|f| f.id),
        );
    }

    /// All browser surface IDs in this tab (tiled then floating).
    pub fn browser_ids(&self) -> Vec<&str> {
        let mut out = Vec::new();
        self.root.browsers(&mut out);
        out.extend(self.floating_browsers.iter().map(|b| b.id.as_str()));
        out
    }

    /// All plugin block surface IDs in this tab (tiled then floating).
    pub fn plugin_block_ids(&self) -> Vec<&str> {
        let mut out = Vec::new();
        self.root.plugin_blocks(&mut out);
        out.extend(self.floating_plugin_blocks.iter().map(|b| b.id.as_str()));
        out
    }
}

/// A tab the agent wall took agents from: its place among the window's tabs and how it looked.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct WallOrigin {
    pub index: usize,
    /// A pane of the tab before it (`None`: it was the first), which places it among tabs
    /// opened since; `index` when that pane is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PaneId>,
    pub tab: TabLayout,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LayoutNode {
    Pane {
        id: PaneId,
        /// The `[[remote]]` host whose daemon runs the pane; `None` for this daemon's.
        host: Option<String>,
    },
    Browser {
        id: String,
        url: String,
        title: Option<String>,
        /// Logical `[[remote]]` host for automatic `localhost` tunneling (`None` = local Mac).
        host: Option<String>,
        /// Paired terminal/agent pane id for "Pick Element -> Send to Agent".
        pane: Option<PaneId>,
        /// Hide the browser address bar and toolbar chrome.
        hide_address_bar: bool,
    },
    PluginBlock {
        id: String,
        plugin: String,
        kind: String,
        title: String,
        icon: Option<String>,
        /// Logical `[[remote]]` host whose daemon owns the plugin block (`None` = local).
        host: Option<String>,
        /// Associated terminal/agent pane id, if any.
        pane: Option<PaneId>,
    },
    Split {
        dir: SplitDir,
        /// Fraction of the space given to `first` (0..1).
        ratio: f64,
        first: Box<LayoutNode>,
        second: Box<LayoutNode>,
    },
    /// Forward-compatibility opaque wrapper preserving unrecognized node JSON verbatim.
    Unknown(serde_json::Value),
}

impl Serialize for LayoutNode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(tag = "type", rename_all = "lowercase")]
        enum KnownRef<'a> {
            Pane {
                id: PaneId,
                #[serde(skip_serializing_if = "Option::is_none")]
                host: &'a Option<String>,
            },
            Browser {
                id: &'a str,
                url: &'a str,
                #[serde(skip_serializing_if = "Option::is_none")]
                title: &'a Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                host: &'a Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                pane: &'a Option<PaneId>,
                #[serde(skip_serializing_if = "std::ops::Not::not")]
                hide_address_bar: bool,
            },
            #[serde(rename = "plugin_block")]
            PluginBlock {
                id: &'a str,
                plugin: &'a str,
                kind: &'a str,
                title: &'a str,
                #[serde(skip_serializing_if = "Option::is_none")]
                icon: &'a Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                host: &'a Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                pane: &'a Option<PaneId>,
            },
            Split {
                dir: SplitDir,
                ratio: f64,
                first: &'a LayoutNode,
                second: &'a LayoutNode,
            },
        }
        match self {
            LayoutNode::Pane { id, host } => KnownRef::Pane { id: *id, host }.serialize(serializer),
            LayoutNode::Browser {
                id,
                url,
                title,
                host,
                pane,
                hide_address_bar,
            } => KnownRef::Browser {
                id,
                url,
                title,
                host,
                pane,
                hide_address_bar: *hide_address_bar,
            }
            .serialize(serializer),
            LayoutNode::PluginBlock {
                id,
                plugin,
                kind,
                title,
                icon,
                host,
                pane,
            } => KnownRef::PluginBlock {
                id,
                plugin,
                kind,
                title,
                icon,
                host,
                pane,
            }
            .serialize(serializer),
            LayoutNode::Split {
                dir,
                ratio,
                first,
                second,
            } => KnownRef::Split {
                dir: *dir,
                ratio: *ratio,
                first,
                second,
            }
            .serialize(serializer),
            LayoutNode::Unknown(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for LayoutNode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let Some(tag) = value
            .as_object()
            .and_then(|o| o.get("type"))
            .and_then(serde_json::Value::as_str)
        else {
            return Err(serde::de::Error::custom(
                "layout node must be an object with a string \"type\" field",
            ));
        };
        match tag {
            "pane" | "browser" | "plugin_block" | "split" => {
                #[derive(Deserialize)]
                #[serde(tag = "type", rename_all = "lowercase")]
                enum Known {
                    Pane {
                        id: PaneId,
                        #[serde(default)]
                        host: Option<String>,
                    },
                    Browser {
                        id: String,
                        url: String,
                        #[serde(default)]
                        title: Option<String>,
                        #[serde(default)]
                        host: Option<String>,
                        #[serde(default)]
                        pane: Option<PaneId>,
                        #[serde(default)]
                        hide_address_bar: bool,
                    },
                    #[serde(rename = "plugin_block")]
                    PluginBlock {
                        id: String,
                        plugin: String,
                        kind: String,
                        #[serde(default)]
                        title: String,
                        #[serde(default)]
                        icon: Option<String>,
                        #[serde(default)]
                        host: Option<String>,
                        #[serde(default)]
                        pane: Option<PaneId>,
                    },
                    Split {
                        dir: SplitDir,
                        ratio: f64,
                        first: Box<LayoutNode>,
                        second: Box<LayoutNode>,
                    },
                }
                let known: Known =
                    serde_json::from_value(value).map_err(serde::de::Error::custom)?;
                Ok(match known {
                    Known::Pane { id, host } => LayoutNode::Pane { id, host },
                    Known::Browser {
                        id,
                        url,
                        title,
                        host,
                        pane,
                        hide_address_bar,
                    } => LayoutNode::Browser {
                        id,
                        url,
                        title,
                        host,
                        pane,
                        hide_address_bar,
                    },
                    Known::PluginBlock {
                        id,
                        plugin,
                        kind,
                        title,
                        icon,
                        host,
                        pane,
                    } => LayoutNode::PluginBlock {
                        id,
                        plugin,
                        kind,
                        title,
                        icon,
                        host,
                        pane,
                    },
                    Known::Split {
                        dir,
                        ratio,
                        first,
                        second,
                    } => LayoutNode::Split {
                        dir,
                        ratio,
                        first,
                        second,
                    },
                })
            }
            _ => Ok(LayoutNode::Unknown(value)),
        }
    }
}

/// `Right` puts the new pane to the right (a vertical divider), `Down` below.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SplitDir {
    Right,
    Down,
    Left,
    Up,
}

impl LayoutNode {
    /// A leaf for one of this daemon's panes.
    pub fn local(id: PaneId) -> Self {
        LayoutNode::Pane { id, host: None }
    }

    /// This daemon's panes (leaves without a host).
    pub fn panes(&self, out: &mut Vec<PaneId>) {
        match self {
            LayoutNode::Pane { id, host: None } => out.push(*id),
            LayoutNode::Pane { .. }
            | LayoutNode::Browser { .. }
            | LayoutNode::PluginBlock { .. }
            | LayoutNode::Unknown(_) => {}
            LayoutNode::Split { first, second, .. } => {
                first.panes(out);
                second.panes(out);
            }
        }
    }

    /// Every pane leaf as (host, id).
    pub fn leaves<'a>(&'a self, out: &mut Vec<(Option<&'a str>, PaneId)>) {
        match self {
            LayoutNode::Pane { id, host } => out.push((host.as_deref(), *id)),
            LayoutNode::Browser { .. }
            | LayoutNode::PluginBlock { .. }
            | LayoutNode::Unknown(_) => {}
            LayoutNode::Split { first, second, .. } => {
                first.leaves(out);
                second.leaves(out);
            }
        }
    }

    /// Every browser surface ID in this subtree.
    pub fn browsers<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            LayoutNode::Browser { id, .. } => out.push(id.as_str()),
            LayoutNode::Pane { .. }
            | LayoutNode::PluginBlock { .. }
            | LayoutNode::Unknown(_) => {}
            LayoutNode::Split { first, second, .. } => {
                first.browsers(out);
                second.browsers(out);
            }
        }
    }

    /// Whether `id` appears as a tiled browser surface in this subtree.
    pub fn contains_browser(&self, target: &str) -> bool {
        match self {
            LayoutNode::Browser { id, .. } => id == target,
            LayoutNode::Pane { .. }
            | LayoutNode::PluginBlock { .. }
            | LayoutNode::Unknown(_) => false,
            LayoutNode::Split { first, second, .. } => {
                first.contains_browser(target) || second.contains_browser(target)
            }
        }
    }

    /// Every plugin block surface ID in this subtree.
    pub fn plugin_blocks<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            LayoutNode::PluginBlock { id, .. } => out.push(id.as_str()),
            LayoutNode::Pane { .. }
            | LayoutNode::Browser { .. }
            | LayoutNode::Unknown(_) => {}
            LayoutNode::Split { first, second, .. } => {
                first.plugin_blocks(out);
                second.plugin_blocks(out);
            }
        }
    }

    /// Whether `id` appears as a tiled plugin block surface in this subtree.
    pub fn contains_plugin_block(&self, target: &str) -> bool {
        match self {
            LayoutNode::PluginBlock { id, .. } => id == target,
            LayoutNode::Pane { .. }
            | LayoutNode::Browser { .. }
            | LayoutNode::Unknown(_) => false,
            LayoutNode::Split { first, second, .. } => {
                first.contains_plugin_block(target) || second.contains_plugin_block(target)
            }
        }
    }

    /// Replace this daemon's pane ids according to `map`, dropping panes that map to `None`;
    /// remote leaves, browser surfaces, plugin blocks, and unknown future nodes stay. Returns
    /// `None` if the whole subtree disappears.
    pub fn remap(self, map: &dyn Fn(PaneId) -> Option<PaneId>) -> Option<LayoutNode> {
        match self {
            LayoutNode::Pane { id, host: None } => map(id).map(LayoutNode::local),
            remote @ LayoutNode::Pane { .. } => Some(remote),
            browser @ LayoutNode::Browser { .. } => Some(browser),
            block @ LayoutNode::PluginBlock { .. } => Some(block),
            other @ LayoutNode::Unknown(_) => Some(other),
            LayoutNode::Split {
                dir,
                ratio,
                first,
                second,
            } => match (first.remap(map), second.remap(map)) {
                (Some(a), Some(b)) => Some(LayoutNode::Split {
                    dir,
                    ratio,
                    first: Box::new(a),
                    second: Box::new(b),
                }),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            },
        }
    }

    fn retain_valid_browsers(self) -> Option<LayoutNode> {
        match self {
            pane @ LayoutNode::Pane { .. } => Some(pane),
            LayoutNode::Browser {
                id,
                url,
                title,
                host,
                pane,
                hide_address_bar,
            } => {
                crate::validate_browser_id(&id).ok()?;
                let normalized_url = crate::validate_browser_url(&url).ok()?;
                Some(LayoutNode::Browser {
                    id,
                    url: normalized_url,
                    title,
                    host,
                    pane,
                    hide_address_bar,
                })
            }
            LayoutNode::PluginBlock {
                id,
                plugin,
                kind,
                title,
                icon,
                host,
                pane,
            } => {
                validate_plugin_block_fields(
                    &id,
                    &plugin,
                    &kind,
                    &title,
                    icon.as_deref(),
                    host.as_deref(),
                )
                .ok()?;
                Some(LayoutNode::PluginBlock {
                    id,
                    plugin,
                    kind,
                    title,
                    icon,
                    host,
                    pane,
                })
            }
            other @ LayoutNode::Unknown(_) => Some(other),
            LayoutNode::Split {
                dir,
                ratio,
                first,
                second,
            } => match (
                first.retain_valid_browsers(),
                second.retain_valid_browsers(),
            ) {
                (Some(a), Some(b)) => Some(LayoutNode::Split {
                    dir,
                    ratio,
                    first: Box::new(a),
                    second: Box::new(b),
                }),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            },
        }
    }
}

impl Layout {
    /// The tab showing this daemon's `pane`, in a window, a workspace or the quick terminal.
    pub fn tab_of(&self, pane: PaneId) -> Option<&TabLayout> {
        let tabs = self.windows.iter().flat_map(|w| &w.tabs);
        let mut tabs = tabs
            .chain(self.workspaces.iter().flat_map(|w| &w.tabs))
            .chain(&self.quick);
        tabs.find(|t| {
            let mut panes = Vec::new();
            t.panes(&mut panes);
            panes.contains(&pane)
        })
    }

    /// This daemon's panes (remote leaves are left out).
    pub fn panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        let tabs = self.windows.iter().flat_map(|w| &w.tabs);
        let tabs = tabs.chain(self.workspaces.iter().flat_map(|w| &w.tabs));
        for t in tabs.chain(&self.quick) {
            t.panes(&mut out);
        }
        out
    }

    /// Drop this daemon's panes for which `keep` returns false (remote leaves stay), removing
    /// empty tabs, windows and workspaces (a workspace stays while it has tabs or a window
    /// shows it).
    pub fn retain_panes(&mut self, keep: &dyn Fn(PaneId) -> bool) {
        for w in &mut self.windows {
            w.tabs = retain_tabs(std::mem::take(&mut w.tabs), keep);
            if w.selected_tab >= w.tabs.len() {
                w.selected_tab = w.tabs.len().saturating_sub(1);
            }
        }
        self.windows.retain(|w| !w.tabs.is_empty());
        for ws in &mut self.workspaces {
            ws.tabs = retain_tabs(std::mem::take(&mut ws.tabs), keep);
            if ws.selected_tab >= ws.tabs.len() {
                ws.selected_tab = ws.tabs.len().saturating_sub(1);
            }
        }
        let shown: Vec<u64> = self.windows.iter().map(|w| w.workspace).collect();
        self.workspaces
            .retain(|ws| !ws.tabs.is_empty() || shown.contains(&ws.id));
        self.quick = retain_tabs(self.quick.take().into_iter().collect(), keep).pop();
    }

    /// Returns a projection omitting plugin block leaves, floating plugin blocks, and
    /// unknown future nodes so clients without [`crate::CAP_PLUGIN_BLOCK_LAYOUT`] can decode it.
    pub fn project_legacy_plugin_blocks(&self) -> Layout {
        self.project_filtered(true, true)
    }

    /// Returns a projection omitting recognized plugin blocks while keeping opaque unknown
    /// future nodes and unknown `floating_order` references intact.
    pub fn project_without_plugin_blocks(&self) -> Layout {
        self.project_filtered(true, false)
    }

    /// Returns a projection omitting only opaque unknown future nodes and unknown
    /// `floating_order` references while keeping recognized plugin blocks intact.
    pub fn project_without_unknown_nodes(&self) -> Layout {
        self.project_filtered(false, true)
    }

    fn project_filtered(&self, strip_blocks: bool, strip_unknown: bool) -> Layout {
        fn strip_node(
            node: &LayoutNode,
            strip_blocks: bool,
            strip_unknown: bool,
        ) -> Option<LayoutNode> {
            match node {
                LayoutNode::PluginBlock { .. } if strip_blocks => None,
                LayoutNode::Unknown(_) if strip_unknown => None,
                p @ LayoutNode::Pane { .. } => Some(p.clone()),
                b @ LayoutNode::Browser { .. } => Some(b.clone()),
                pb @ LayoutNode::PluginBlock { .. } => Some(pb.clone()),
                u @ LayoutNode::Unknown(_) => Some(u.clone()),
                LayoutNode::Split {
                    dir,
                    ratio,
                    first,
                    second,
                } => match (
                    strip_node(first, strip_blocks, strip_unknown),
                    strip_node(second, strip_blocks, strip_unknown),
                ) {
                    (Some(a), Some(b)) => Some(LayoutNode::Split {
                        dir: *dir,
                        ratio: *ratio,
                        first: Box::new(a),
                        second: Box::new(b),
                    }),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                },
            }
        }
        fn strip_tab(t: &TabLayout, strip_blocks: bool, strip_unknown: bool) -> Option<TabLayout> {
            let mut out = t.clone();
            if strip_blocks {
                out.floating_plugin_blocks.clear();
                out.focused_plugin_block = None;
                out.focused_plugin_block_host = None;
                out.zoomed_plugin_block = None;
                out.zoomed_plugin_block_host = None;
            }
            out.floating_order.retain(|r| match r {
                FloatingSurfaceRef::PluginBlock { .. } => !strip_blocks,
                FloatingSurfaceRef::Unknown(_) => !strip_unknown,
                FloatingSurfaceRef::Pane { .. } | FloatingSurfaceRef::Browser { .. } => true,
            });
            let (root, promoted_block) = match strip_node(&out.root, strip_blocks, strip_unknown) {
                Some(r) => (r, None),
                None => promote_frontmost_floating(&mut out)?,
            };
            out.root = root;
            repair_tab_refs(&mut out, promoted_block);
            out.wall = out.wall.take().map(|origins| {
                origins
                    .into_iter()
                    .filter_map(|o| {
                        let tab = strip_tab(&o.tab, strip_blocks, strip_unknown)?;
                        Some(WallOrigin { tab, ..o })
                    })
                    .collect()
            });
            Some(out)
        }
        fn strip_tabs_with_selected(
            tabs: &[TabLayout],
            selected: usize,
            strip_blocks: bool,
            strip_unknown: bool,
        ) -> (Vec<TabLayout>, usize) {
            let mut out = Vec::new();
            let mut new_selected = None;
            let mut kept_before = 0usize;
            for (idx, t) in tabs.iter().enumerate() {
                if let Some(filtered) = strip_tab(t, strip_blocks, strip_unknown) {
                    if idx < selected {
                        kept_before += 1;
                    } else if idx == selected {
                        new_selected = Some(out.len());
                    }
                    out.push(filtered);
                }
            }
            let selected = if out.is_empty() {
                0
            } else {
                new_selected.unwrap_or_else(|| kept_before.min(out.len() - 1))
            };
            (out, selected)
        }
        let mut out = self.clone();
        for w in &mut out.windows {
            let (tabs, selected) =
                strip_tabs_with_selected(&w.tabs, w.selected_tab, strip_blocks, strip_unknown);
            w.tabs = tabs;
            w.selected_tab = selected;
        }
        out.windows.retain(|w| !w.tabs.is_empty());
        for ws in &mut out.workspaces {
            let (tabs, selected) =
                strip_tabs_with_selected(&ws.tabs, ws.selected_tab, strip_blocks, strip_unknown);
            ws.tabs = tabs;
            ws.selected_tab = selected;
        }
        let shown: Vec<u64> = out.windows.iter().map(|w| w.workspace).collect();
        out.workspaces
            .retain(|ws| !ws.tabs.is_empty() || shown.contains(&ws.id));
        out.quick = out
            .quick
            .take()
            .and_then(|q| strip_tab(&q, strip_blocks, strip_unknown));
        out
    }

    /// Returns true if any tab contains a plugin block surface or floating plugin block ref.
    pub fn has_plugin_blocks(&self) -> bool {
        fn check_node(node: &LayoutNode) -> bool {
            match node {
                LayoutNode::PluginBlock { .. } => true,
                LayoutNode::Pane { .. } | LayoutNode::Browser { .. } | LayoutNode::Unknown(_) => {
                    false
                }
                LayoutNode::Split { first, second, .. } => check_node(first) || check_node(second),
            }
        }
        fn check_tab(tab: &TabLayout) -> bool {
            !tab.floating_plugin_blocks.is_empty()
                || tab
                    .floating_order
                    .iter()
                    .any(|r| matches!(r, FloatingSurfaceRef::PluginBlock { .. }))
                || check_node(&tab.root)
                || tab
                    .wall
                    .as_ref()
                    .is_some_and(|origins| origins.iter().any(|o| check_tab(&o.tab)))
        }
        self.windows.iter().flat_map(|w| &w.tabs).any(check_tab)
            || self.workspaces.iter().flat_map(|w| &w.tabs).any(check_tab)
            || self.quick.as_ref().is_some_and(check_tab)
    }

    /// Returns true if any tab contains an opaque unknown future node or floating ref.
    pub fn has_unknown_nodes(&self) -> bool {
        fn check_node(node: &LayoutNode) -> bool {
            match node {
                LayoutNode::Unknown(_) => true,
                LayoutNode::Pane { .. }
                | LayoutNode::Browser { .. }
                | LayoutNode::PluginBlock { .. } => false,
                LayoutNode::Split { first, second, .. } => check_node(first) || check_node(second),
            }
        }
        fn check_tab(tab: &TabLayout) -> bool {
            tab.floating_order
                .iter()
                .any(|r| matches!(r, FloatingSurfaceRef::Unknown(_)))
                || check_node(&tab.root)
                || tab
                    .wall
                    .as_ref()
                    .is_some_and(|origins| origins.iter().any(|o| check_tab(&o.tab)))
        }
        self.windows.iter().flat_map(|w| &w.tabs).any(check_tab)
            || self.workspaces.iter().flat_map(|w| &w.tabs).any(check_tab)
            || self.quick.as_ref().is_some_and(check_tab)
    }

    /// Returns true if any tab contains a plugin block or opaque unknown future node.
    pub fn has_non_legacy_surfaces(&self) -> bool {
        self.has_plugin_blocks() || self.has_unknown_nodes()
    }

    /// Validates every browser and plugin block surface in the layout (rejecting invalid IDs,
    /// frames, non-`http`/`https` URLs, or malformed plugin block metadata).
    pub fn validate_browsers(&self) -> Result<(), String> {
        fn check_node(node: &LayoutNode) -> Result<(), String> {
            match node {
                LayoutNode::Pane { .. } | LayoutNode::Unknown(_) => Ok(()),
                LayoutNode::Browser { id, url, .. } => {
                    crate::validate_browser_id(id)?;
                    crate::validate_browser_url(url)?;
                    Ok(())
                }
                LayoutNode::PluginBlock {
                    id,
                    plugin,
                    kind,
                    title,
                    icon,
                    host,
                    ..
                } => validate_plugin_block_fields(
                    id,
                    plugin,
                    kind,
                    title,
                    icon.as_deref(),
                    host.as_deref(),
                ),
                LayoutNode::Split { first, second, .. } => {
                    check_node(first)?;
                    check_node(second)
                }
            }
        }
        fn check_tab(tab: &TabLayout) -> Result<(), String> {
            check_node(&tab.root)?;
            for b in &tab.floating_browsers {
                crate::validate_browser_id(&b.id)?;
                crate::validate_browser_url(&b.url)?;
                if !valid_browser_frame(b.frame, b.chip) {
                    return Err("floating browsers need positive finite frame sizes and finite chip coordinates".into());
                }
            }
            for b in &tab.floating_plugin_blocks {
                validate_plugin_block_fields(
                    &b.id,
                    &b.plugin,
                    &b.kind,
                    &b.title,
                    b.icon.as_deref(),
                    b.host.as_deref(),
                )?;
                if !valid_floating_frame(b.frame, b.chip) {
                    return Err("floating plugin blocks need frame fractions in 0..=1".into());
                }
            }
            if let Some(origins) = &tab.wall {
                for o in origins {
                    check_tab(&o.tab)?;
                }
            }
            Ok(())
        }
        for w in &self.windows {
            for t in &w.tabs {
                check_tab(t)?;
            }
        }
        for ws in &self.workspaces {
            for t in &ws.tabs {
                check_tab(t)?;
            }
        }
        if let Some(q) = &self.quick {
            check_tab(q)?;
        }
        Ok(())
    }

    /// Removes any browser surface with an invalid ID, invalid frame, or invalid/non-`http`/`https`
    /// URL (and drops tabs that become empty).
    pub fn sanitize_browsers(&mut self) {
        for w in &mut self.windows {
            w.tabs = sanitize_browser_tabs(std::mem::take(&mut w.tabs));
            if w.selected_tab >= w.tabs.len() {
                w.selected_tab = w.tabs.len().saturating_sub(1);
            }
        }
        self.windows.retain(|w| !w.tabs.is_empty());
        for ws in &mut self.workspaces {
            ws.tabs = sanitize_browser_tabs(std::mem::take(&mut ws.tabs));
            if ws.selected_tab >= ws.tabs.len() {
                ws.selected_tab = ws.tabs.len().saturating_sub(1);
            }
        }
        let shown: Vec<u64> = self.windows.iter().map(|w| w.workspace).collect();
        self.workspaces
            .retain(|ws| !ws.tabs.is_empty() || shown.contains(&ws.id));
        self.quick = sanitize_browser_tabs(self.quick.take().into_iter().collect()).pop();
    }
}

pub(crate) fn validate_plugin_block_fields(
    id: &str,
    plugin: &str,
    kind: &str,
    title: &str,
    icon: Option<&str>,
    host: Option<&str>,
) -> Result<(), String> {
    crate::ext::validate_widget_id(id)?;
    crate::ext::validate_widget_text(plugin, 128, false, "layout.plugin_block.plugin")?;
    if plugin.is_empty() {
        return Err("layout.plugin_block.plugin must not be empty".into());
    }
    crate::ext::validate_widget_id(kind)?;
    if !title.is_empty() {
        crate::ext::validate_widget_text(
            title,
            crate::ext::WIDGET_MAX_TITLE_BYTES,
            false,
            "layout.plugin_block.title",
        )?;
    }
    if let Some(icon) = icon {
        crate::ext::validate_widget_icon(icon)?;
    }
    if let Some(host) = host {
        if host.is_empty() {
            return Err("layout.plugin_block.host must not be empty".into());
        }
        crate::ext::validate_widget_text(host, 253, false, "layout.plugin_block.host")?;
    }
    Ok(())
}

/// Validates normalized `[x, y, width, height]` floating card fractions and optional `[x, y]`
/// minimized chip coordinates against `0.0..=1.0`, requiring positive width and height.
pub(crate) fn valid_floating_frame(frame: [f64; 4], chip: Option<[f64; 2]>) -> bool {
    let [_, _, w, h] = frame;
    frame.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v))
        && w > 0.0
        && h > 0.0
        && chip.is_none_or(|c| c.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)))
}

/// Validates floating browser geometry matching legacy daemon rules: all frame and chip
/// coordinates must be finite, and frame width/height must be strictly positive.
pub(crate) fn valid_browser_frame(frame: [f64; 4], chip: Option<[f64; 2]>) -> bool {
    let [_, _, w, h] = frame;
    frame.iter().all(|v| v.is_finite())
        && w > 0.0
        && h > 0.0
        && chip.is_none_or(|c| c.iter().all(|v| v.is_finite()))
}

fn valid_floating_plugin_block(b: &FloatingPluginBlock) -> bool {
    if validate_plugin_block_fields(
        &b.id,
        &b.plugin,
        &b.kind,
        &b.title,
        b.icon.as_deref(),
        b.host.as_deref(),
    )
    .is_err()
    {
        return false;
    }
    valid_floating_frame(b.frame, b.chip)
}

fn valid_floating_browser(b: &mut FloatingBrowser) -> bool {
    if crate::validate_browser_id(&b.id).is_err() {
        return false;
    }
    let Ok(normalized) = crate::validate_browser_url(&b.url) else {
        return false;
    };
    b.url = normalized;
    valid_browser_frame(b.frame, b.chip)
}

fn floating_ref_matches_block(r: &FloatingSurfaceRef, id: &str, host: Option<&str>) -> bool {
    matches!(r, FloatingSurfaceRef::PluginBlock { id: rid, host: rhost } if rid == id && rhost.as_deref() == host)
}

type PromotedBlock = (String, Option<String>);

fn promote_frontmost_floating(t: &mut TabLayout) -> Option<(LayoutNode, Option<PromotedBlock>)> {
    // Walk explicit cross-type stack order back-to-front without consuming opaque unknown entries.
    for idx in (0..t.floating_order.len()).rev() {
        let promoted = match &t.floating_order[idx] {
            FloatingSurfaceRef::Pane { id, host } => {
                if let Some(pos) = t
                    .floating
                    .iter()
                    .rposition(|f| f.id == *id && f.host == *host)
                {
                    let f = t.floating.remove(pos);
                    Some((LayoutNode::Pane { id: f.id, host: f.host }, None))
                } else {
                    None
                }
            }
            FloatingSurfaceRef::Browser { id } => {
                if let Some(pos) = t.floating_browsers.iter().rposition(|b| b.id == *id) {
                    let b = t.floating_browsers.remove(pos);
                    Some((
                        LayoutNode::Browser {
                            id: b.id,
                            url: b.url,
                            title: b.title,
                            host: b.host,
                            pane: b.pane,
                            hide_address_bar: b.hide_address_bar,
                        },
                        None,
                    ))
                } else {
                    None
                }
            }
            FloatingSurfaceRef::PluginBlock { id, host } => {
                if let Some(pos) = t
                    .floating_plugin_blocks
                    .iter()
                    .rposition(|pb| pb.id == *id && pb.host == *host)
                {
                    let pb = t.floating_plugin_blocks.remove(pos);
                    let promoted = Some((pb.id.clone(), pb.host.clone()));
                    Some((
                        LayoutNode::PluginBlock {
                            id: pb.id,
                            plugin: pb.plugin,
                            kind: pb.kind,
                            title: pb.title,
                            icon: pb.icon,
                            host: pb.host,
                            pane: pb.pane,
                        },
                        promoted,
                    ))
                } else {
                    None
                }
            }
            FloatingSurfaceRef::Unknown(_) => None,
        };
        if let Some(result) = promoted {
            t.floating_order.remove(idx);
            return Some(result);
        }
    }
    // Fallback for legacy layouts without `floating_order`.
    if let Some(f) = t.floating.pop() {
        Some((LayoutNode::Pane { id: f.id, host: f.host }, None))
    } else if let Some(b) = t.floating_browsers.pop() {
        Some((
            LayoutNode::Browser {
                id: b.id,
                url: b.url,
                title: b.title,
                host: b.host,
                pane: b.pane,
                hide_address_bar: b.hide_address_bar,
            },
            None,
        ))
    } else {
        let pb = t.floating_plugin_blocks.pop()?;
        let promoted = Some((pb.id.clone(), pb.host.clone()));
        Some((
            LayoutNode::PluginBlock {
                id: pb.id,
                plugin: pb.plugin,
                kind: pb.kind,
                title: pb.title,
                icon: pb.icon,
                host: pb.host,
                pane: pb.pane,
            },
            promoted,
        ))
    }
}

fn collect_tiled_plugin_blocks<'a>(
    node: &'a LayoutNode,
    out: &mut Vec<(&'a str, Option<&'a str>)>,
) {
    match node {
        LayoutNode::PluginBlock { id, host, .. } => out.push((id.as_str(), host.as_deref())),
        LayoutNode::Pane { .. } | LayoutNode::Browser { .. } | LayoutNode::Unknown(_) => {}
        LayoutNode::Split { first, second, .. } => {
            collect_tiled_plugin_blocks(first, out);
            collect_tiled_plugin_blocks(second, out);
        }
    }
}

fn repair_tab_refs(t: &mut TabLayout, promoted_block: Option<(String, Option<String>)>) {
    t.floating_order.retain(|r| match r {
        FloatingSurfaceRef::Pane { id, host } => {
            t.floating.iter().any(|f| f.id == *id && f.host == *host)
        }
        FloatingSurfaceRef::Browser { id } => t.floating_browsers.iter().any(|b| b.id == *id),
        FloatingSurfaceRef::PluginBlock { id, host } => t
            .floating_plugin_blocks
            .iter()
            .any(|b| floating_ref_matches_block(r, &b.id, b.host.as_deref()) && b.id == *id && b.host == *host),
        FloatingSurfaceRef::Unknown(_) => true,
    });
    let mut leaves = Vec::new();
    t.root.leaves(&mut leaves);
    let tiled: Vec<PaneId> = leaves.iter().map(|(_, id)| *id).collect();
    if !tiled.contains(&t.focused) && !t.floating.iter().any(|f| f.id == t.focused) {
        t.focused = tiled.first().copied().unwrap_or(0);
    }
    if t.zoomed.is_some_and(|z| !tiled.contains(&z)) {
        t.zoomed = None;
    }
    let mut tiled_browsers = Vec::new();
    t.root.browsers(&mut tiled_browsers);
    if let Some(fb) = t.focused_browser.as_deref()
        && !tiled_browsers.contains(&fb)
        && !t.floating_browsers.iter().any(|b| b.id == fb)
    {
        t.focused_browser = None;
    }
    if let Some(zb) = t.zoomed_browser.as_deref()
        && !tiled_browsers.contains(&zb)
    {
        t.zoomed_browser = None;
    }
    let mut tiled_blocks = Vec::new();
    collect_tiled_plugin_blocks(&t.root, &mut tiled_blocks);
    if let Some(fpb) = t.focused_plugin_block.as_deref() {
        let host = t.focused_plugin_block_host.as_deref();
        let matches_host = |h: Option<&str>| host.is_none() || h == host;
        let in_tiled = tiled_blocks.iter().any(|(id, h)| *id == fpb && matches_host(*h));
        let in_floating = t
            .floating_plugin_blocks
            .iter()
            .any(|b| b.id == fpb && matches_host(b.host.as_deref()));
        if !in_tiled && !in_floating {
            t.focused_plugin_block = None;
            t.focused_plugin_block_host = None;
        }
    } else {
        t.focused_plugin_block_host = None;
    }
    if t.focused_plugin_block.is_none()
        && t.focused_browser.is_none()
        && let Some((id, host)) = promoted_block
    {
        t.focused_plugin_block = Some(id);
        t.focused_plugin_block_host = host;
    }
    if let Some(zpb) = t.zoomed_plugin_block.as_deref() {
        let host = t.zoomed_plugin_block_host.as_deref();
        let matches_host = |h: Option<&str>| host.is_none() || h == host;
        if !tiled_blocks.iter().any(|(id, h)| *id == zpb && matches_host(*h)) {
            t.zoomed_plugin_block = None;
            t.zoomed_plugin_block_host = None;
        }
    } else {
        t.zoomed_plugin_block_host = None;
    }
    t.floating_hidden &= !(t.floating.is_empty()
        && t.floating_browsers.is_empty()
        && t.floating_plugin_blocks.is_empty());
}

fn sanitize_browser_tabs(tabs: Vec<TabLayout>) -> Vec<TabLayout> {
    tabs.into_iter()
        .filter_map(|mut t| {
            t.floating_browsers.retain_mut(valid_floating_browser);
            t.floating_plugin_blocks.retain(valid_floating_plugin_block);
            let old_root = std::mem::replace(&mut t.root, LayoutNode::local(0));
            let (root, promoted_block) = match old_root.retain_valid_browsers() {
                Some(root) => (root, None),
                None => promote_frontmost_floating(&mut t)?,
            };
            t.root = root;
            repair_tab_refs(&mut t, promoted_block);
            t.wall = t.wall.take().map(|origins| {
                origins
                    .into_iter()
                    .filter_map(|o| {
                        let tab = sanitize_browser_tabs(vec![o.tab]).pop()?;
                        Some(WallOrigin { tab, ..o })
                    })
                    .collect()
            });
            Some(t)
        })
        .collect()
}

fn retain_tabs(tabs: Vec<TabLayout>, keep: &dyn Fn(PaneId) -> bool) -> Vec<TabLayout> {
    tabs.into_iter()
        .filter_map(|mut t| {
            t.floating.retain(|f| f.host.is_some() || keep(f.id));
            let old_root = std::mem::replace(&mut t.root, LayoutNode::local(0));
            let (root, promoted_block) = match old_root.remap(&|id| keep(id).then_some(id)) {
                Some(root) => (root, None),
                // The splits are gone: the frontmost surviving floating card takes their place.
                None => promote_frontmost_floating(&mut t)?,
            };
            t.root = root;
            repair_tab_refs(&mut t, promoted_block);
            t.wall = t.wall.take().map(|origins| {
                origins
                    .into_iter()
                    .filter_map(|o| {
                        let tab = retain_tabs(vec![o.tab], keep).pop()?;
                        Some(WallOrigin { tab, ..o })
                    })
                    .collect()
            });
            Some(t)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Layout {
        Layout {
            windows: vec![WindowLayout {
                frame: Some([0.0, 0.0, 800.0, 600.0]),
                tabs: vec![
                    TabLayout {
                        title: None,
                        root: LayoutNode::Split {
                            dir: SplitDir::Right,
                            ratio: 0.5,
                            first: Box::new(LayoutNode::local(1)),
                            second: Box::new(LayoutNode::local(2)),
                        },
                        focused: 2,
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
                    },
                    TabLayout {
                        title: Some("logs".into()),
                        root: LayoutNode::local(3),
                        focused: 3,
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
                    },
                ],
                selected_tab: 1,
                fullscreen: false,
                workspace: 1,
            }],
            workspaces: vec![
                Workspace {
                    id: 1,
                    name: "shown".into(),
                    ..Default::default()
                },
                Workspace {
                    id: 2,
                    name: "hidden".into(),
                    last_active: 10,
                    tabs: vec![TabLayout {
                        title: None,
                        root: LayoutNode::local(4),
                        focused: 4,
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
                    }],
                    selected_tab: 0,
                    host: None,
                },
            ],
            quick: Some(TabLayout {
                title: None,
                root: LayoutNode::local(5),
                focused: 5,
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
            }),
        }
    }

    #[test]
    fn hidden_workspaces_hold_panes() {
        let mut l = sample();
        assert_eq!(l.panes(), vec![1, 2, 3, 4, 5]);
        // The hidden workspace goes with its last pane; the shown one stays with its window.
        l.retain_panes(&|id| id != 4);
        assert_eq!(l.workspaces.len(), 1);
        assert_eq!(l.workspaces[0].id, 1);
        l.retain_panes(&|_| false);
        assert!(l.windows.is_empty() && l.workspaces.is_empty());
        // Older layouts without workspaces or a quick terminal still parse.
        let old: Layout = serde_json::from_str(r#"{"windows":[]}"#).unwrap();
        assert!(old.workspaces.is_empty() && old.quick.is_none());
    }

    #[test]
    fn json_shape() {
        let json = serde_json::to_string(&sample()).unwrap();
        assert!(json.contains(r#""type":"split""#));
        assert!(json.contains(r#""dir":"right""#));
        let back: Layout = serde_json::from_str(&json).unwrap();
        assert_eq!(back, sample());
    }

    #[test]
    fn retain_collapses_splits() {
        let mut l = sample();
        l.retain_panes(&|id| id != 2);
        assert_eq!(l.windows[0].tabs[0].root, LayoutNode::local(1));
        assert_eq!(l.windows[0].tabs[0].focused, 1);
        l.retain_panes(&|id| id == 1);
        assert_eq!(l.windows[0].tabs.len(), 1);
        assert_eq!(l.windows[0].selected_tab, 0);
        l.retain_panes(&|_| false);
        assert!(l.windows.is_empty());
    }

    #[test]
    fn retain_drops_ended_quick_terminal() {
        let mut l = sample();
        l.retain_panes(&|id| id != 1);
        assert_eq!(l.quick.as_ref().unwrap().focused, 5);
        l.retain_panes(&|id| id != 5);
        assert!(l.quick.is_none());
        let json = serde_json::to_string(&l).unwrap();
        assert!(!json.contains("quick"));
    }

    #[test]
    fn remote_leaves_survive_local_pruning() {
        let remote = |id| LayoutNode::Pane {
            id,
            host: Some("devbox".into()),
        };
        let mut l = sample();
        // Remote pane 1 collides with local pane 1; both live in their own tabs.
        l.windows[0].tabs.push(TabLayout {
            title: None,
            root: LayoutNode::Split {
                dir: SplitDir::Down,
                ratio: 0.5,
                first: Box::new(remote(1)),
                second: Box::new(remote(7)),
            },
            focused: 7,
            zoomed: None,
            handoff: Some("agent/quiet-otter".into()),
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
        });
        l.workspaces[0].host = Some("devbox".into());
        let json = serde_json::to_string(&l).unwrap();
        assert!(json.contains(r#"{"type":"pane","id":1,"host":"devbox"}"#));
        assert!(
            json.contains(r#"{"type":"pane","id":1}"#),
            "local leaves have no host"
        );
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);
        // Only local panes count, and only they are pruned.
        assert_eq!(l.panes(), vec![1, 2, 3, 4, 5]);
        l.retain_panes(&|_| false);
        assert_eq!(l.windows.len(), 1);
        let tab = &l.windows[0].tabs[0];
        let mut leaves = Vec::new();
        tab.root.leaves(&mut leaves);
        assert_eq!(leaves, vec![(Some("devbox"), 1), (Some("devbox"), 7)]);
        assert_eq!(tab.focused, 7);
        assert_eq!(tab.handoff.as_deref(), Some("agent/quiet-otter"));
        assert_eq!(l.workspaces[0].host.as_deref(), Some("devbox"));
    }

    #[test]
    fn wall_keeps_its_origins() {
        let tab = |root: LayoutNode, focused| TabLayout {
            title: None,
            root,
            focused,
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
        let split = |a, b| LayoutNode::Split {
            dir: SplitDir::Down,
            ratio: 0.3,
            first: Box::new(LayoutNode::local(a)),
            second: Box::new(LayoutNode::local(b)),
        };
        let mut l = sample();
        // Agents 6 and 8 left a tab of their own and a tab where shell 7 stayed.
        let mut wall = tab(split(6, 8), 6);
        wall.title = Some("Agents".into());
        wall.wall = Some(vec![
            WallOrigin {
                index: 2,
                after: Some(3),
                tab: tab(LayoutNode::local(6), 6),
            },
            WallOrigin {
                index: 3,
                after: Some(6),
                tab: tab(split(7, 8), 8),
            },
        ]);
        l.windows[0].tabs.push(wall);
        l.windows[0].tabs.push(tab(LayoutNode::local(7), 7));
        let json = serde_json::to_string(&l).unwrap();
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);
        // A tab without a wall says nothing of one, and older layouts have none.
        assert_eq!(json.matches(r#""wall""#).count(), 1);
        // Agent 6 ended: its tab has nothing to come back to; 8 still goes back next to 7.
        l.retain_panes(&|id| id != 6);
        let origins = l.windows[0].tabs[2].wall.as_ref().unwrap();
        assert_eq!(origins.len(), 1);
        assert_eq!((origins[0].index, origins[0].after), (3, Some(6)));
        assert_eq!(origins[0].tab.root, split(7, 8));
    }

    #[test]
    fn floating_panes_belong_to_their_tab() {
        let card = |id, host: Option<&str>| FloatingPane {
            id,
            host: host.map(Into::into),
            frame: [0.2, 0.2, 0.5, 0.5],
            zoomed: false,
            cells: None,
            minimized: false,
            chip: None,
        };
        let mut l = sample();
        // A tab without floating panes says nothing of them, and older layouts have none.
        let json = serde_json::to_string(&l).unwrap();
        assert!(!json.contains("floating"));
        let tab = &mut l.windows[0].tabs[1];
        tab.floating = vec![card(6, None), card(9, Some("devbox"))];
        tab.focused = 6;
        let json = serde_json::to_string(&l).unwrap();
        assert!(json.contains(r#""floating":[{"id":6,"frame":[0.2,0.2,0.5,0.5]}"#));
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);
        // Only local floating panes count, after the tab's splits.
        assert_eq!(l.panes(), vec![1, 2, 3, 6, 4, 5]);
        // A focused floating pane stays focused while it lives.
        l.retain_panes(&|id| id != 1);
        assert_eq!(l.windows[0].tabs[1].focused, 6);
        l.retain_panes(&|id| id != 6);
        let tab = &l.windows[0].tabs[1];
        assert_eq!(tab.focused, 3);
        assert_eq!(tab.floating, vec![card(9, Some("devbox"))]);
    }

    #[test]
    fn a_minimized_floating_pane_stays_minimized() {
        let mut l = sample();
        l.windows[0].tabs[1].floating = vec![FloatingPane {
            id: 6,
            host: None,
            frame: [0.2, 0.2, 0.5, 0.5],
            zoomed: false,
            cells: None,
            minimized: true,
            chip: None,
        }];
        let json = serde_json::to_string(&l).unwrap();
        assert!(
            json.contains(r#""floating":[{"id":6,"frame":[0.2,0.2,0.5,0.5],"minimized":true}"#)
        );
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);
        let older = json.replace(r#","minimized":true"#, "");
        let read = serde_json::from_str::<Layout>(&older).unwrap();
        assert!(!read.windows[0].tabs[1].floating[0].minimized);
    }

    #[test]
    fn a_minimized_pane_keeps_where_its_chip_was_dragged() {
        let mut l = sample();
        l.windows[0].tabs[1].floating = vec![FloatingPane {
            id: 6,
            host: None,
            frame: [0.2, 0.2, 0.5, 0.5],
            zoomed: false,
            cells: None,
            minimized: true,
            chip: Some([0.25, 0.75]),
        }];
        let json = serde_json::to_string(&l).unwrap();
        assert!(json.contains(r#""minimized":true,"chip":[0.25,0.75]}"#));
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);
        let older = json.replace(r#","chip":[0.25,0.75]"#, "");
        let read = serde_json::from_str::<Layout>(&older).unwrap();
        assert_eq!(read.windows[0].tabs[1].floating[0].chip, None);
    }

    #[test]
    fn hidden_floating_panes_stay_hidden_while_there_are_any() {
        let card = |id| FloatingPane {
            id,
            host: None,
            frame: [0.2, 0.2, 0.5, 0.5],
            zoomed: false,
            cells: None,
            minimized: false,
            chip: None,
        };
        let mut l = sample();
        let tab = &mut l.windows[0].tabs[1];
        tab.floating = vec![card(6), card(7)];
        tab.floating_hidden = true;
        let json = serde_json::to_string(&l).unwrap();
        assert!(json.contains(r#""floating_hidden":true"#));
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);
        l.retain_panes(&|id| id != 6);
        assert!(l.windows[0].tabs[1].floating_hidden);
        // The last one gone: a new floating pane shows.
        l.retain_panes(&|id| id != 7);
        assert!(!l.windows[0].tabs[1].floating_hidden);
        assert!(!serde_json::to_string(&l).unwrap().contains("floating"));
    }

    #[test]
    fn a_pin_stays_with_its_tab() {
        let mut l = sample();
        assert!(!serde_json::to_string(&l).unwrap().contains("pinned"));
        l.windows[0].tabs[0].pinned = true;
        l.workspaces[1].tabs[0].pinned = true;
        let json = serde_json::to_string(&l).unwrap();
        assert_eq!(json.matches(r#""pinned":true"#).count(), 2);
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);
        l.retain_panes(&|id| id != 2);
        assert!(l.windows[0].tabs[0].pinned && l.workspaces[1].tabs[0].pinned);
        assert!(!l.windows[0].tabs[1].pinned);
        let old: TabLayout =
            serde_json::from_str(r#"{"root":{"type":"pane","id":1},"focused":1}"#).unwrap();
        assert!(!old.pinned);
        assert!(!old.muted);
        assert!(!old.unread);
    }

    #[test]
    fn tab_layout_codes_muted_and_unread() {
        let mut l = sample();
        l.windows[0].tabs[0].muted = true;
        l.windows[0].tabs[0].unread = true;
        l.workspaces[1].tabs[0].muted = true;
        let json = serde_json::to_string(&l).unwrap();
        assert_eq!(json.matches(r#""muted":true"#).count(), 2);
        assert_eq!(json.matches(r#""unread":true"#).count(), 1);
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);
        l.retain_panes(&|id| id != 2);
        assert!(l.windows[0].tabs[0].muted && l.windows[0].tabs[0].unread);
        assert!(l.workspaces[1].tabs[0].muted && !l.workspaces[1].tabs[0].unread);
    }

    #[test]
    fn a_floating_pane_takes_over_the_splits() {
        let card = |id| FloatingPane {
            id,
            host: None,
            frame: [0.1, 0.1, 0.4, 0.4],
            zoomed: true,
            cells: None,
            minimized: false,
            chip: None,
        };
        let mut l = sample();
        let tab = &mut l.windows[0].tabs[1];
        tab.floating = vec![card(6), card(7)];
        tab.zoomed = Some(3);
        // Pane 3 ended: the frontmost floating pane fills the tab, and nothing is zoomed.
        l.retain_panes(&|id| id != 3);
        let tab = &l.windows[0].tabs[1];
        assert_eq!(tab.root, LayoutNode::local(7));
        assert_eq!(tab.floating, vec![card(6)]);
        assert_eq!((tab.focused, tab.zoomed), (7, None));
        // The tab goes with its last pane.
        l.retain_panes(&|id| id != 6 && id != 7);
        assert_eq!(l.windows[0].tabs.len(), 1);
    }

    #[test]
    fn the_tab_of_a_pane() {
        let mut l = sample();
        l.windows[0].tabs[1].floating = vec![FloatingPane {
            id: 6,
            host: None,
            frame: [0.1, 0.1, 0.4, 0.4],
            zoomed: false,
            cells: Some([40, 10]),
            minimized: false,
            chip: None,
        }];
        let tab = |pane| l.tab_of(pane).map(|t| t.focused);
        assert_eq!(tab(1), Some(2));
        assert_eq!(tab(2), Some(2));
        // A floating pane, a hidden workspace's and the quick terminal's.
        assert_eq!(tab(6), Some(3));
        assert_eq!(tab(4), Some(4));
        assert_eq!(tab(5), Some(5));
        assert_eq!(tab(9), None);
        assert!(
            serde_json::to_string(&l)
                .unwrap()
                .contains(r#""cells":[40,10]"#)
        );
    }

    #[test]
    fn browser_surfaces_roundtrip_and_survive_pane_pruning() {
        let mut l = sample();
        l.windows[0].tabs.push(TabLayout {
            title: Some("Preview".into()),
            root: LayoutNode::Split {
                dir: SplitDir::Right,
                ratio: 0.5,
                first: Box::new(LayoutNode::local(9)),
                second: Box::new(LayoutNode::Browser {
                    id: "b-1".into(),
                    url: "http://localhost:5173/app".into(),
                    title: Some("Dev".into()),
                    host: Some("devbox".into()),
                    pane: Some(9),
                    hide_address_bar: true,
                }),
            },
            focused: 9,
            zoomed: None,
            handoff: None,
            wall: None,
            floating: Vec::new(),
            floating_hidden: false,
            pinned: false,
            muted: false,
            unread: false,
            floating_browsers: vec![FloatingBrowser {
                id: "fb-1".into(),
                url: "https://example.com".into(),
                title: None,
                host: None,
                pane: None,
                hide_address_bar: false,
                frame: [0.1, 0.1, 0.5, 0.5],
                zoomed: false,
                minimized: true,
                chip: Some([0.2, 0.8]),
            }],
            focused_browser: Some("b-1".into()),
            zoomed_browser: Some("b-1".into()),
            floating_plugin_blocks: Vec::new(),
            focused_plugin_block: None,
            zoomed_plugin_block: None,
            floating_order: Vec::new(),
            focused_plugin_block_host: None,
            zoomed_plugin_block_host: None,
        });

        let json = serde_json::to_string(&l).unwrap();
        assert!(json.contains(r#""type":"browser""#));
        assert!(json.contains(r#""floating_browsers""#));
        assert_eq!(json.matches(r#""hide_address_bar":true"#).count(), 1);
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);

        // Legacy JSON without browser fields or hide_address_bar still decodes cleanly.
        let legacy: TabLayout =
            serde_json::from_str(r#"{"root":{"type":"pane","id":1},"focused":1}"#).unwrap();
        assert!(legacy.floating_browsers.is_empty());
        assert_eq!(legacy.focused_browser, None);
        assert_eq!(legacy.zoomed_browser, None);
        let legacy_browser: LayoutNode =
            serde_json::from_str(r#"{"type":"browser","id":"old","url":"https://example.com"}"#)
                .unwrap();
        assert!(matches!(
            legacy_browser,
            LayoutNode::Browser {
                hide_address_bar: false,
                ..
            }
        ));

        // Pruning pane 9 leaves a browser-only tab without panicking on tiled[0].
        l.retain_panes(&|id| id != 9);
        let tab = l
            .windows
            .iter()
            .flat_map(|w| &w.tabs)
            .find(|t| t.title.as_deref() == Some("Preview"))
            .unwrap();
        assert_eq!(tab.focused, 0);
        assert_eq!(tab.focused_browser.as_deref(), Some("b-1"));
        assert_eq!(tab.zoomed_browser.as_deref(), Some("b-1"));
        assert_eq!(tab.browser_ids(), vec!["b-1", "fb-1"]);
    }

    #[test]
    fn floating_browser_promotes_when_tiled_panes_vanish_and_sanitize_drops_bad_urls() {
        let mut l = Layout {
            windows: vec![WindowLayout {
                tabs: vec![TabLayout {
                    title: None,
                    root: LayoutNode::local(1),
                    focused: 1,
                    zoomed: None,
                    handoff: None,
                    wall: None,
                    floating: Vec::new(),
                    floating_hidden: true,
                    pinned: false,
                    muted: false,
                    unread: false,
                    floating_browsers: vec![FloatingBrowser {
                        id: "fb-keep".into(),
                        url: "HTTPS://EXAMPLE.COM/path".into(),
                        title: Some("App".into()),
                        host: None,
                        pane: None,
                        hide_address_bar: true,
                        frame: [0.1, 0.1, 0.5, 0.5],
                        zoomed: false,
                        minimized: false,
                        chip: None,
                    }],
                    focused_browser: Some("fb-keep".into()),
                    zoomed_browser: None,
                    floating_plugin_blocks: Vec::new(),
                    focused_plugin_block: None,
                    zoomed_plugin_block: None,
                    floating_order: Vec::new(),
                    focused_plugin_block_host: None,
                    zoomed_plugin_block_host: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        l.retain_panes(&|_| false);
        assert_eq!(l.windows.len(), 1);
        let tab = &l.windows[0].tabs[0];
        assert!(matches!(
            &tab.root,
            LayoutNode::Browser {
                id,
                url,
                hide_address_bar: true,
                ..
            } if id == "fb-keep" && url == "HTTPS://EXAMPLE.COM/path"
        ));
        assert!(tab.floating_browsers.is_empty());
        assert!(!tab.floating_hidden);
        assert_eq!(tab.focused_browser.as_deref(), Some("fb-keep"));

        // Sanitization normalizes valid URLs and drops malicious/invalid browser nodes.
        l.windows[0].tabs[0].floating_browsers.push(FloatingBrowser {
            id: "fb-bad".into(),
            url: "javascript:alert(1)".into(),
            title: None,
            host: None,
            pane: None,
            hide_address_bar: false,
            frame: [0.1, 0.1, 0.5, 0.5],
            zoomed: false,
            minimized: false,
            chip: None,
        });
        assert!(l.validate_browsers().is_err());
        l.sanitize_browsers();
        assert!(l.validate_browsers().is_ok());
        assert_eq!(l.windows[0].tabs[0].floating_browsers.len(), 0);
        assert!(matches!(
            &l.windows[0].tabs[0].root,
            LayoutNode::Browser {
                url,
                hide_address_bar: true,
                ..
            } if url == "https://EXAMPLE.COM/path"
        ));
    }

    #[test]
    fn plugin_block_surfaces_roundtrip_promote_and_sanitize() {
        let mut l = Layout {
            windows: vec![WindowLayout {
                tabs: vec![TabLayout {
                    title: Some("Board".into()),
                    root: LayoutNode::Split {
                        dir: SplitDir::Right,
                        ratio: 0.5,
                        first: Box::new(LayoutNode::local(9)),
                        second: Box::new(LayoutNode::PluginBlock {
                            id: "blk-1".into(),
                            plugin: "plugin:demo".into(),
                            kind: "board".into(),
                            title: "Kanban".into(),
                            icon: Some("rectangle.split.3x1".into()),
                            host: Some("devbox".into()),
                            pane: Some(9),
                        }),
                    },
                    focused: 9,
                    zoomed: None,
                    handoff: None,
                    wall: None,
                    floating: Vec::new(),
                    floating_hidden: true,
                    pinned: false,
                    muted: false,
                    unread: false,
                    floating_browsers: Vec::new(),
                    focused_browser: None,
                    zoomed_browser: None,
                    floating_plugin_blocks: vec![FloatingPluginBlock {
                        id: "blk-float".into(),
                        plugin: "plugin:demo".into(),
                        kind: "notes".into(),
                        title: "Notes".into(),
                        icon: None,
                        host: None,
                        pane: None,
                        frame: [0.1, 0.1, 0.5, 0.5],
                        zoomed: false,
                        minimized: false,
                        chip: None,
                    }],
                    focused_plugin_block: Some("blk-1".into()),
                    zoomed_plugin_block: Some("blk-1".into()),
                    floating_order: Vec::new(),
                    focused_plugin_block_host: None,
                    zoomed_plugin_block_host: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&l).unwrap();
        assert!(json.contains(r#""type":"plugin_block""#));
        assert!(json.contains(r#""floating_plugin_blocks""#));
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);
        assert!(l.validate_browsers().is_ok());

        // Legacy JSON without plugin block fields decodes cleanly.
        let legacy: TabLayout =
            serde_json::from_str(r#"{"root":{"type":"pane","id":1},"focused":1}"#).unwrap();
        assert!(legacy.floating_plugin_blocks.is_empty());
        assert_eq!(legacy.focused_plugin_block, None);
        assert_eq!(legacy.zoomed_plugin_block, None);

        // Pruning pane 9 keeps plugin block tab intact.
        l.retain_panes(&|id| id != 9);
        let tab = &l.windows[0].tabs[0];
        assert_eq!(tab.plugin_block_ids(), vec!["blk-1", "blk-float"]);
        assert_eq!(tab.focused_plugin_block.as_deref(), Some("blk-1"));
        assert_eq!(tab.zoomed_plugin_block.as_deref(), Some("blk-1"));
        assert!(tab.floating_hidden);

        // Bad plugin block metadata is rejected by validate_browsers and stripped by sanitize_browsers.
        l.windows[0].tabs[0]
            .floating_plugin_blocks
            .push(FloatingPluginBlock {
                id: "bad id with spaces".into(),
                plugin: "plugin:demo".into(),
                kind: "notes".into(),
                title: "Bad".into(),
                icon: None,
                host: None,
                pane: None,
                frame: [0.1, 0.1, 0.5, 0.5],
                zoomed: false,
                minimized: false,
                chip: None,
            });
        assert!(l.validate_browsers().is_err());
        l.sanitize_browsers();
        assert!(l.validate_browsers().is_ok());
        assert_eq!(l.windows[0].tabs[0].floating_plugin_blocks.len(), 1);

        // Promoting a floating plugin block when tiled root becomes invalid keeps the tab alive.
        l.windows[0].tabs[0].root = LayoutNode::PluginBlock {
            id: "blk-1".into(),
            plugin: "".into(),
            kind: "board".into(),
            title: "".into(),
            icon: None,
            host: None,
            pane: None,
        };
        l.sanitize_browsers();
        assert_eq!(l.windows[0].tabs.len(), 1);
        assert!(matches!(
            &l.windows[0].tabs[0].root,
            LayoutNode::PluginBlock { id, .. } if id == "blk-float"
        ));
        assert_eq!(
            l.windows[0].tabs[0].focused_plugin_block.as_deref(),
            Some("blk-float")
        );
        assert!(l.windows[0].tabs[0].floating_plugin_blocks.is_empty());
        assert!(!l.windows[0].tabs[0].floating_hidden);
    }

    #[test]
    fn frontmost_floating_plugin_block_promotes_when_tiled_root_vanishes() {
        let block = |id: &str| FloatingPluginBlock {
            id: id.into(),
            plugin: "plugin:demo".into(),
            kind: "notes".into(),
            title: id.into(),
            icon: None,
            host: None,
            pane: None,
            frame: [0.1, 0.1, 0.5, 0.5],
            zoomed: false,
            minimized: false,
            chip: None,
        };
        let mut l = Layout {
            windows: vec![WindowLayout {
                tabs: vec![TabLayout {
                    title: None,
                    root: LayoutNode::local(1),
                    focused: 1,
                    zoomed: Some(1),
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
                    floating_plugin_blocks: vec![block("blk-back"), block("blk-front")],
                    focused_plugin_block: None,
                    zoomed_plugin_block: None,
                    floating_order: Vec::new(),
                    focused_plugin_block_host: None,
                    zoomed_plugin_block_host: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        l.retain_panes(&|_| false);
        let tab = &l.windows[0].tabs[0];
        assert!(matches!(
            &tab.root,
            LayoutNode::PluginBlock { id, .. } if id == "blk-front"
        ));
        assert_eq!(tab.floating_plugin_blocks.len(), 1);
        assert_eq!(tab.floating_plugin_blocks[0].id, "blk-back");
        assert_eq!(tab.focused_plugin_block.as_deref(), Some("blk-front"));
        assert_eq!(tab.zoomed, None);
    }

    #[test]
    fn floating_block_and_browser_frames_enforce_unit_fractions() {
        let mut l = Layout {
            windows: vec![WindowLayout {
                tabs: vec![TabLayout {
                    title: None,
                    root: LayoutNode::local(1),
                    focused: 1,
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
                    floating_plugin_blocks: vec![FloatingPluginBlock {
                        id: "blk-1".into(),
                        plugin: "plugin:demo".into(),
                        kind: "notes".into(),
                        title: "Notes".into(),
                        icon: None,
                        host: None,
                        pane: None,
                        frame: [0.1, 0.1, 0.5, 0.5],
                        zoomed: false,
                        minimized: false,
                        chip: Some([0.2, 0.8]),
                    }],
                    focused_plugin_block: None,
                    zoomed_plugin_block: None,
                    floating_order: Vec::new(),
                    focused_plugin_block_host: None,
                    zoomed_plugin_block_host: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(l.validate_browsers().is_ok());
        for bad in [
            [-0.1, 0.1, 0.5, 0.5],
            [0.1, 1.1, 0.5, 0.5],
            [0.1, 0.1, 1.2, 0.5],
            [0.1, 0.1, 0.0, 0.5],
            [0.1, 0.1, 0.5, f64::NAN],
        ] {
            l.windows[0].tabs[0].floating_plugin_blocks[0].frame = bad;
            assert!(l.validate_browsers().is_err(), "expected error for {bad:?}");
        }
        l.windows[0].tabs[0].floating_plugin_blocks[0].frame = [0.1, 0.1, 0.5, 0.5];
        l.windows[0].tabs[0].floating_plugin_blocks[0].chip = Some([1.2, 0.5]);
        assert!(l.validate_browsers().is_err());
        l.sanitize_browsers();
        assert!(l.windows[0].tabs[0].floating_plugin_blocks.is_empty());
    }

    #[test]
    fn unknown_layout_node_does_not_reject_entire_layout() {
        let raw = r#"{
            "windows": [{
                "tabs": [{
                    "root": {
                        "type": "split",
                        "dir": "right",
                        "ratio": 0.5,
                        "first": { "type": "pane", "id": 1 },
                        "second": { "type": "future_surface", "id": "x-1" }
                    },
                    "focused": 1
                }]
            }]
        }"#;
        let mut layout: Layout = serde_json::from_str(raw).unwrap();
        assert!(layout.validate_browsers().is_ok());
        assert_eq!(layout.panes(), vec![1]);
        layout.retain_panes(&|_| false);
        assert_eq!(layout.windows.len(), 1);
        assert_eq!(
            layout.windows[0].tabs[0].root,
            LayoutNode::Unknown(serde_json::json!({ "type": "future_surface", "id": "x-1" }))
        );
        // Round-trip preserves the original future tag and fields verbatim.
        let encoded = serde_json::to_string(&layout).unwrap();
        assert!(encoded.contains(r#""type":"future_surface""#));
        assert!(encoded.contains(r#""id":"x-1""#));
    }

    #[test]
    fn legacy_browser_frame_allows_finite_out_of_range_chip() {
        let mut l = Layout {
            windows: vec![WindowLayout {
                tabs: vec![TabLayout {
                    title: None,
                    root: LayoutNode::local(1),
                    focused: 1,
                    zoomed: None,
                    handoff: None,
                    wall: None,
                    floating: Vec::new(),
                    floating_hidden: false,
                    pinned: false,
                    muted: false,
                    unread: false,
                    floating_browsers: vec![FloatingBrowser {
                        id: "b-1".into(),
                        url: "https://example.com".into(),
                        title: None,
                        host: None,
                        pane: None,
                        hide_address_bar: false,
                        frame: [1.1, -0.2, 0.5, 0.5],
                        zoomed: false,
                        minimized: true,
                        chip: Some([1.4, -0.1]),
                    }],
                    focused_browser: None,
                    zoomed_browser: None,
                    floating_plugin_blocks: Vec::new(),
                    floating_order: Vec::new(),
                    focused_plugin_block: None,
                    focused_plugin_block_host: None,
                    zoomed_plugin_block: None,
                    zoomed_plugin_block_host: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(l.validate_browsers().is_ok());
        l.sanitize_browsers();
        assert_eq!(l.windows[0].tabs[0].floating_browsers.len(), 1);
    }

    #[test]
    fn floating_order_promotes_plugin_block_above_terminal() {
        let mut l = Layout {
            windows: vec![WindowLayout {
                tabs: vec![TabLayout {
                    title: None,
                    root: LayoutNode::local(1),
                    focused: 1,
                    zoomed: None,
                    handoff: None,
                    wall: None,
                    floating: vec![FloatingPane {
                        id: 2,
                        host: None,
                        frame: [0.1, 0.1, 0.4, 0.4],
                        zoomed: false,
                        cells: None,
                        minimized: false,
                        chip: None,
                    }],
                    floating_hidden: false,
                    pinned: false,
                    muted: false,
                    unread: false,
                    floating_browsers: Vec::new(),
                    focused_browser: None,
                    zoomed_browser: None,
                    floating_plugin_blocks: vec![FloatingPluginBlock {
                        id: "blk-top".into(),
                        plugin: "plugin:demo".into(),
                        kind: "notes".into(),
                        title: "Top".into(),
                        icon: None,
                        host: None,
                        pane: None,
                        frame: [0.2, 0.2, 0.4, 0.4],
                        zoomed: false,
                        minimized: false,
                        chip: None,
                    }],
                    floating_order: vec![
                        FloatingSurfaceRef::Pane { id: 2, host: None },
                        FloatingSurfaceRef::PluginBlock {
                            id: "blk-top".into(),
                            host: None,
                        },
                    ],
                    focused_plugin_block: None,
                    focused_plugin_block_host: None,
                    zoomed_plugin_block: None,
                    zoomed_plugin_block_host: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        l.retain_panes(&|id| id != 1);
        let tab = &l.windows[0].tabs[0];
        assert!(matches!(&tab.root, LayoutNode::PluginBlock { id, .. } if id == "blk-top"));
        assert_eq!(tab.floating.len(), 1);
        assert_eq!(tab.floating[0].id, 2);
        assert_eq!(tab.focused_plugin_block.as_deref(), Some("blk-top"));
    }

    #[test]
    fn project_legacy_strips_plugin_blocks_and_collapses_splits() {
        let l = Layout {
            windows: vec![WindowLayout {
                tabs: vec![TabLayout {
                    title: Some("mix".into()),
                    root: LayoutNode::Split {
                        dir: SplitDir::Right,
                        ratio: 0.5,
                        first: Box::new(LayoutNode::local(1)),
                        second: Box::new(LayoutNode::PluginBlock {
                            id: "blk-1".into(),
                            plugin: "plugin:demo".into(),
                            kind: "notes".into(),
                            title: "Notes".into(),
                            icon: None,
                            host: None,
                            pane: None,
                        }),
                    },
                    focused: 1,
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
                    floating_plugin_blocks: vec![FloatingPluginBlock {
                        id: "blk-f".into(),
                        plugin: "plugin:demo".into(),
                        kind: "notes".into(),
                        title: "Float".into(),
                        icon: None,
                        host: None,
                        pane: None,
                        frame: [0.1, 0.1, 0.4, 0.4],
                        zoomed: false,
                        minimized: false,
                        chip: None,
                    }],
                    floating_order: vec![FloatingSurfaceRef::PluginBlock {
                        id: "blk-f".into(),
                        host: None,
                    }],
                    focused_plugin_block: Some("blk-1".into()),
                    focused_plugin_block_host: None,
                    zoomed_plugin_block: Some("blk-1".into()),
                    zoomed_plugin_block_host: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(l.has_non_legacy_surfaces());
        let proj = l.project_legacy_plugin_blocks();
        assert!(!proj.has_non_legacy_surfaces());
        let tab = &proj.windows[0].tabs[0];
        assert_eq!(tab.root, LayoutNode::local(1));
        assert!(tab.floating_plugin_blocks.is_empty());
        assert!(tab.floating_order.is_empty());
        assert!(tab.focused_plugin_block.is_none());
        assert!(tab.zoomed_plugin_block.is_none());
        let json = serde_json::to_string(&proj).unwrap();
        assert!(!json.contains("plugin_block"));
    }

    #[test]
    fn layout_node_rejects_malformed_and_preserves_unknown_string_tags() {
        assert!(serde_json::from_str::<LayoutNode>(r#"123"#).is_err());
        assert!(serde_json::from_str::<LayoutNode>(r#"{}"#).is_err());
        assert!(serde_json::from_str::<LayoutNode>(r#"{"type":42}"#).is_err());
        let future: LayoutNode =
            serde_json::from_str(r#"{"type":"canvas","id":"c-1","zoom":2}"#).unwrap();
        let re = serde_json::to_string(&future).unwrap();
        assert!(re.contains(r#""type":"canvas""#) && re.contains(r#""zoom":2"#));
    }

    #[test]
    fn floating_surface_ref_preserves_unknown_and_strips_on_projection() {
        let raw = r#"{"type":"hologram","id":"h-1","layer":3}"#;
        let parsed: FloatingSurfaceRef = serde_json::from_str(raw).unwrap();
        assert!(matches!(parsed, FloatingSurfaceRef::Unknown(_)));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&serde_json::to_string(&parsed).unwrap())
                .unwrap(),
            serde_json::from_str::<serde_json::Value>(raw).unwrap()
        );
        let tab = TabLayout {
            title: Some("t".into()),
            root: LayoutNode::local(1),
            focused: 1,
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
            floating_order: vec![parsed],
            focused_plugin_block: None,
            focused_plugin_block_host: None,
            zoomed_plugin_block: None,
            zoomed_plugin_block_host: None,
        };
        let layout = Layout {
            windows: vec![WindowLayout {
                tabs: vec![tab],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(layout.has_unknown_nodes());
        assert!(!layout.has_plugin_blocks());
        let stripped = layout.project_without_unknown_nodes();
        assert!(!stripped.has_unknown_nodes());
        assert!(stripped.windows[0].tabs[0].floating_order.is_empty());
    }

    #[test]
    fn legacy_projection_remaps_selected_tab_and_keeps_blocks_when_only_unknown_stripped() {
        let block_tab = |id: &str| TabLayout {
            title: Some(id.into()),
            root: LayoutNode::PluginBlock {
                id: id.into(),
                plugin: "plugin:demo".into(),
                kind: "board".into(),
                title: id.into(),
                icon: None,
                host: None,
                pane: None,
            },
            focused: 0,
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
            floating_order: Vec::new(),
            focused_plugin_block: Some(id.into()),
            focused_plugin_block_host: None,
            zoomed_plugin_block: None,
            zoomed_plugin_block_host: None,
        };
        let term_tab = |id: u64, title: &str| TabLayout {
            title: Some(title.into()),
            root: LayoutNode::local(id),
            focused: id,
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
            floating_order: Vec::new(),
            focused_plugin_block: None,
            focused_plugin_block_host: None,
            zoomed_plugin_block: None,
            zoomed_plugin_block_host: None,
        };
        let unknown_tab = TabLayout {
            root: LayoutNode::Unknown(serde_json::json!({"type":"future","id":"f1"})),
            ..term_tab(0, "future")
        };
        let layout = Layout {
            windows: vec![WindowLayout {
                tabs: vec![block_tab("blk-1"), term_tab(1, "shell"), term_tab(2, "logs")],
                selected_tab: 1, // shell
                ..Default::default()
            }],
            workspaces: vec![Workspace {
                id: 7,
                tabs: vec![block_tab("blk-2"), unknown_tab, term_tab(3, "ws-shell")],
                selected_tab: 0, // dropped -> falls to next surviving (ws-shell)
                ..Default::default()
            }],
            quick: None,
        };

        let legacy = layout.project_legacy_plugin_blocks();
        assert_eq!(legacy.windows[0].tabs.len(), 2);
        assert_eq!(legacy.windows[0].selected_tab, 0);
        assert_eq!(legacy.windows[0].tabs[0].title.as_deref(), Some("shell"));
        assert_eq!(legacy.workspaces[0].tabs.len(), 1);
        assert_eq!(legacy.workspaces[0].selected_tab, 0);
        assert_eq!(legacy.workspaces[0].tabs[0].title.as_deref(), Some("ws-shell"));

        let block_only = layout.project_without_unknown_nodes();
        assert!(block_only.has_plugin_blocks());
        assert!(!block_only.has_unknown_nodes());
        assert_eq!(block_only.windows[0].tabs.len(), 3);
        assert_eq!(block_only.windows[0].selected_tab, 1);
        assert_eq!(block_only.workspaces[0].tabs.len(), 2);
        assert_eq!(block_only.workspaces[0].tabs[0].title.as_deref(), Some("blk-2"));
        assert_eq!(block_only.workspaces[0].tabs[1].title.as_deref(), Some("ws-shell"));
    }

    #[test]
    fn retain_panes_preserves_opaque_floating_order_above_promoted_card() {
        let mut layout: Layout = serde_json::from_value(serde_json::json!({
            "windows": [{
                "tabs": [{
                    "root": { "type": "pane", "id": 1 },
                    "focused": 1,
                    "floating": [
                        { "id": 2, "frame": [0.1, 0.1, 0.4, 0.4] }
                    ],
                    "floating_order": [
                        { "type": "pane", "id": 2 },
                        { "type": "future_card", "id": "fc-top", "meta": "keep" }
                    ]
                }]
            }]
        }))
        .unwrap();

        layout.retain_panes(&|id| id != 1);

        let tab = &layout.windows[0].tabs[0];
        assert_eq!(tab.root, LayoutNode::Pane { id: 2, host: None });
        assert!(tab.floating.is_empty());
        assert_eq!(tab.floating_order.len(), 1);
        match &tab.floating_order[0] {
            FloatingSurfaceRef::Unknown(v) => {
                assert_eq!(v["type"], "future_card");
                assert_eq!(v["id"], "fc-top");
                assert_eq!(v["meta"], "keep");
            }
            other => panic!("expected Unknown floating ref to survive, got {other:?}"),
        }
    }
}
