//! Pure spatial layout math over [`thurm_proto::LayoutNode`] for `<C-w>` navigation,
//! swapping, rotation, and edge fallback moves.

use thurm_proto::{LayoutNode, PaneId, SplitDir};

const EPS: f64 = 1e-6;
const OVERLAP_EPS: f64 = 1e-9;

/// Normalized `[0.0, 1.0]` bounding rectangle of a leaf in a [`LayoutNode`] tree.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NormRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl NormRect {
    pub const UNIT: NormRect = NormRect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };

    pub fn max_x(self) -> f64 {
        self.x + self.w
    }

    pub fn max_y(self) -> f64 {
        self.y + self.h
    }

    pub fn mid_x(self) -> f64 {
        self.x + self.w * 0.5
    }

    pub fn mid_y(self) -> f64 {
        self.y + self.h * 0.5
    }

    fn split(self, dir: SplitDir, ratio: f64) -> (NormRect, NormRect) {
        let r = ratio.clamp(0.05, 0.95);
        match dir {
            SplitDir::Right | SplitDir::Left => {
                let r = if matches!(dir, SplitDir::Left) {
                    1.0 - r
                } else {
                    r
                };
                let w1 = self.w * r;
                let a = NormRect {
                    x: self.x,
                    y: self.y,
                    w: w1,
                    h: self.h,
                };
                let b = NormRect {
                    x: self.x + w1,
                    y: self.y,
                    w: self.w - w1,
                    h: self.h,
                };
                (a, b)
            }
            SplitDir::Down | SplitDir::Up => {
                let r = if matches!(dir, SplitDir::Up) {
                    1.0 - r
                } else {
                    r
                };
                let h1 = self.h * r;
                let a = NormRect {
                    x: self.x,
                    y: self.y,
                    w: self.w,
                    h: h1,
                };
                let b = NormRect {
                    x: self.x,
                    y: self.y + h1,
                    w: self.w,
                    h: self.h - h1,
                };
                (a, b)
            }
        }
    }
}

