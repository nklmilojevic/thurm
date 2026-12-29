//! Widget AST sanitization and bound enforcement helpers for lens builders.

use thurm_proto::ext::{
    BLOCK_MAX_NODES, BadgeTone, TextStyle, WIDGET_MAX_SHORT_TEXT_BYTES, WIDGET_MAX_TITLE_BYTES,
    WidgetNode, is_forbidden_widget_scalar,
};

/// Truncates `s` to at most `max_bytes` on a UTF-8 char boundary.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Sanitizes a string for widget fields: strips forbidden control/bidi scalars and clamps length.
pub fn clean_text(raw: &str, max_bytes: usize, allow_multiline: bool) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    for c in raw.chars() {
        let ch = if !allow_multiline && (c == '\n' || c == '\r' || c == '\t') {
            ' '
        } else if (allow_multiline && c == '\r') || is_forbidden_widget_scalar(c, allow_multiline) {
            continue;
        } else {
            c
        };
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    if allow_multiline {
        out
    } else {
        out.trim().to_owned()
    }
}

pub fn clean_title(raw: &str) -> String {
    clean_text(raw, WIDGET_MAX_TITLE_BYTES, false)
}

pub fn clean_short(raw: &str) -> String {
    clean_text(raw, WIDGET_MAX_SHORT_TEXT_BYTES, false)
}

/// Counts widget AST nodes using the exact accounting of `thurm_proto::ext::validate_widget_node`.
pub fn count_nodes(nodes: &[WidgetNode]) -> usize {
    nodes.iter().map(count_node).sum()
}

fn count_node(node: &WidgetNode) -> usize {
    match node {
        WidgetNode::Section { children, .. } | WidgetNode::Row { children } => {
            1 + count_nodes(children)
        }
        WidgetNode::List { items, .. } => 1 + items.len(),
        WidgetNode::Table { rows, .. } => 1 + rows.len(),
        WidgetNode::Tabs { tabs, .. } => 1 + tabs.len(),
        WidgetNode::Stats { items } => 1 + items.len(),
        _ => 1,
    }
}

/// Enforces `max_nodes` (default [`BLOCK_MAX_NODES`]) by retaining leading nodes that fit and
/// appending an overflow summary caption when truncated.
pub fn finalize_nodes(
    nodes: Vec<WidgetNode>,
    max_nodes: usize,
    overflow_note: Option<String>,
) -> Vec<WidgetNode> {
    let limit = max_nodes.clamp(1, BLOCK_MAX_NODES);
    let total = count_nodes(&nodes);
    if total <= limit && overflow_note.is_none() {
        return nodes;
    }

    let reserve = usize::from(overflow_note.is_some() || total > limit);
    let budget = limit.saturating_sub(reserve);
    let mut kept = Vec::new();
    let mut used = 0usize;
    let mut dropped = 0usize;

    let mut iter = nodes.into_iter();
    while let Some(node) = iter.next() {
        let cost = count_node(&node);
        if used + cost <= budget {
            used += cost;
            kept.push(node);
        } else {
            dropped = 1 + iter.count();
            break;
        }
    }

    if let Some(note) = overflow_note {
        kept.push(WidgetNode::Text {
            text: clean_short(&note),
            tone: BadgeTone::Neutral,
            style: TextStyle::Caption,
            multiline: false,
        });
    } else if dropped > 0 {
        kept.push(WidgetNode::Text {
            text: clean_short(&format!("Output truncated ({dropped} section(s) omitted)")),
            tone: BadgeTone::Neutral,
            style: TextStyle::Caption,
            multiline: false,
        });
    }
    kept
}
