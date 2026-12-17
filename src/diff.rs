use similar::{DiffTag, TextDiff};
use std::collections::{BTreeMap, BTreeSet};

pub const CONTEXT_LINES: usize = 3;

pub fn split_lines(text: &str) -> Vec<String> {
    text.split_inclusive('\n').map(str::to_string).collect()
}

fn text_diff(old: &[String], new: &[String]) -> Vec<similar::DiffOp> {
    let old_refs: Vec<&str> = old.iter().map(String::as_str).collect();
    let new_refs: Vec<&str> = new.iter().map(String::as_str).collect();
    let diff = TextDiff::from_slices(&old_refs, &new_refs);
    diff.ops().to_vec()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineTag {
    Equal,
    Delete,
    Insert,
}

#[derive(Clone, Debug)]
pub struct DiffLine {
    pub tag: LineTag,
    pub text: String,
    pub old_no: Option<usize>,
    pub new_no: Option<usize>,
    /// 该行之前（old 序列中）的行数，用作插入位置的锚点。
    pub old_pos: usize,
    pub new_pos: usize,
    /// 变更行所属的 hunk；上下文行和未变更行为 None。
    pub hunk: Option<usize>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct HunkInfo {
    pub id: usize,
    pub old_range: std::ops::Range<usize>,
    pub new_range: std::ops::Range<usize>,
    /// `lines` 中用于展示的区间（含上下文）。
    pub display_start: usize,
    pub display_end: usize,
    pub added: usize,
    pub removed: usize,
}

#[derive(Clone, Debug)]
pub struct TwoWayDiff {
    pub lines: Vec<DiffLine>,
    pub hunks: Vec<HunkInfo>,
}

impl TwoWayDiff {
    pub fn from_text(old: &str, new: &str) -> Self {
        let old_lines = split_lines(old);
        let new_lines = split_lines(new);
        let ops = text_diff(&old_lines, &new_lines);
        let mut lines: Vec<DiffLine> = Vec::new();
        for op in &ops {
            match *op {
                similar::DiffOp::Equal {
                    old_index,
                    new_index,
                    len,
                } => {
                    for i in 0..len {
                        lines.push(DiffLine {
                            tag: LineTag::Equal,
                            text: old_lines[old_index + i].clone(),
                            old_no: Some(old_index + i + 1),
                            new_no: Some(new_index + i + 1),
                            old_pos: old_index + i,
                            new_pos: new_index + i,
                            hunk: None,
                        });
                    }
                }
                similar::DiffOp::Delete {
                    old_index,
                    old_len,
                    new_index,
                } => {
                    for i in 0..old_len {
                        lines.push(DiffLine {
                            tag: LineTag::Delete,
                            text: old_lines[old_index + i].clone(),
                            old_no: Some(old_index + i + 1),
                            new_no: None,
                            old_pos: old_index + i,
                            new_pos: new_index,
                            hunk: None,
                        });
                    }
                }
                similar::DiffOp::Insert {
                    old_index,
                    new_index,
                    new_len,
                } => {
                    for i in 0..new_len {
                        lines.push(DiffLine {
                            tag: LineTag::Insert,
                            text: new_lines[new_index + i].clone(),
                            old_no: None,
                            new_no: Some(new_index + i + 1),
                            old_pos: old_index,
                            new_pos: new_index + i,
                            hunk: None,
                        });
                    }
                }
                similar::DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => {
                    for i in 0..old_len {
                        lines.push(DiffLine {
                            tag: LineTag::Delete,
                            text: old_lines[old_index + i].clone(),
                            old_no: Some(old_index + i + 1),
                            new_no: None,
                            old_pos: old_index + i,
                            new_pos: new_index,
                            hunk: None,
                        });
                    }
                    for i in 0..new_len {
                        lines.push(DiffLine {
                            tag: LineTag::Insert,
                            text: new_lines[new_index + i].clone(),
                            old_no: None,
                            new_no: Some(new_index + i + 1),
                            old_pos: old_index + old_len,
                            new_pos: new_index + i,
                            hunk: None,
                        });
                    }
                }
            }
        }

        let change_indices: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| (l.tag != LineTag::Equal).then_some(i))
            .collect();
        let mut hunks = Vec::new();
        if !change_indices.is_empty() {
            // 将间隔不超过 2*CONTEXT 的变更行合并为一个 hunk。
            let mut clusters: Vec<Vec<usize>> = Vec::new();
            for idx in change_indices {
                if let Some(last_cluster) = clusters.last_mut() {
                    let prev = *last_cluster.last().unwrap();
                    let equal_between = idx - prev - 1;
                    if equal_between <= 2 * CONTEXT_LINES {
                        last_cluster.push(idx);
                        continue;
                    }
                }
                clusters.push(vec![idx]);
            }
            for (id, cluster) in clusters.into_iter().enumerate() {
                let first = *cluster.first().unwrap();
                let last = *cluster.last().unwrap();
                for &idx in &cluster {
                    lines[idx].hunk = Some(id);
                }
                let mut display_start = first;
                let mut count = 0;
                while display_start > 0
                    && count < CONTEXT_LINES
                    && lines[display_start - 1].tag == LineTag::Equal
                {
                    display_start -= 1;
                    count += 1;
                }
                let mut display_end = last + 1;
                count = 0;
                while display_end < lines.len()
                    && count < CONTEXT_LINES
                    && lines[display_end].tag == LineTag::Equal
                {
                    display_end += 1;
                    count += 1;
                }
                let first_line = &lines[first];
                let last_line = &lines[last];
                let old_start = first_line.old_pos;
                let new_start = first_line.new_pos;
                let removed = cluster
                    .iter()
                    .filter(|&&i| lines[i].tag == LineTag::Delete)
                    .count();
                let added = cluster
                    .iter()
                    .filter(|&&i| lines[i].tag == LineTag::Insert)
                    .count();
                let old_end = last_line.old_pos + usize::from(last_line.tag == LineTag::Delete);
                let new_end = last_line.new_pos + usize::from(last_line.tag == LineTag::Insert);
                hunks.push(HunkInfo {
                    id,
                    old_range: old_start..old_end,
                    new_range: new_start..new_end,
                    display_start,
                    display_end,
                    added,
                    removed,
                });
            }
        }
        Self { lines, hunks }
    }

    /// 按选中的 hunk 从 old（仓库）组装出结果：选中的块采用 new（home），未选中的保留 old。
    pub fn apply(&self, selected: &BTreeSet<usize>) -> Vec<u8> {
        let mut out = String::new();
        for line in &self.lines {
            match line.tag {
                LineTag::Equal => out.push_str(&line.text),
                LineTag::Delete => {
                    if !line.hunk.is_some_and(|h| selected.contains(&h)) {
                        out.push_str(&line.text);
                    }
                }
                LineTag::Insert => {
                    if line.hunk.is_some_and(|h| selected.contains(&h)) {
                        out.push_str(&line.text);
                    }
                }
            }
        }
        out.into_bytes()
    }
}

#[derive(Clone, Debug)]
struct SideChange {
    old_start: usize,
    old_end: usize,
    new_end: usize,
    new_lines: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Ours,
    Theirs,
}

#[derive(Clone, Debug)]
struct TaggedChange {
    side: Side,
    change: SideChange,
}

fn side_changes(base: &[String], side: &[String]) -> Vec<SideChange> {
    let ops = text_diff(base, side);
    let mut changes: Vec<SideChange> = Vec::new();
    for op in ops {
        if op.tag() == DiffTag::Equal {
            continue;
        }
        let old_range = op.old_range();
        let new_range = op.new_range();
        let new_lines = side[new_range.clone()].to_vec();
        if let Some(last) = changes.last_mut()
            && last.old_end == old_range.start
            && last.new_end == new_range.start
        {
            last.old_end = old_range.end;
            last.new_end = new_range.end;
            last.new_lines.extend(new_lines);
            continue;
        }
        changes.push(SideChange {
            old_start: old_range.start,
            old_end: old_range.end,
            new_end: new_range.end,
            new_lines,
        });
    }
    changes
}

fn overlaps(a: &SideChange, b: &SideChange) -> bool {
    let a_insert = a.old_start == a.old_end;
    let b_insert = b.old_start == b.old_end;
    match (a_insert, b_insert) {
        (true, true) => a.old_start == b.old_start,
        (true, false) => b.old_start <= a.old_start && a.old_start < b.old_end,
        (false, true) => a.old_start <= b.old_start && b.old_start < a.old_end,
        (false, false) => a.old_start < b.old_end && b.old_start < a.old_end,
    }
}

fn render_region(
    base: &[String],
    mut changes: Vec<&SideChange>,
    start: usize,
    end: usize,
) -> Vec<String> {
    changes.sort_by_key(|c| (c.old_start, c.old_end));
    let mut out = Vec::new();
    let mut cursor = start;
    for change in changes {
        if change.old_start > cursor {
            out.extend(base[cursor..change.old_start].iter().cloned());
        }
        out.extend(change.new_lines.iter().cloned());
        cursor = cursor.max(change.old_end);
    }
    if cursor < end {
        out.extend(base[cursor..end].iter().cloned());
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeEventKind {
    OursOnly,
    TheirsChange,
    Conflict,
}

#[derive(Clone, Debug)]
pub struct MergeEvent {
    pub id: usize,
    pub kind: MergeEventKind,
    pub base_start: usize,
    pub base_end: usize,
    /// 该区域在 base 中的原始行。
    pub base_lines: Vec<String>,
    /// 该区域应用 ours 的改动后的内容。
    pub ours_lines: Vec<String>,
    /// 该区域应用 theirs（home）的改动后的内容；OursOnly 事件中等于 base_lines。
    pub theirs_lines: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    KeepOurs,
    TakeTheirs,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreeWayError {
    UnresolvedConflicts(Vec<usize>),
    EventOverlap,
}

#[derive(Clone, Debug)]
pub struct ThreeWayDiff {
    pub base_lines: Vec<String>,
    /// 按 base 位置排序的事件，覆盖全部非未改内容。
    pub events: Vec<MergeEvent>,
}

impl ThreeWayDiff {
    pub fn from_texts(base: &str, ours: &str, theirs: &str) -> Self {
        let base_lines = split_lines(base);
        let ours_lines = split_lines(ours);
        let theirs_lines = split_lines(theirs);
        let ours_changes = side_changes(&base_lines, &ours_lines);
        let theirs_changes = side_changes(&base_lines, &theirs_lines);

        let all: Vec<TaggedChange> = ours_changes
            .iter()
            .cloned()
            .map(|change| TaggedChange {
                side: Side::Ours,
                change,
            })
            .chain(theirs_changes.iter().cloned().map(|change| TaggedChange {
                side: Side::Theirs,
                change,
            }))
            .collect();

        let mut parent: Vec<usize> = (0..all.len()).collect();
        fn find(parent: &mut [usize], mut x: usize) -> usize {
            while parent[x] != x {
                parent[x] = parent[parent[x]];
                x = parent[x];
            }
            x
        }
        let n_ours = ours_changes.len();
        for i in 0..n_ours {
            for j in n_ours..all.len() {
                if overlaps(&all[i].change, &all[j].change) {
                    let ri = find(&mut parent, i);
                    let rj = find(&mut parent, j);
                    if ri != rj {
                        parent[rj] = ri;
                    }
                }
            }
        }

        let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for i in 0..all.len() {
            let root = find(&mut parent, i);
            groups.entry(root).or_default().push(i);
        }

        let mut events = Vec::new();
        for members in groups.values() {
            let mut ours: Vec<&SideChange> = Vec::new();
            let mut theirs: Vec<&SideChange> = Vec::new();
            for &idx in members {
                match all[idx].side {
                    Side::Ours => ours.push(&all[idx].change),
                    Side::Theirs => theirs.push(&all[idx].change),
                }
            }
            let start = members
                .iter()
                .map(|&i| all[i].change.old_start)
                .min()
                .unwrap_or(0);
            let end = members
                .iter()
                .map(|&i| all[i].change.old_end)
                .max()
                .unwrap_or(0);
            let base_slice = base_lines[start..end].to_vec();
            let ours_rendered = render_region(&base_lines, ours.clone(), start, end);
            let theirs_rendered = render_region(&base_lines, theirs.clone(), start, end);
            let kind = match (ours.is_empty(), theirs.is_empty()) {
                (true, false) => MergeEventKind::TheirsChange,
                (false, true) => MergeEventKind::OursOnly,
                (false, false) => MergeEventKind::Conflict,
                (true, true) => continue,
            };
            let theirs_lines = if kind == MergeEventKind::OursOnly {
                base_slice.clone()
            } else {
                theirs_rendered
            };
            events.push(MergeEvent {
                id: 0,
                kind,
                base_start: start,
                base_end: end,
                base_lines: base_slice,
                ours_lines: ours_rendered,
                theirs_lines,
            });
        }
        events.sort_by_key(|e| (e.base_start, e.base_end));
        for (i, event) in events.iter_mut().enumerate() {
            event.id = i;
        }

        Self { base_lines, events }
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &MergeEvent> {
        self.events
            .iter()
            .filter(|e| e.kind == MergeEventKind::Conflict)
    }

    pub fn selectable(&self) -> impl Iterator<Item = &MergeEvent> {
        self.events
            .iter()
            .filter(|e| e.kind == MergeEventKind::TheirsChange)
    }

    /// 按选择组装结果。未解决的冲突返回 `UnresolvedConflicts`。
    pub fn apply(
        &self,
        selected_theirs: &BTreeSet<usize>,
        resolutions: &BTreeMap<usize, ConflictChoice>,
    ) -> Result<Vec<u8>, ThreeWayError> {
        let unresolved: Vec<usize> = self
            .conflicts()
            .filter(|e| !resolutions.contains_key(&e.id))
            .map(|e| e.id)
            .collect();
        if !unresolved.is_empty() {
            return Err(ThreeWayError::UnresolvedConflicts(unresolved));
        }

        let mut out = String::new();
        let mut cursor = 0usize;
        for event in &self.events {
            if event.base_start < cursor {
                return Err(ThreeWayError::EventOverlap);
            }
            if event.base_start > cursor {
                for line in &self.base_lines[cursor..event.base_start] {
                    out.push_str(line);
                }
            }
            match event.kind {
                MergeEventKind::OursOnly => {
                    for line in &event.ours_lines {
                        out.push_str(line);
                    }
                }
                MergeEventKind::TheirsChange => {
                    if selected_theirs.contains(&event.id) {
                        for line in &event.theirs_lines {
                            out.push_str(line);
                        }
                    } else {
                        for line in &event.base_lines {
                            out.push_str(line);
                        }
                    }
                }
                MergeEventKind::Conflict => {
                    let choice = resolutions[&event.id];
                    let lines = match choice {
                        ConflictChoice::KeepOurs => &event.ours_lines,
                        ConflictChoice::TakeTheirs => &event.theirs_lines,
                    };
                    for line in lines {
                        out.push_str(line);
                    }
                }
            }
            cursor = cursor.max(event.base_end);
        }
        if cursor < self.base_lines.len() {
            for line in &self.base_lines[cursor..] {
                out.push_str(line);
            }
        }
        Ok(out.into_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_way_hunks_apply_independently() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
        let new = "a\nB\nc\nd\ne\nf\ng\nh\ni\nJ\n";
        let diff = TwoWayDiff::from_text(old, new);
        assert_eq!(diff.hunks.len(), 2);
        assert_eq!(
            String::from_utf8(diff.apply(&BTreeSet::new())).unwrap(),
            old
        );
        let all: BTreeSet<usize> = diff.hunks.iter().map(|h| h.id).collect();
        assert_eq!(String::from_utf8(diff.apply(&all)).unwrap(), new);
        let mut only_first = BTreeSet::new();
        only_first.insert(0);
        assert_eq!(
            String::from_utf8(diff.apply(&only_first)).unwrap(),
            "a\nB\nc\nd\ne\nf\ng\nh\ni\nj\n"
        );
    }

    #[test]
    fn two_way_handles_append_and_no_final_newline() {
        let diff = TwoWayDiff::from_text("a\n", "a\nb");
        let all: BTreeSet<usize> = diff.hunks.iter().map(|h| h.id).collect();
        assert_eq!(String::from_utf8(diff.apply(&all)).unwrap(), "a\nb");
        assert_eq!(
            String::from_utf8(diff.apply(&BTreeSet::new())).unwrap(),
            "a\n"
        );
    }

    #[test]
    fn three_way_disjoint_changes_both_survive() {
        let base = "a\nb\nc\nd\ne\n";
        let ours = "a\nB\nc\nd\ne\n";
        let theirs = "a\nb\nc\nD\ne\n";
        let diff = ThreeWayDiff::from_texts(base, ours, theirs);
        assert!(diff.conflicts().next().is_none());
        let theirs_events: Vec<_> = diff.selectable().collect();
        assert_eq!(theirs_events.len(), 1);
        assert_eq!(diff.events.len(), 2);
        let selected: BTreeSet<usize> = theirs_events.iter().map(|e| e.id).collect();
        let out = diff.apply(&selected, &BTreeMap::new()).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "a\nB\nc\nD\ne\n");
        let out_unselected = diff.apply(&BTreeSet::new(), &BTreeMap::new()).unwrap();
        assert_eq!(String::from_utf8(out_unselected).unwrap(), ours);
    }

    #[test]
    fn three_way_overlap_is_conflict() {
        let base = "a\nb\nc\n";
        let ours = "a\nOURS\nc\n";
        let theirs = "a\nTHEIRS\nc\n";
        let diff = ThreeWayDiff::from_texts(base, ours, theirs);
        assert_eq!(diff.conflicts().count(), 1);
        let conflict = diff.conflicts().next().unwrap().clone();
        let err = diff.apply(&BTreeSet::new(), &BTreeMap::new()).unwrap_err();
        assert_eq!(err, ThreeWayError::UnresolvedConflicts(vec![conflict.id]));
        let mut res = BTreeMap::new();
        res.insert(conflict.id, ConflictChoice::KeepOurs);
        assert_eq!(
            String::from_utf8(diff.apply(&BTreeSet::new(), &res).unwrap()).unwrap(),
            ours
        );
        res.insert(conflict.id, ConflictChoice::TakeTheirs);
        assert_eq!(
            String::from_utf8(diff.apply(&BTreeSet::new(), &res).unwrap()).unwrap(),
            theirs
        );
    }

    #[test]
    fn three_way_same_insertion_point_conflicts() {
        let base = "a\nb\n";
        let ours = "a\nx\nb\n";
        let theirs = "a\ny\nb\n";
        let diff = ThreeWayDiff::from_texts(base, ours, theirs);
        assert_eq!(diff.conflicts().count(), 1);
        let mut res = BTreeMap::new();
        res.insert(
            diff.conflicts().next().unwrap().id,
            ConflictChoice::TakeTheirs,
        );
        let out = diff.apply(&BTreeSet::new(), &res).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), theirs);
    }
}
