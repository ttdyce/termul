use crate::model::{Axis, Direction, LayoutPreset, SplitId, SplitLeaf, SplitNode};
use serde::{Deserialize, Serialize};

/// Clamps a split ratio to `0.1..=0.9`, replacing non-finite values (`NaN`, `±inf`) with `0.5`.
pub(crate) fn sanitize_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() {
        ratio.clamp(0.1, 0.9)
    } else {
        0.5
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn contains(&self, col: u16, row: u16) -> bool {
        col >= self.x
            && col < self.x.saturating_add(self.width)
            && row >= self.y
            && row < self.y.saturating_add(self.height)
    }

    pub fn right(&self) -> u16 {
        self.x.saturating_add(self.width)
    }

    pub fn bottom(&self) -> u16 {
        self.y.saturating_add(self.height)
    }
}

/// A 1-cell border divider between two children of a BSP branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BorderSegment {
    pub axis: Axis,
    pub x: u16,
    pub y: u16,
    pub len: u16,
    /// Sequence of child turns from root (`false` = first, `true` = second) to this branch.
    pub branch_path: Vec<bool>,
    pub parent_rect: Rect,
}

impl BorderSegment {
    pub fn contains(&self, col: u16, row: u16) -> bool {
        match self.axis {
            // Side-by-side children => vertical divider line at x, spanning y..y+len
            Axis::Horizontal => {
                col == self.x && row >= self.y && row < self.y.saturating_add(self.len)
            }
            // Top/bottom children => horizontal divider line at y, spanning x..x+len
            Axis::Vertical => {
                row == self.y && col >= self.x && col < self.x.saturating_add(self.len)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveResult {
    Removed { next_focus: SplitId },
    RemovedRoot,
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtractResult {
    Extracted { leaf: SplitLeaf, next_focus: SplitId },
    ExtractedRoot(SplitLeaf),
    NotFound,
}

impl SplitNode {
    pub fn leaf(&self, target: &SplitId) -> Option<&SplitLeaf> {
        match self {
            SplitNode::Leaf(leaf) => (&leaf.id == target).then_some(leaf),
            SplitNode::Branch { first, second, .. } => {
                first.leaf(target).or_else(|| second.leaf(target))
            }
        }
    }

    pub fn leaf_mut(&mut self, target: &SplitId) -> Option<&mut SplitLeaf> {
        match self {
            SplitNode::Leaf(leaf) => (&leaf.id == target).then_some(leaf),
            SplitNode::Branch { first, second, .. } => {
                first.leaf_mut(target).or_else(|| second.leaf_mut(target))
            }
        }
    }

    pub fn leaves(&self) -> Vec<&SplitLeaf> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves<'a>(&'a self, out: &mut Vec<&'a SplitLeaf>) {
        match self {
            SplitNode::Leaf(leaf) => out.push(leaf),
            SplitNode::Branch { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
        }
    }

    pub fn leaves_mut(&mut self) -> Vec<&mut SplitLeaf> {
        let mut out = Vec::new();
        self.collect_leaves_mut(&mut out);
        out
    }

    fn collect_leaves_mut<'a>(&'a mut self, out: &mut Vec<&'a mut SplitLeaf>) {
        match self {
            SplitNode::Leaf(leaf) => out.push(leaf),
            SplitNode::Branch { first, second, .. } => {
                first.collect_leaves_mut(out);
                second.collect_leaves_mut(out);
            }
        }
    }

    pub fn leaf_count(&self) -> usize {
        match self {
            SplitNode::Leaf(_) => 1,
            SplitNode::Branch { first, second, .. } => first.leaf_count() + second.leaf_count(),
        }
    }

    pub fn first_leaf_id(&self) -> SplitId {
        match self {
            SplitNode::Leaf(leaf) => leaf.id.clone(),
            SplitNode::Branch { first, .. } => first.first_leaf_id(),
        }
    }

    pub fn contains_leaf(&self, target: &SplitId) -> bool {
        self.leaf(target).is_some()
    }

    /// Computes exact screen rectangles for each leaf split and the 1-cell border segments
    /// separating them inside `area`.
    pub fn compute_layout(&self, area: Rect) -> (Vec<(SplitId, Rect)>, Vec<BorderSegment>) {
        let mut rects = Vec::new();
        let mut borders = Vec::new();
        let mut path = Vec::new();
        self.compute_layout_inner(area, &mut path, &mut rects, &mut borders);
        (rects, borders)
    }

    fn compute_layout_inner(
        &self,
        area: Rect,
        path: &mut Vec<bool>,
        rects: &mut Vec<(SplitId, Rect)>,
        borders: &mut Vec<BorderSegment>,
    ) {
        match self {
            SplitNode::Leaf(leaf) => {
                rects.push((leaf.id.clone(), area));
            }
            SplitNode::Branch {
                axis,
                ratio,
                first,
                second,
            } => {
                let ratio = sanitize_ratio(*ratio);
                match axis {
                    Axis::Horizontal => {
                        if area.width >= 3 {
                            let avail = area.width - 1;
                            let first_w = ((avail as f32 * ratio).round() as u16)
                                .clamp(1, avail.saturating_sub(1).max(1));
                            let second_w = avail - first_w;
                            let first_rect = Rect::new(area.x, area.y, first_w, area.height);
                            let border_x = area.x.saturating_add(first_w);
                            let second_rect = Rect::new(
                                border_x.saturating_add(1),
                                area.y,
                                second_w,
                                area.height,
                            );

                            if area.height > 0 {
                                borders.push(BorderSegment {
                                    axis: Axis::Horizontal,
                                    x: border_x,
                                    y: area.y,
                                    len: area.height,
                                    branch_path: path.clone(),
                                    parent_rect: area,
                                });
                            }

                            path.push(false);
                            first.compute_layout_inner(first_rect, path, rects, borders);
                            path.pop();

                            path.push(true);
                            second.compute_layout_inner(second_rect, path, rects, borders);
                            path.pop();
                        } else {
                            let first_w = area.width / 2;
                            let second_w = area.width - first_w;
                            let first_rect = Rect::new(area.x, area.y, first_w, area.height);
                            let second_rect = Rect::new(
                                area.x.saturating_add(first_w),
                                area.y,
                                second_w,
                                area.height,
                            );

                            path.push(false);
                            first.compute_layout_inner(first_rect, path, rects, borders);
                            path.pop();

                            path.push(true);
                            second.compute_layout_inner(second_rect, path, rects, borders);
                            path.pop();
                        }
                    }
                    Axis::Vertical => {
                        if area.height >= 3 {
                            let avail = area.height - 1;
                            let first_h = ((avail as f32 * ratio).round() as u16)
                                .clamp(1, avail.saturating_sub(1).max(1));
                            let second_h = avail - first_h;
                            let first_rect = Rect::new(area.x, area.y, area.width, first_h);
                            let border_y = area.y.saturating_add(first_h);
                            let second_rect = Rect::new(
                                area.x,
                                border_y.saturating_add(1),
                                area.width,
                                second_h,
                            );

                            if area.width > 0 {
                                borders.push(BorderSegment {
                                    axis: Axis::Vertical,
                                    x: area.x,
                                    y: border_y,
                                    len: area.width,
                                    branch_path: path.clone(),
                                    parent_rect: area,
                                });
                            }

                            path.push(false);
                            first.compute_layout_inner(first_rect, path, rects, borders);
                            path.pop();

                            path.push(true);
                            second.compute_layout_inner(second_rect, path, rects, borders);
                            path.pop();
                        } else {
                            let first_h = area.height / 2;
                            let second_h = area.height - first_h;
                            let first_rect = Rect::new(area.x, area.y, area.width, first_h);
                            let second_rect = Rect::new(
                                area.x,
                                area.y.saturating_add(first_h),
                                area.width,
                                second_h,
                            );

                            path.push(false);
                            first.compute_layout_inner(first_rect, path, rects, borders);
                            path.pop();

                            path.push(true);
                            second.compute_layout_inner(second_rect, path, rects, borders);
                            path.pop();
                        }
                    }
                }
            }
        }
    }

    /// Replaces the target leaf with a Branch containing the original leaf (`first`)
    /// and `new_leaf` (`second`).
    pub fn split_leaf(&mut self, target: &SplitId, axis: Axis, new_leaf: SplitLeaf) -> bool {
        match self {
            SplitNode::Leaf(leaf) => {
                if &leaf.id == target {
                    let old_leaf = leaf.clone();
                    *self = SplitNode::Branch {
                        axis,
                        ratio: 0.5,
                        first: Box::new(SplitNode::Leaf(old_leaf)),
                        second: Box::new(SplitNode::Leaf(new_leaf)),
                    };
                    true
                } else {
                    false
                }
            }
            SplitNode::Branch { first, second, .. } => {
                if first.split_leaf(target, axis, new_leaf.clone()) {
                    true
                } else {
                    second.split_leaf(target, axis, new_leaf)
                }
            }
        }
    }

    /// Removes `target` from the tree, collapsing its parent branch into the sibling.
    pub fn remove_leaf(&mut self, target: &SplitId) -> RemoveResult {
        match self {
            SplitNode::Leaf(leaf) => {
                if &leaf.id == target {
                    RemoveResult::RemovedRoot
                } else {
                    RemoveResult::NotFound
                }
            }
            SplitNode::Branch { first, second, .. } => {
                if matches!(first.as_ref(), SplitNode::Leaf(l) if &l.id == target) {
                    let replacement = second.as_ref().clone();
                    let next_focus = replacement.first_leaf_id();
                    *self = replacement;
                    return RemoveResult::Removed { next_focus };
                }
                if matches!(second.as_ref(), SplitNode::Leaf(l) if &l.id == target) {
                    let replacement = first.as_ref().clone();
                    let next_focus = replacement.first_leaf_id();
                    *self = replacement;
                    return RemoveResult::Removed { next_focus };
                }
                match first.remove_leaf(target) {
                    RemoveResult::Removed { next_focus } => RemoveResult::Removed { next_focus },
                    RemoveResult::RemovedRoot => unreachable!("checked direct leaf children"),
                    RemoveResult::NotFound => match second.remove_leaf(target) {
                        RemoveResult::Removed { next_focus } => {
                            RemoveResult::Removed { next_focus }
                        }
                        RemoveResult::RemovedRoot => unreachable!("checked direct leaf children"),
                        RemoveResult::NotFound => RemoveResult::NotFound,
                    },
                }
            }
        }
    }

    /// Extracts `target` (returning the owned `SplitLeaf`) while collapsing its parent branch
    /// into the sibling, mirroring `remove_leaf`.
    pub fn extract_leaf(&mut self, target: &SplitId) -> ExtractResult {
        match self {
            SplitNode::Leaf(leaf) => {
                if &leaf.id == target {
                    ExtractResult::ExtractedRoot(leaf.clone())
                } else {
                    ExtractResult::NotFound
                }
            }
            SplitNode::Branch { first, second, .. } => {
                if let SplitNode::Leaf(l) = first.as_ref() {
                    if &l.id == target {
                        let extracted = l.clone();
                        let replacement = second.as_ref().clone();
                        let next_focus = replacement.first_leaf_id();
                        *self = replacement;
                        return ExtractResult::Extracted {
                            leaf: extracted,
                            next_focus,
                        };
                    }
                }
                if let SplitNode::Leaf(l) = second.as_ref() {
                    if &l.id == target {
                        let extracted = l.clone();
                        let replacement = first.as_ref().clone();
                        let next_focus = replacement.first_leaf_id();
                        *self = replacement;
                        return ExtractResult::Extracted {
                            leaf: extracted,
                            next_focus,
                        };
                    }
                }
                match first.extract_leaf(target) {
                    res @ ExtractResult::Extracted { .. } => res,
                    ExtractResult::ExtractedRoot(_) => unreachable!("checked direct leaf children"),
                    ExtractResult::NotFound => match second.extract_leaf(target) {
                        res @ ExtractResult::Extracted { .. } => res,
                        ExtractResult::ExtractedRoot(_) => {
                            unreachable!("checked direct leaf children")
                        }
                        ExtractResult::NotFound => ExtractResult::NotFound,
                    },
                }
            }
        }
    }

    /// Rearranges all leaves in this tree according to `preset`, preserving every leaf.
    pub fn apply_layout(&mut self, preset: LayoutPreset) {
        let leaves: Vec<SplitLeaf> = self.leaves().into_iter().cloned().collect();
        if leaves.len() <= 1 {
            return;
        }
        *self = match preset {
            LayoutPreset::EvenHorizontal => build_even_balanced(Axis::Horizontal, leaves),
            LayoutPreset::EvenVertical => build_even_balanced(Axis::Vertical, leaves),
            LayoutPreset::MainHorizontal => {
                let mut iter = leaves.into_iter();
                let main = iter.next().expect("len > 1");
                let rest: Vec<SplitLeaf> = iter.collect();
                SplitNode::Branch {
                    axis: Axis::Vertical,
                    ratio: 0.6,
                    first: Box::new(SplitNode::Leaf(main)),
                    second: Box::new(build_even_balanced(Axis::Horizontal, rest)),
                }
            }
            LayoutPreset::MainVertical => {
                let mut iter = leaves.into_iter();
                let main = iter.next().expect("len > 1");
                let rest: Vec<SplitLeaf> = iter.collect();
                SplitNode::Branch {
                    axis: Axis::Horizontal,
                    ratio: 0.6,
                    first: Box::new(SplitNode::Leaf(main)),
                    second: Box::new(build_even_balanced(Axis::Vertical, rest)),
                }
            }
            LayoutPreset::Tiled => {
                let n = leaves.len();
                let cols = (n as f32).sqrt().ceil() as usize;
                let mut row_nodes = Vec::new();
                for chunk in leaves.chunks(cols.max(1)) {
                    row_nodes.push(build_even_balanced(Axis::Horizontal, chunk.to_vec()));
                }
                build_even_nodes(Axis::Vertical, row_nodes)
            }
        };
    }

    /// Resizes the ancestor divider corresponding to `dir` relative to `target`.
    pub fn resize_leaf(&mut self, target: &SplitId, dir: Direction, delta: f32) -> bool {
        if !delta.is_finite() {
            return false;
        }
        let wanted_axis = match dir {
            Direction::Left | Direction::Right => Axis::Horizontal,
            Direction::Up | Direction::Down => Axis::Vertical,
        };
        let signed_delta = match dir {
            Direction::Left | Direction::Up => -delta.abs(),
            Direction::Right | Direction::Down => delta.abs(),
        };

        // Collect path from root to target: (branch_path, branch_axis, target_in_first)
        let mut steps = Vec::new();
        if !self.find_branch_path(target, &mut Vec::new(), &mut steps) {
            return false;
        }

        // Prefer deepest matching branch where target is in `first`, otherwise deepest matching branch.
        let chosen = steps
            .iter()
            .rev()
            .find(|(_, axis, in_first)| *axis == wanted_axis && *in_first)
            .or_else(|| steps.iter().rev().find(|(_, axis, _)| *axis == wanted_axis));

        let Some((branch_path, _, _)) = chosen else {
            return false;
        };

        self.adjust_branch_ratio(branch_path, signed_delta)
    }

    fn find_branch_path(
        &self,
        target: &SplitId,
        cur_path: &mut Vec<bool>,
        out: &mut Vec<(Vec<bool>, Axis, bool)>,
    ) -> bool {
        match self {
            SplitNode::Leaf(leaf) => &leaf.id == target,
            SplitNode::Branch {
                axis,
                first,
                second,
                ..
            } => {
                if first.contains_leaf(target) {
                    out.push((cur_path.clone(), *axis, true));
                    cur_path.push(false);
                    let found = first.find_branch_path(target, cur_path, out);
                    cur_path.pop();
                    found
                } else if second.contains_leaf(target) {
                    out.push((cur_path.clone(), *axis, false));
                    cur_path.push(true);
                    let found = second.find_branch_path(target, cur_path, out);
                    cur_path.pop();
                    found
                } else {
                    false
                }
            }
        }
    }

    fn adjust_branch_ratio(&mut self, path: &[bool], delta: f32) -> bool {
        if !delta.is_finite() {
            return false;
        }
        match self {
            SplitNode::Leaf(_) => false,
            SplitNode::Branch {
                ratio,
                first,
                second,
                ..
            } => {
                if path.is_empty() {
                    let base = sanitize_ratio(*ratio);
                    *ratio = (base + delta).clamp(0.1, 0.9);
                    true
                } else if !path[0] {
                    first.adjust_branch_ratio(&path[1..], delta)
                } else {
                    second.adjust_branch_ratio(&path[1..], delta)
                }
            }
        }
    }

    /// Sets the split ratio (clamped to `0.1..=0.9`) for the branch addressed by `path`.
    /// Non-finite values (`NaN`, `±inf`) are rejected.
    pub fn set_branch_ratio(&mut self, path: &[bool], new_ratio: f32) -> bool {
        if !new_ratio.is_finite() {
            return false;
        }
        match self {
            SplitNode::Leaf(_) => false,
            SplitNode::Branch {
                ratio,
                first,
                second,
                ..
            } => {
                if path.is_empty() {
                    *ratio = new_ratio.clamp(0.1, 0.9);
                    true
                } else if !path[0] {
                    first.set_branch_ratio(&path[1..], new_ratio)
                } else {
                    second.set_branch_ratio(&path[1..], new_ratio)
                }
            }
        }
    }

    /// Finds the closest neighbor leaf in `dir` given the computed layout inside `area`.
    pub fn focus_direction(
        &self,
        area: Rect,
        current: &SplitId,
        dir: Direction,
    ) -> Option<SplitId> {
        let (rects, _) = self.compute_layout(area);
        let (_, cur) = rects.iter().find(|(id, _)| id == current)?;

        let cur_cx = cur.x as i32 + cur.width as i32 / 2;
        let cur_cy = cur.y as i32 + cur.height as i32 / 2;

        let mut best: Option<(bool, i32, i32, SplitId)> = None;

        for (id, cand) in &rects {
            if id == current {
                continue;
            }
            let (in_dir, edge_dist, has_overlap) = match dir {
                Direction::Left => (
                    cand.right() <= cur.x,
                    cur.x as i32 - cand.right() as i32,
                    ranges_overlap(cur.y, cur.bottom(), cand.y, cand.bottom()),
                ),
                Direction::Right => (
                    cand.x >= cur.right(),
                    cand.x as i32 - cur.right() as i32,
                    ranges_overlap(cur.y, cur.bottom(), cand.y, cand.bottom()),
                ),
                Direction::Up => (
                    cand.bottom() <= cur.y,
                    cur.y as i32 - cand.bottom() as i32,
                    ranges_overlap(cur.x, cur.right(), cand.x, cand.right()),
                ),
                Direction::Down => (
                    cand.y >= cur.bottom(),
                    cand.y as i32 - cur.bottom() as i32,
                    ranges_overlap(cur.x, cur.right(), cand.x, cand.right()),
                ),
            };
            if !in_dir {
                continue;
            }

            let cand_cx = cand.x as i32 + cand.width as i32 / 2;
            let cand_cy = cand.y as i32 + cand.height as i32 / 2;
            let center_dist = (cand_cx - cur_cx).abs() + (cand_cy - cur_cy).abs();

            let key = (!has_overlap, edge_dist, center_dist);
            match &best {
                None => best = Some((!has_overlap, edge_dist, center_dist, id.clone())),
                Some((b_no_ov, b_edge, b_center, _)) => {
                    if key < (*b_no_ov, *b_edge, *b_center) {
                        best = Some((!has_overlap, edge_dist, center_dist, id.clone()));
                    }
                }
            }
        }

        best.map(|(_, _, _, id)| id)
    }
}

fn ranges_overlap(a_start: u16, a_end: u16, b_start: u16, b_end: u16) -> bool {
    a_start < b_end && b_start < a_end
}

fn build_even_balanced(axis: Axis, leaves: Vec<SplitLeaf>) -> SplitNode {
    let nodes = leaves.into_iter().map(SplitNode::Leaf).collect();
    build_even_nodes(axis, nodes)
}

fn build_even_nodes(axis: Axis, mut nodes: Vec<SplitNode>) -> SplitNode {
    debug_assert!(!nodes.is_empty());
    if nodes.len() == 1 {
        return nodes.pop().unwrap();
    }
    let len = nodes.len();
    let mid = len / 2;
    let right = nodes.split_off(mid);
    let ratio = (mid as f32 / len as f32).clamp(0.1, 0.9);
    SplitNode::Branch {
        axis,
        ratio,
        first: Box::new(build_even_nodes(axis, nodes)),
        second: Box::new(build_even_nodes(axis, right)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn leaf(name: &str) -> SplitLeaf {
        SplitLeaf::new(SplitId::from(name), PathBuf::from("/tmp"))
    }

    #[test]
    fn bsp_split_layout_and_remove() {
        let mut tree = SplitNode::Leaf(leaf("a"));
        assert!(tree.split_leaf(&SplitId::from("a"), Axis::Horizontal, leaf("b")));
        assert!(tree.split_leaf(&SplitId::from("b"), Axis::Vertical, leaf("c")));
        assert_eq!(tree.leaf_count(), 3);

        let area = Rect::new(0, 0, 101, 41);
        let (rects, borders) = tree.compute_layout(area);
        assert_eq!(rects.len(), 3);
        assert_eq!(borders.len(), 2);

        let map: std::collections::HashMap<_, _> = rects.into_iter().collect();
        let ra = map[&SplitId::from("a")];
        let rb = map[&SplitId::from("b")];
        let rc = map[&SplitId::from("c")];

        assert_eq!(ra, Rect::new(0, 0, 50, 41));
        assert_eq!(rb, Rect::new(51, 0, 50, 20));
        assert_eq!(rc, Rect::new(51, 21, 50, 20));

        // Focus navigation
        assert_eq!(
            tree.focus_direction(area, &SplitId::from("a"), Direction::Right),
            Some(SplitId::from("b"))
        );
        assert_eq!(
            tree.focus_direction(area, &SplitId::from("b"), Direction::Down),
            Some(SplitId::from("c"))
        );
        assert_eq!(
            tree.focus_direction(area, &SplitId::from("c"), Direction::Up),
            Some(SplitId::from("b"))
        );
        assert_eq!(
            tree.focus_direction(area, &SplitId::from("c"), Direction::Left),
            Some(SplitId::from("a"))
        );

        // Resize
        assert!(tree.resize_leaf(&SplitId::from("a"), Direction::Right, 0.2));
        let (rects2, _) = tree.compute_layout(area);
        let ra2 = rects2
            .iter()
            .find(|(id, _)| id == &SplitId::from("a"))
            .unwrap()
            .1;
        assert!(ra2.width > ra.width);

        // Border ratio set clamped
        assert!(tree.set_branch_ratio(&[], 0.99));
        let (rects3, _) = tree.compute_layout(area);
        let ra3 = rects3
            .iter()
            .find(|(id, _)| id == &SplitId::from("a"))
            .unwrap()
            .1;
        assert_eq!(ra3.width, 90);

        // Remove leaf
        assert_eq!(
            tree.remove_leaf(&SplitId::from("b")),
            RemoveResult::Removed {
                next_focus: SplitId::from("c")
            }
        );
        assert_eq!(tree.leaf_count(), 2);
        assert_eq!(
            tree.remove_leaf(&SplitId::from("c")),
            RemoveResult::Removed {
                next_focus: SplitId::from("a")
            }
        );
        assert_eq!(
            tree.remove_leaf(&SplitId::from("a")),
            RemoveResult::RemovedRoot
        );
    }

    #[test]
    fn rejects_non_finite_ratios_and_handles_extreme_rects() {
        let mut tree = SplitNode::Leaf(leaf("a"));
        assert!(tree.split_leaf(&SplitId::from("a"), Axis::Horizontal, leaf("b")));

        // NaN and Inf updates are rejected and do not poison ratio.
        assert!(!tree.set_branch_ratio(&[], f32::NAN));
        assert!(!tree.set_branch_ratio(&[], f32::INFINITY));
        assert!(!tree.set_branch_ratio(&[], f32::NEG_INFINITY));
        assert!(!tree.resize_leaf(&SplitId::from("a"), Direction::Right, f32::NAN));
        assert!(!tree.resize_leaf(&SplitId::from("a"), Direction::Right, f32::INFINITY));

        if let SplitNode::Branch { ratio, .. } = &tree {
            assert!((*ratio - 0.5).abs() < f32::EPSILON);
        } else {
            panic!("expected branch");
        }

        // Pre-poisoned NaN ratio still sanitizes cleanly during layout & subsequent resize.
        if let SplitNode::Branch { ratio, .. } = &mut tree {
            *ratio = f32::NAN;
        }
        let (rects, borders) = tree.compute_layout(Rect::new(0, 0, 101, 20));
        assert_eq!(rects[0].1.width, 50);
        assert_eq!(rects[1].1.width, 50);
        assert_eq!(borders.len(), 1);
        assert!(tree.resize_leaf(&SplitId::from("a"), Direction::Right, 0.1));
        if let SplitNode::Branch { ratio, .. } = &tree {
            assert!((*ratio - 0.6).abs() < 1e-5);
        }

        // Extreme coordinates near u16::MAX do not panic.
        let (extreme_rects, extreme_borders) =
            tree.compute_layout(Rect::new(u16::MAX - 2, u16::MAX - 2, 10, 10));
        assert_eq!(extreme_rects.len(), 2);
        assert_eq!(extreme_borders.len(), 1);

        // Zero-height horizontal split does not emit 0-length border segment.
        let (zero_h_rects, zero_h_borders) = tree.compute_layout(Rect::new(0, 0, 10, 0));
        assert_eq!(zero_h_rects.len(), 2);
        assert!(zero_h_borders.is_empty());

        // Zero-width vertical split does not emit 0-length border segment.
        let mut vtree = SplitNode::Leaf(leaf("x"));
        vtree.split_leaf(&SplitId::from("x"), Axis::Vertical, leaf("y"));
        let (zero_w_rects, zero_w_borders) = vtree.compute_layout(Rect::new(0, 0, 0, 10));
        assert_eq!(zero_w_rects.len(), 2);
        assert!(zero_w_borders.is_empty());
    }

    #[test]
    fn extract_leaf_and_apply_layout_presets() {
        // extract_leaf on root, nested, and missing
        let mut root_only = SplitNode::Leaf(leaf("only"));
        assert_eq!(
            root_only.extract_leaf(&SplitId::from("missing")),
            ExtractResult::NotFound
        );
        assert_eq!(
            root_only.extract_leaf(&SplitId::from("only")),
            ExtractResult::ExtractedRoot(leaf("only"))
        );

        let mut tree = SplitNode::Leaf(leaf("a"));
        tree.split_leaf(&SplitId::from("a"), Axis::Horizontal, leaf("b"));
        tree.split_leaf(&SplitId::from("b"), Axis::Vertical, leaf("c"));
        assert_eq!(
            tree.extract_leaf(&SplitId::from("b")),
            ExtractResult::Extracted {
                leaf: leaf("b"),
                next_focus: SplitId::from("c"),
            }
        );
        assert_eq!(tree.leaf_count(), 2);
        assert!(tree.contains_leaf(&SplitId::from("a")));
        assert!(tree.contains_leaf(&SplitId::from("c")));

        // Apply all 5 presets across n = 1, 2, 3, 4, 5 leaves
        let area = Rect::new(0, 0, 120, 40);
        for n in 1..=5 {
            let ids: Vec<String> = (1..=n).map(|i| format!("s{i}")).collect();
            for &preset in LayoutPreset::ALL {
                let mut t = SplitNode::Leaf(leaf(&ids[0]));
                for id in &ids[1..] {
                    t.split_leaf(&SplitId::from(ids[0].as_str()), Axis::Horizontal, leaf(id));
                }
                t.apply_layout(preset);
                assert_eq!(t.leaf_count(), n);
                let (rects, _) = t.compute_layout(area);
                assert_eq!(rects.len(), n);
                for id in &ids {
                    let sid = SplitId::from(id.as_str());
                    assert!(
                        rects.iter().any(|(rid, r)| rid == &sid && r.width > 0 && r.height > 0),
                        "preset {preset:?} n={n} missing or zero-sized rect for {id}"
                    );
                }
                // No two rects overlap
                for i in 0..rects.len() {
                    for j in (i + 1)..rects.len() {
                        let a = rects[i].1;
                        let b = rects[j].1;
                        let overlap_x = a.x < b.right() && b.x < a.right();
                        let overlap_y = a.y < b.bottom() && b.y < a.bottom();
                        assert!(
                            !(overlap_x && overlap_y),
                            "preset {preset:?} n={n} overlapping rects: {a:?} vs {b:?}"
                        );
                    }
                }
            }
        }
    }
}