/// Computes normalized `[0.0, 1.0]` bounding rectangles for every local pane in screen order
/// (top-left to bottom-right).
pub fn frames(root: &LayoutNode) -> Vec<(PaneId, NormRect)> {
    fn walk(node: &LayoutNode, rect: NormRect, out: &mut Vec<(PaneId, NormRect)>) {
        match node {
            LayoutNode::Pane { id, host: None } => out.push((*id, rect)),
            LayoutNode::Pane { .. }
            | LayoutNode::Browser { .. }
            | LayoutNode::PluginBlock { .. }
            | LayoutNode::Unknown(_) => {}
            LayoutNode::Split {
                dir,
                ratio,
                first,
                second,
            } => {
                let (a, b) = rect.split(*dir, *ratio);
                if matches!(dir, SplitDir::Left | SplitDir::Up) {
                    walk(second, a, out);
                    walk(first, b, out);
                } else {
                    walk(first, a, out);
                    walk(second, b, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(root, NormRect::UNIT, &mut out);
    out
}

/// Returns local panes in Vim window order (`1..N`, screen pre-order).
pub fn ordered_panes(root: &LayoutNode) -> Vec<PaneId> {
    frames(root).into_iter().map(|(id, _)| id).collect()
}

/// Finds the spatial neighbor of `pane` in `dir`, matching `SplitLayoutGeometry::neighbor`.
pub fn neighbor(root: &LayoutNode, pane: PaneId, dir: SplitDir) -> Option<PaneId> {
    let all = frames(root);
    let cur = all.iter().find(|(id, _)| *id == pane)?.1;
    let mut best: Option<(PaneId, f64)> = None;

    for (id, f) in all {
        if id == pane {
            continue;
        }
        let (overlap, distance) = match dir {
            SplitDir::Left => {
                if f.max_x() > cur.x + EPS {
                    continue;
                }
                let ov = f.max_y() > cur.y + OVERLAP_EPS && f.y < cur.max_y() - OVERLAP_EPS;
                (ov, (cur.x - f.max_x()).max(0.0))
            }
            SplitDir::Right => {
                if f.x < cur.max_x() - EPS {
                    continue;
                }
                let ov = f.max_y() > cur.y + OVERLAP_EPS && f.y < cur.max_y() - OVERLAP_EPS;
                (ov, (f.x - cur.max_x()).max(0.0))
            }
            SplitDir::Up => {
                if f.max_y() > cur.y + EPS {
                    continue;
                }
                let ov = f.max_x() > cur.x + OVERLAP_EPS && f.x < cur.max_x() - OVERLAP_EPS;
                (ov, (cur.y - f.max_y()).max(0.0))
            }
            SplitDir::Down => {
                if f.y < cur.max_y() - EPS {
                    continue;
                }
                let ov = f.max_x() > cur.x + OVERLAP_EPS && f.x < cur.max_x() - OVERLAP_EPS;
                (ov, (f.y - cur.max_y()).max(0.0))
            }
        };
        let center_dist = (f.mid_x() - cur.mid_x()).hypot(f.mid_y() - cur.mid_y());
        let score = if overlap { 0.0 } else { 100_000.0 } + distance * 10.0 + center_dist;
        if best.is_none_or(|(_, best_score)| score < best_score) {
            best = Some((id, score));
        }
    }

    best.map(|(id, _)| id)
}

/// Target pane for `<C-w>x` (Vim window order `1..N`):
/// `count` if `1..=N` and `!= pane`, else next pane, else previous pane if `pane` is last.
pub fn swap_target(root: &LayoutNode, pane: PaneId, count: u32) -> Option<PaneId> {
    let order = ordered_panes(root);
    if order.len() < 2 {
        return None;
    }
    let idx = order.iter().position(|&id| id == pane)?;
    if count > 0 {
        let target = *order.get((count as usize).checked_sub(1)?)?;
        return (target != pane).then_some(target);
    }
    if idx + 1 < order.len() {
        Some(order[idx + 1])
    } else {
        Some(order[idx - 1])
    }
}

/// Pairwise `SwapPanes` operations that rotate all panes in `root` forward (`<C-w>r`,
/// `[p0, p1, ..., pn-1]` -> `[pn-1, p0, ..., pn-2]`) or reverse (`<C-w>R`,
/// `[p0, p1, ..., pn-1]` -> `[p1, ..., pn-1, p0]`).
pub fn rotate_swaps(root: &LayoutNode, reverse: bool) -> Vec<(PaneId, PaneId)> {
    let order = ordered_panes(root);
    let n = order.len();
    if n < 2 {
        return Vec::new();
    }
    let mut swaps = Vec::with_capacity(n - 1);
    if reverse {
        let first = order[0];
        for &other in &order[1..] {
            swaps.push((first, other));
        }
    } else {
        let last = order[n - 1];
        for &other in order[..n - 1].iter().rev() {
            swaps.push((last, other));
        }
    }
    swaps
}

/// Fallback target for `UiCommand::MovePane` when the desktop UI lacks `CAP_NVIM_LAYOUT`
/// (`UiCommand::MovePaneToEdge`). Returns `None` if `pane` is alone or already spans the
/// full outer `dir` edge.
pub fn edge_fallback_target(root: &LayoutNode, pane: PaneId, dir: SplitDir) -> Option<PaneId> {
    let all = frames(root);
    if all.len() < 2 {
        return None;
    }
    let cur = all.iter().find(|(id, _)| *id == pane)?.1;
    let already_full_edge = match dir {
        SplitDir::Left => cur.x <= EPS && cur.y <= EPS && cur.max_y() >= 1.0 - EPS,
        SplitDir::Right => cur.max_x() >= 1.0 - EPS && cur.y <= EPS && cur.max_y() >= 1.0 - EPS,
        SplitDir::Up => cur.y <= EPS && cur.x <= EPS && cur.max_x() >= 1.0 - EPS,
        SplitDir::Down => cur.max_y() >= 1.0 - EPS && cur.x <= EPS && cur.max_x() >= 1.0 - EPS,
    };
    if already_full_edge {
        return None;
    }

    let mut best: Option<(PaneId, f64, f64)> = None;
    for (id, f) in all {
        if id == pane {
            continue;
        }
        let (edge_key, cross_dist) = match dir {
            SplitDir::Left => (f.x, (f.mid_y() - cur.mid_y()).abs()),
            SplitDir::Right => (-f.max_x(), (f.mid_y() - cur.mid_y()).abs()),
            SplitDir::Up => (f.y, (f.mid_x() - cur.mid_x()).abs()),
            SplitDir::Down => (-f.max_y(), (f.mid_x() - cur.mid_x()).abs()),
        };
        let better = match best {
            None => true,
            Some((_, best_edge, best_cross)) => {
                edge_key < best_edge - OVERLAP_EPS
                    || ((edge_key - best_edge).abs() <= OVERLAP_EPS && cross_dist < best_cross)
            }
        };
        if better {
            best = Some((id, edge_key, cross_dist));
        }
    }
    best.map(|(id, _, _)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(dir: SplitDir, ratio: f64, first: LayoutNode, second: LayoutNode) -> LayoutNode {
        LayoutNode::Split {
            dir,
            ratio,
            first: Box::new(first),
            second: Box::new(second),
        }
    }

    fn apply_swaps(node: &LayoutNode, swaps: &[(PaneId, PaneId)]) -> LayoutNode {
        fn swap_once(node: &LayoutNode, a: PaneId, b: PaneId) -> LayoutNode {
            match node {
                LayoutNode::Pane { id, host } if host.is_none() => {
                    if *id == a {
                        LayoutNode::local(b)
                    } else if *id == b {
                        LayoutNode::local(a)
                    } else {
                        node.clone()
                    }
                }
                LayoutNode::Pane { .. }
                | LayoutNode::Browser { .. }
                | LayoutNode::PluginBlock { .. }
                | LayoutNode::Unknown(_) => node.clone(),
                LayoutNode::Split {
                    dir,
                    ratio,
                    first,
                    second,
                } => LayoutNode::Split {
                    dir: *dir,
                    ratio: *ratio,
                    first: Box::new(swap_once(first, a, b)),
                    second: Box::new(swap_once(second, a, b)),
                },
            }
        }
        let mut cur = node.clone();
        for &(a, b) in swaps {
            cur = swap_once(&cur, a, b);
        }
        cur
    }

    #[test]
    fn neighbor_handles_nested_and_inverted_splits() {
        // Left column: 1 over 2; Right column: 3.
        let root = split(
            SplitDir::Right,
            0.5,
            split(
                SplitDir::Down,
                0.5,
                LayoutNode::local(1),
                LayoutNode::local(2),
            ),
            LayoutNode::local(3),
        );
        assert_eq!(neighbor(&root, 1, SplitDir::Down), Some(2));
        assert_eq!(neighbor(&root, 2, SplitDir::Up), Some(1));
        assert_eq!(neighbor(&root, 1, SplitDir::Right), Some(3));
        assert_eq!(neighbor(&root, 2, SplitDir::Right), Some(3));
        assert_eq!(neighbor(&root, 3, SplitDir::Left), Some(1));
        assert_eq!(neighbor(&root, 1, SplitDir::Left), None);
        assert_eq!(neighbor(&root, 3, SplitDir::Right), None);

        // Inverted SplitDir::Left puts `second` (10) on the left and `first` (20) on the right.
        let inv = split(
            SplitDir::Left,
            0.3,
            LayoutNode::local(20),
            LayoutNode::local(10),
        );
        assert_eq!(ordered_panes(&inv), vec![10, 20]);
        assert_eq!(neighbor(&inv, 10, SplitDir::Right), Some(20));
        assert_eq!(neighbor(&inv, 20, SplitDir::Left), Some(10));
    }

    #[test]
    fn neighbor_skips_browser_leaves_and_handles_single_pane() {
        let single = LayoutNode::local(1);
        assert_eq!(neighbor(&single, 1, SplitDir::Right), None);

        let with_browser = split(
            SplitDir::Right,
            0.5,
            LayoutNode::local(1),
            split(
                SplitDir::Right,
                0.5,
                LayoutNode::Browser {
                    id: "b1".into(),
                    url: "https://example.com".into(),
                    title: None,
                    host: None,
                    pane: None,
                    hide_address_bar: false,
                },
                LayoutNode::local(2),
            ),
        );
        assert_eq!(neighbor(&with_browser, 1, SplitDir::Right), Some(2));
        assert_eq!(neighbor(&with_browser, 2, SplitDir::Left), Some(1));
    }

    #[test]
    fn swap_target_respects_vim_window_order_and_counts() {
        let root = split(
            SplitDir::Right,
            0.5,
            LayoutNode::local(10),
            split(
                SplitDir::Down,
                0.5,
                LayoutNode::local(20),
                LayoutNode::local(30),
            ),
        );
        assert_eq!(swap_target(&root, 10, 0), Some(20));
        assert_eq!(swap_target(&root, 20, 0), Some(30));
        assert_eq!(swap_target(&root, 30, 0), Some(20));
        assert_eq!(swap_target(&root, 10, 3), Some(30));
        assert_eq!(swap_target(&root, 10, 1), None);
        assert_eq!(swap_target(&root, 10, 9), None);
        assert_eq!(swap_target(&LayoutNode::local(1), 1, 0), None);
    }

    #[test]
    fn rotate_swaps_forward_and_reverse_preserve_cycle() {
        let root = split(
            SplitDir::Right,
            0.5,
            split(
                SplitDir::Down,
                0.5,
                LayoutNode::local(1),
                LayoutNode::local(2),
            ),
            split(
                SplitDir::Down,
                0.5,
                LayoutNode::local(3),
                LayoutNode::local(4),
            ),
        );
        let fwd = rotate_swaps(&root, false);
        assert_eq!(ordered_panes(&apply_swaps(&root, &fwd)), vec![4, 1, 2, 3]);

        let rev = rotate_swaps(&root, true);
        assert_eq!(ordered_panes(&apply_swaps(&root, &rev)), vec![2, 3, 4, 1]);

        assert!(rotate_swaps(&LayoutNode::local(1), false).is_empty());
    }

    #[test]
    fn edge_fallback_target_finds_outer_edge_and_noops_when_already_full_edge() {
        let two = split(
            SplitDir::Right,
            0.5,
            LayoutNode::local(1),
            LayoutNode::local(2),
        );
        assert_eq!(edge_fallback_target(&two, 1, SplitDir::Left), None);
        assert_eq!(edge_fallback_target(&two, 2, SplitDir::Left), Some(1));
        assert_eq!(edge_fallback_target(&two, 1, SplitDir::Down), Some(2));

        let nested = split(
            SplitDir::Right,
            0.5,
            split(
                SplitDir::Down,
                0.5,
                LayoutNode::local(1),
                LayoutNode::local(3),
            ),
            LayoutNode::local(2),
        );
        // 1 only occupies top half of left edge, so moving 1 to Left edge finds 3 on x=0.
        assert_eq!(edge_fallback_target(&nested, 1, SplitDir::Left), Some(3));
        // 1 moving to Right edge finds 2 on right edge.
        assert_eq!(edge_fallback_target(&nested, 1, SplitDir::Right), Some(2));
        assert_eq!(edge_fallback_target(&LayoutNode::local(1), 1, SplitDir::Left), None);
    }
}
