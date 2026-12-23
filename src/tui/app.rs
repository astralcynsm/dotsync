use crate::apply::{self, FileAction, PlannedChange, TargetData};
use crate::check::{CheckReport, SecretFinding, SyntaxOutcome, check_content};
use crate::config::Config;
use crate::diff::{ConflictChoice, MergeEventKind, ThreeWayDiff, ThreeWayError, TwoWayDiff};
use crate::git::{self, HeadEntry, HeadKind};
use crate::paths::safe_join;
use crate::placeholder::{Placeholder, build_placeholder};
use crate::scan::{Candidate, ChangeKind, EntryData, EntryKind, ScanResult, scan};
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    List,
    Detail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    All,
    Added,
    Modified,
    Deleted,
}

impl Filter {
    fn next(self) -> Self {
        match self {
            Filter::All => Filter::Added,
            Filter::Added => Filter::Modified,
            Filter::Modified => Filter::Deleted,
            Filter::Deleted => Filter::All,
        }
    }

    fn matches(self, kind: ChangeKind) -> bool {
        match self {
            Filter::All => true,
            Filter::Added => kind == ChangeKind::Added,
            Filter::Modified => kind == ChangeKind::Modified,
            Filter::Deleted => kind == ChangeKind::Deleted,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Filter::All => "全部",
            Filter::Added => "新增",
            Filter::Modified => "修改",
            Filter::Deleted => "删除",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockRef {
    Whole,
    Hunk(usize),
    Event(usize),
}

#[derive(Clone, Debug)]
pub enum ListRow {
    Dir {
        rel: String,
        name: String,
        depth: usize,
        expanded: bool,
        /// 该目录下所有候选（按当前筛选，不受折叠影响）的状态索引。
        descendants: Vec<usize>,
    },
    File {
        state_idx: usize,
        rel: String,
        name: String,
        depth: usize,
    },
}

#[derive(Default)]
struct DirNode {
    dirs: BTreeMap<String, DirNode>,
    files: Vec<(String, usize)>,
}

fn insert_tree(node: &mut DirNode, parts: &[&str], idx: usize) {
    if parts.len() == 1 {
        node.files.push((parts[0].to_string(), idx));
        return;
    }
    let child = node.dirs.entry(parts[0].to_string()).or_default();
    insert_tree(child, &parts[1..], idx);
}

fn collect_descendants(node: &DirNode, out: &mut Vec<usize>) {
    for child in node.dirs.values() {
        collect_descendants(child, out);
    }
    for (_, idx) in &node.files {
        out.push(*idx);
    }
}

#[derive(Clone, Debug, Default)]
pub struct WholeState {
    pub selected: bool,
}

#[derive(Clone, Debug)]
pub enum DiffModel {
    Added(WholeState),
    Deleted(WholeState),
    ModifiedWhole(WholeState),
    ModeOnly(WholeState),
    TwoWay {
        diff: TwoWayDiff,
        selected: BTreeSet<usize>,
    },
    ThreeWay {
        diff: ThreeWayDiff,
        selected: BTreeSet<usize>,
        resolutions: BTreeMap<usize, ConflictChoice>,
    },
}

#[derive(Clone, Debug)]
pub struct CandidateState {
    pub candidate: Candidate,
    pub model: DiffModel,
    /// 针对 home 侧内容的密钥扫描结果。
    pub findings: Vec<SecretFinding>,
    pub placeholder: Option<Placeholder>,
    pub placeholder_selected: bool,
    pub secret_ack: bool,
    pub allow_secrets: bool,
    pub custom_override: Option<Vec<u8>>,
}

impl CandidateState {
    /// 当前文件是否有任何选择（含占位符、编辑器结果、hunk / 冲突取舍）。
    pub fn has_selection(&self) -> bool {
        if self.placeholder_selected || self.custom_override.is_some() {
            return true;
        }
        match &self.model {
            DiffModel::Added(w)
            | DiffModel::Deleted(w)
            | DiffModel::ModifiedWhole(w)
            | DiffModel::ModeOnly(w) => w.selected,
            DiffModel::TwoWay { selected, .. } => !selected.is_empty(),
            DiffModel::ThreeWay {
                selected,
                resolutions,
                ..
            } => !selected.is_empty() || !resolutions.is_empty(),
        }
    }

    pub fn blocks(&self) -> Vec<BlockRef> {
        match &self.model {
            DiffModel::Added(_)
            | DiffModel::Deleted(_)
            | DiffModel::ModifiedWhole(_)
            | DiffModel::ModeOnly(_) => vec![BlockRef::Whole],
            DiffModel::TwoWay { diff, .. } => {
                diff.hunks.iter().map(|h| BlockRef::Hunk(h.id)).collect()
            }
            DiffModel::ThreeWay { diff, .. } => diff
                .events
                .iter()
                .filter(|e| e.kind != MergeEventKind::OursOnly)
                .map(|e| BlockRef::Event(e.id))
                .collect(),
        }
    }

    pub fn is_flagged(&self) -> bool {
        !self.findings.is_empty()
    }
}

#[derive(Clone, Debug)]
pub enum PendingAction {
    ToggleBlock {
        state_idx: usize,
        block_cursor: usize,
    },
    SelectAll {
        state_idx: usize,
    },
    SetConflict {
        state_idx: usize,
        event_id: usize,
        choice: ConflictChoice,
    },
}

#[derive(Clone, Debug)]
pub struct ApplyBatch {
    pub plans: Vec<PlannedChange>,
    pub summaries: Vec<String>,
    pub warnings: Vec<String>,
    pub unconfirmed_secret_indices: Vec<usize>,
}

#[derive(Clone, Debug)]
pub struct BatchFailure {
    pub state_idx: usize,
    pub message: String,
    /// 若错误对应具体行号（例如冲突标记），用于跳转后定位。
    pub line: Option<usize>,
}

#[derive(Clone, Debug)]
pub enum Modal {
    Message {
        title: String,
        body: String,
    },
    SecretPrompt {
        state_idx: usize,
        findings: Vec<SecretFinding>,
        placeholder_available: bool,
        pending: Option<PendingAction>,
    },
    ConfirmApply(ApplyBatch),
    BatchError {
        state_idx: usize,
        message: String,
        editor_available: bool,
        line: Option<usize>,
    },
}

#[derive(Clone, Debug)]
pub struct EditorRequest {
    pub state_idx: usize,
    pub label: String,
    pub content: Vec<u8>,
}

pub enum KeyOutcome {
    Continue,
    Quit,
    Editor(EditorRequest),
}

pub struct App {
    pub home: PathBuf,
    pub repo: PathBuf,
    pub config: Config,
    pub states: Vec<CandidateState>,
    pub skipped: Vec<String>,
    pub filter: Filter,
    /// 手动展开的目录（home 相对路径）；默认全部折叠。
    pub expanded: BTreeSet<String>,
    /// 路径搜索关键字（大小写不敏感的子串匹配）。
    pub search: String,
    /// 是否正在输入搜索关键字。
    pub search_editing: bool,
    /// vim 风格数字前缀（例如 5j）。
    pub pending_count: usize,
    /// 已输入第一个 g，等待 gg。
    pub pending_g: bool,
    pub list_cursor: usize,
    /// 列表视口顶部行号；由渲染时的平滑滚动更新。
    pub list_scroll: Cell<usize>,
    pub focus: Focus,
    pub detail_cursor: usize,
    pub detail_scroll: usize,
    /// 详情正文允许的最大滚动偏移（渲染时计算并写入）。
    pub detail_scroll_cap: Cell<usize>,
    pub modal: Option<Modal>,
    pub status: String,
}

fn target_free(base: &Path, rel: &str) -> bool {
    match safe_join(base, rel) {
        Ok(path) => {
            matches!(fs::symlink_metadata(&path), Err(e) if e.kind() == ErrorKind::NotFound)
        }
        Err(_) => false,
    }
}

fn findings_for(rel: &str, data: Option<&EntryData>) -> Vec<SecretFinding> {
    match data {
        Some(d) if d.kind == EntryKind::Regular => crate::check::scan_secrets(rel, &d.content),
        _ => crate::check::scan_secrets(rel, &[]),
    }
}

fn placeholder_for(
    rel: &str,
    data: Option<&EntryData>,
    findings: &[SecretFinding],
    home: &Path,
    repo: &Path,
) -> Option<Placeholder> {
    if findings.is_empty() {
        return None;
    }
    let data = data?;
    if data.kind != EntryKind::Regular {
        return None;
    }
    let ph = build_placeholder(rel, data, findings)?;
    if target_free(home, &ph.rel) && target_free(repo, &ph.rel) && ph.rel != rel {
        Some(ph)
    } else {
        None
    }
}

fn head_base(repo: &Path, rel: &str) -> Option<Vec<u8>> {
    let entry: HeadEntry = git::head_entry(repo, rel).ok().flatten()?;
    match entry.kind {
        HeadKind::Regular { .. } => {
            if std::str::from_utf8(&entry.content).is_ok() {
                Some(entry.content)
            } else {
                None
            }
        }
        HeadKind::Symlink => None,
    }
}

#[allow(unused_assignments)]
fn build_state(candidate: Candidate, home: &Path, repo: &Path) -> CandidateState {
    let mut model = DiffModel::Added(WholeState::default());
    let mut findings = Vec::new();
    let mut placeholder = None;

    match candidate.kind {
        ChangeKind::Added => {
            findings = findings_for(&candidate.rel, candidate.home.as_ref());
            placeholder = placeholder_for(
                &candidate.rel,
                candidate.home.as_ref(),
                &findings,
                home,
                repo,
            );
            model = DiffModel::Added(WholeState::default());
        }
        ChangeKind::Deleted => {
            model = DiffModel::Deleted(WholeState::default());
        }
        ChangeKind::Modified => {
            let h = candidate.home.as_ref();
            let r = candidate.repo.as_ref();
            match (h, r) {
                (Some(hd), Some(rd)) => {
                    if hd.kind != rd.kind || hd.kind == EntryKind::Symlink {
                        findings = findings_for(&candidate.rel, Some(hd));
                        placeholder =
                            placeholder_for(&candidate.rel, Some(hd), &findings, home, repo);
                        model = DiffModel::ModifiedWhole(WholeState::default());
                    } else if hd.content == rd.content {
                        // 只有可执行位不同：不涉及内容/密钥。
                        model = DiffModel::ModeOnly(WholeState::default());
                    } else {
                        findings = findings_for(&candidate.rel, Some(hd));
                        placeholder =
                            placeholder_for(&candidate.rel, Some(hd), &findings, home, repo);
                        let home_text = std::str::from_utf8(&hd.content).ok();
                        let repo_text = std::str::from_utf8(&rd.content).ok();
                        match (home_text, repo_text) {
                            (Some(home_text), Some(repo_text)) => {
                                let use_three_way =
                                    head_base(repo, &candidate.rel).and_then(|base| {
                                        let base_text = String::from_utf8(base).ok()?;
                                        if base_text != repo_text {
                                            Some((
                                                base_text,
                                                repo_text.to_string(),
                                                home_text.to_string(),
                                            ))
                                        } else {
                                            None
                                        }
                                    });
                                if let Some((base, ours, theirs)) = use_three_way {
                                    model = DiffModel::ThreeWay {
                                        diff: ThreeWayDiff::from_texts(&base, &ours, &theirs),
                                        selected: BTreeSet::new(),
                                        resolutions: BTreeMap::new(),
                                    };
                                } else {
                                    model = DiffModel::TwoWay {
                                        diff: TwoWayDiff::from_text(repo_text, home_text),
                                        selected: BTreeSet::new(),
                                    };
                                }
                            }
                            _ => {
                                model = DiffModel::ModifiedWhole(WholeState::default());
                            }
                        }
                    }
                }
                _ => {
                    model = DiffModel::ModifiedWhole(WholeState::default());
                }
            }
        }
    }

    CandidateState {
        candidate,
        model,
        findings,
        placeholder,
        placeholder_selected: false,
        secret_ack: false,
        allow_secrets: false,
        custom_override: None,
    }
}

impl App {
    pub fn new(home: PathBuf, repo: PathBuf, config: Config, scan_result: ScanResult) -> Self {
        let states = scan_result
            .candidates
            .into_iter()
            .map(|c| build_state(c, &home, &repo))
            .collect();
        Self {
            home,
            repo,
            config,
            states,
            skipped: scan_result.skipped,
            filter: Filter::All,
            expanded: BTreeSet::new(),
            search: String::new(),
            search_editing: false,
            pending_count: 0,
            pending_g: false,
            list_cursor: 0,
            list_scroll: Cell::new(0),
            focus: Focus::List,
            detail_cursor: 0,
            detail_scroll: 0,
            detail_scroll_cap: Cell::new(0),
            modal: None,
            status: "j/k 移动，h/l 折叠/展开，Space 切换/目录全选，Enter 展开/详情，s 应用并暂存，q 退出"
                .to_string(),
        }
    }

    pub fn reload(&mut self) -> Result<()> {
        let result = scan(&self.home, &self.repo, &self.config)?;
        let home = self.home.clone();
        let repo = self.repo.clone();
        self.states = result
            .candidates
            .into_iter()
            .map(|c| build_state(c, &home, &repo))
            .collect();
        self.skipped = result.skipped;
        self.search.clear();
        self.search_editing = false;
        self.pending_count = 0;
        self.pending_g = false;
        self.list_cursor = 0;
        self.list_scroll.set(0);
        self.detail_cursor = 0;
        self.detail_scroll = 0;
        self.detail_scroll_cap.set(0);
        self.focus = Focus::List;
        Ok(())
    }

    pub fn visible_indices(&self) -> Vec<usize> {
        let needle = self.search.to_lowercase();
        self.states
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                self.filter.matches(s.candidate.kind)
                    && (needle.is_empty() || s.candidate.rel.to_lowercase().contains(&needle))
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn flatten_node(&self, node: &DirNode, prefix: &str, depth: usize, rows: &mut Vec<ListRow>) {
        for (name, child) in &node.dirs {
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let mut descendants = Vec::new();
            collect_descendants(child, &mut descendants);
            let expanded = !self.search.is_empty() || self.expanded.contains(&rel);
            rows.push(ListRow::Dir {
                rel: rel.clone(),
                name: name.clone(),
                depth,
                expanded,
                descendants,
            });
            if expanded {
                self.flatten_node(child, &rel, depth + 1, rows);
            }
        }
        for (name, state_idx) in &node.files {
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            rows.push(ListRow::File {
                state_idx: *state_idx,
                rel,
                name: name.clone(),
                depth,
            });
        }
    }

    /// 按当前筛选和折叠状态生成可见的目录 / 文件树行。
    pub fn list_rows(&self) -> Vec<ListRow> {
        let visible = self.visible_indices();
        if visible.is_empty() {
            return Vec::new();
        }
        let mut root = DirNode::default();
        for idx in visible {
            let rel = &self.states[idx].candidate.rel;
            let parts: Vec<&str> = rel.split('/').collect();
            insert_tree(&mut root, &parts, idx);
        }
        let mut rows = Vec::new();
        self.flatten_node(&root, "", 0, &mut rows);
        rows
    }

    pub fn current_row(&self) -> Option<ListRow> {
        self.list_rows().into_iter().nth(self.list_cursor)
    }

    pub fn current_state_idx(&self) -> Option<usize> {
        match self.current_row()? {
            ListRow::File { state_idx, .. } => Some(state_idx),
            ListRow::Dir { .. } => None,
        }
    }

    pub fn current_state(&self) -> Option<&CandidateState> {
        self.current_state_idx().and_then(|i| self.states.get(i))
    }

    fn clamp_cursor(&mut self) {
        let len = self.list_rows().len();
        if len == 0 {
            self.list_cursor = 0;
        } else if self.list_cursor >= len {
            self.list_cursor = len - 1;
        }
    }

    fn set_dir_expanded(&mut self, rel: &str, expanded: bool) {
        if expanded {
            self.expanded.insert(rel.to_string());
        } else {
            self.expanded.remove(rel);
        }
    }

    fn jump_to_parent_dir(&mut self, rel: &str) {
        let Some((parent, _)) = rel.rsplit_once('/') else {
            return;
        };
        let rows = self.list_rows();
        if let Some(pos) = rows
            .iter()
            .position(|row| matches!(row, ListRow::Dir { rel, .. } if rel == parent))
        {
            self.list_cursor = pos;
            self.detail_cursor = 0;
            self.detail_scroll = 0;
        }
    }

    fn tree_right(&mut self) {
        if self.focus != Focus::List {
            return;
        }
        if let Some(ListRow::Dir { rel, expanded, .. }) = self.current_row()
            && !expanded
        {
            self.set_dir_expanded(&rel, true);
            self.clamp_cursor();
            return;
        }
        // 已展开的目录或文件：l / 右方向切到右侧详情
        self.focus = Focus::Detail;
        self.detail_scroll = 0;
        self.clamp_detail_cursor();
    }

    fn tree_left(&mut self) {
        if self.focus != Focus::List {
            return;
        }
        match self.current_row() {
            Some(ListRow::Dir {
                rel,
                expanded: true,
                ..
            }) => {
                self.set_dir_expanded(&rel, false);
                self.clamp_cursor();
            }
            Some(ListRow::Dir { rel, .. }) => self.jump_to_parent_dir(&rel),
            Some(ListRow::File { rel, .. }) => self.jump_to_parent_dir(&rel),
            None => {}
        }
    }

    /// 把光标和详情跳到指定候选：切回全部筛选、清空搜索、展开祖先目录。
    /// `target_line` 用于把预览滚动到出问题的行附近。
    fn jump_to_state(&mut self, state_idx: usize, target_line: Option<usize>) {
        let Some(state) = self.states.get(state_idx) else {
            return;
        };
        if !self.filter.matches(state.candidate.kind) {
            self.filter = Filter::All;
        }
        self.search.clear();
        self.search_editing = false;
        let rel = state.candidate.rel.clone();
        let parts: Vec<&str> = rel.split('/').collect();
        let mut prefix = String::new();
        for comp in parts.iter().take(parts.len().saturating_sub(1)) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(comp);
            self.expanded.insert(prefix.clone());
        }
        let rows = self.list_rows();
        if let Some(pos) = rows
            .iter()
            .position(|row| matches!(row, ListRow::File { state_idx: si, .. } if *si == state_idx))
        {
            self.list_cursor = pos;
        }
        self.list_scroll.set(0);
        self.detail_cursor = 0;
        self.detail_scroll = 0;
        self.focus = Focus::Detail;
        let mut focused_conflict = false;
        if let DiffModel::ThreeWay {
            diff, resolutions, ..
        } = &self.states[state_idx].model
        {
            let blocks = self.states[state_idx].blocks();
            if let Some(pos) = blocks.iter().position(|block| match *block {
                BlockRef::Event(id) => diff.events.iter().any(|event| {
                    event.id == id
                        && event.kind == MergeEventKind::Conflict
                        && !resolutions.contains_key(&id)
                }),
                _ => false,
            }) {
                self.detail_cursor = pos;
                focused_conflict = true;
            }
        }
        if !focused_conflict && let Some(line) = target_line {
            self.focus_detail_line(state_idx, line);
        }
        self.clamp_detail_cursor();
        self.status = format!("已跳到 {rel}");
    }

    /// 把详情预览定位到指定文件行附近（用于冲突标记报错）。
    fn focus_detail_line(&mut self, state_idx: usize, line: usize) {
        let Some(state) = self.states.get(state_idx) else {
            return;
        };
        match &state.model {
            DiffModel::TwoWay { diff, .. } => {
                let mut found = None;
                for (block_idx, hunk) in diff.hunks.iter().enumerate() {
                    for (i, dl) in diff.lines[hunk.display_start..hunk.display_end]
                        .iter()
                        .enumerate()
                    {
                        if dl.new_no == Some(line) || dl.old_no == Some(line) {
                            found = Some((block_idx, 1 + i));
                            break;
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
                if let Some((block_idx, offset)) = found {
                    self.detail_cursor = block_idx;
                    self.detail_scroll = offset.saturating_sub(3);
                } else if !diff.hunks.is_empty() {
                    self.detail_cursor = 0;
                    self.detail_scroll = 0;
                }
            }
            DiffModel::Added(_)
            | DiffModel::ModifiedWhole(_)
            | DiffModel::ModeOnly(_)
            | DiffModel::Deleted(_) => {
                self.detail_cursor = 0;
                self.detail_scroll = line.saturating_sub(1).saturating_sub(3);
            }
            DiffModel::ThreeWay { .. } => {}
        }
    }

    fn select_all_state_force(&mut self, state_idx: usize) {
        let Some(state) = self.states.get_mut(state_idx) else {
            return;
        };
        if state.placeholder_selected {
            // 已经选择用占位符跳过真实文件，保持原选择。
            return;
        }
        state.custom_override = None;
        state.placeholder_selected = false;
        match &mut state.model {
            DiffModel::Added(w)
            | DiffModel::Deleted(w)
            | DiffModel::ModifiedWhole(w)
            | DiffModel::ModeOnly(w) => w.selected = true,
            DiffModel::TwoWay { diff, selected } => {
                selected.clear();
                selected.extend(diff.hunks.iter().map(|h| h.id));
            }
            DiffModel::ThreeWay { diff, selected, .. } => {
                selected.clear();
                selected.extend(diff.selectable().map(|e| e.id));
            }
        }
    }

    fn select_all_directory(&mut self, descendants: &[usize]) {
        let mut skipped = 0usize;
        let mut selected = 0usize;
        for &idx in descendants {
            let state = &self.states[idx];
            if state.placeholder_selected {
                selected += 1;
                continue;
            }
            if state.is_flagged() && !state.secret_ack {
                skipped += 1;
                continue;
            }
            self.select_all_state_force(idx);
            selected += 1;
        }
        self.status = if skipped > 0 {
            format!("已选择 {selected} 个文件；跳过 {skipped} 个未确认的疑似敏感文件（请逐个确认）")
        } else {
            format!("已选择目录下的 {selected} 个文件")
        };
    }

    fn clear_directory(&mut self, descendants: &[usize]) {
        for &idx in descendants {
            Self::clear_state_selection(&mut self.states[idx]);
        }
        self.status = format!("已清空目录下 {} 个文件的选择", descendants.len());
    }

    fn toggle_directory_selection(&mut self) {
        let Some(ListRow::Dir { descendants, .. }) = self.current_row() else {
            return;
        };
        let selectable: Vec<usize> = descendants
            .iter()
            .copied()
            .filter(|&idx| {
                let s = &self.states[idx];
                s.placeholder_selected || !(s.is_flagged() && !s.secret_ack)
            })
            .collect();
        if selectable.is_empty() {
            self.status = "目录下都是未确认的疑似敏感文件，请逐个文件确认".to_string();
            return;
        }
        let all_selected = selectable
            .iter()
            .all(|&idx| self.states[idx].has_selection());
        if all_selected {
            for &idx in &descendants {
                Self::clear_state_selection(&mut self.states[idx]);
            }
            self.status = format!("已取消目录下 {} 个文件的选择", descendants.len());
        } else {
            self.select_all_directory(&descendants);
        }
    }

    fn clamp_detail_cursor(&mut self) {
        let blocks_len = self.current_state().map(|s| s.blocks().len()).unwrap_or(0);
        if blocks_len == 0 {
            self.detail_cursor = 0;
        } else if self.detail_cursor >= blocks_len {
            self.detail_cursor = blocks_len - 1;
        }
    }

    fn open_modal_secret(&mut self, state_idx: usize, pending: PendingAction) {
        let Some(state) = self.states.get(state_idx) else {
            return;
        };
        self.modal = Some(Modal::SecretPrompt {
            state_idx,
            findings: state.findings.clone(),
            placeholder_available: state.placeholder.is_some(),
            pending: Some(pending),
        });
    }

    fn needs_secret_prompt(state: &CandidateState) -> bool {
        state.is_flagged() && !state.secret_ack
    }

    fn mark_placeholder(&mut self, state_idx: usize) {
        if let Some(state) = self.states.get_mut(state_idx) {
            state.placeholder_selected = true;
            state.custom_override = None;
            match &mut state.model {
                DiffModel::Added(w)
                | DiffModel::Deleted(w)
                | DiffModel::ModifiedWhole(w)
                | DiffModel::ModeOnly(w) => w.selected = false,
                DiffModel::TwoWay { selected, .. } => selected.clear(),
                DiffModel::ThreeWay {
                    selected,
                    resolutions,
                    ..
                } => {
                    selected.clear();
                    resolutions.clear();
                }
            }
        }
    }

    fn clear_state_selection(state: &mut CandidateState) {
        state.placeholder_selected = false;
        state.custom_override = None;
        match &mut state.model {
            DiffModel::Added(w)
            | DiffModel::Deleted(w)
            | DiffModel::ModifiedWhole(w)
            | DiffModel::ModeOnly(w) => w.selected = false,
            DiffModel::TwoWay { selected, .. } => selected.clear(),
            DiffModel::ThreeWay {
                selected,
                resolutions,
                ..
            } => {
                selected.clear();
                resolutions.clear();
            }
        }
    }

    fn toggle_block_no_prompt(&mut self, state_idx: usize, block_cursor: usize) {
        let Some(state) = self.states.get_mut(state_idx) else {
            return;
        };
        let blocks = state.blocks();
        let Some(block) = blocks.get(block_cursor).copied() else {
            return;
        };
        match block {
            BlockRef::Whole => match &mut state.model {
                DiffModel::Added(w)
                | DiffModel::Deleted(w)
                | DiffModel::ModifiedWhole(w)
                | DiffModel::ModeOnly(w) => {
                    w.selected = !w.selected;
                    if w.selected {
                        state.placeholder_selected = false;
                        state.custom_override = None;
                    }
                }
                _ => {}
            },
            BlockRef::Hunk(id) => {
                if let DiffModel::TwoWay { selected, .. } = &mut state.model {
                    state.custom_override = None;
                    if selected.contains(&id) {
                        selected.remove(&id);
                    } else {
                        selected.insert(id);
                        state.placeholder_selected = false;
                    }
                }
            }
            BlockRef::Event(id) => {
                if let DiffModel::ThreeWay {
                    diff,
                    selected,
                    resolutions,
                } = &mut state.model
                {
                    let Some(event) = diff.events.iter().find(|e| e.id == id) else {
                        return;
                    };
                    match event.kind {
                        MergeEventKind::TheirsChange => {
                            state.custom_override = None;
                            if selected.contains(&id) {
                                selected.remove(&id);
                            } else {
                                selected.insert(id);
                                state.placeholder_selected = false;
                            }
                        }
                        MergeEventKind::Conflict => {
                            let next = match resolutions.get(&id).copied() {
                                None => Some(ConflictChoice::KeepOurs),
                                Some(ConflictChoice::KeepOurs) => Some(ConflictChoice::TakeTheirs),
                                Some(ConflictChoice::TakeTheirs) => None,
                            };
                            match next {
                                Some(choice) => {
                                    resolutions.insert(id, choice);
                                    state.custom_override = None;
                                }
                                None => {
                                    resolutions.remove(&id);
                                }
                            }
                        }
                        MergeEventKind::OursOnly => {}
                    }
                }
            }
        }
    }

    fn toggle_block(&mut self, state_idx: usize, block_cursor: usize, confirmed: bool) {
        let Some(state) = self.states.get(state_idx) else {
            return;
        };
        let blocks = state.blocks();
        let Some(block) = blocks.get(block_cursor).copied() else {
            return;
        };
        // 判断本次操作是否会“选中/采用”home 侧内容。
        let will_select = match (&state.model, block) {
            (
                DiffModel::Added(w) | DiffModel::ModifiedWhole(w) | DiffModel::ModeOnly(w),
                BlockRef::Whole,
            ) => !w.selected,
            (DiffModel::Deleted(_), BlockRef::Whole) => false,
            (DiffModel::TwoWay { selected, .. }, BlockRef::Hunk(id)) => !selected.contains(&id),
            (
                DiffModel::ThreeWay {
                    diff,
                    selected,
                    resolutions,
                },
                BlockRef::Event(id),
            ) => {
                let Some(event) = diff.events.iter().find(|e| e.id == id) else {
                    return;
                };
                match event.kind {
                    MergeEventKind::TheirsChange => !selected.contains(&id),
                    MergeEventKind::Conflict => {
                        matches!(resolutions.get(&id), Some(ConflictChoice::KeepOurs))
                    }
                    MergeEventKind::OursOnly => false,
                }
            }
            _ => false,
        };
        if will_select && Self::needs_secret_prompt(state) && !confirmed {
            self.open_modal_secret(
                state_idx,
                PendingAction::ToggleBlock {
                    state_idx,
                    block_cursor,
                },
            );
            return;
        }
        self.toggle_block_no_prompt(state_idx, block_cursor);
    }

    fn select_all(&mut self, state_idx: usize, confirmed: bool) {
        let Some(state) = self.states.get(state_idx) else {
            return;
        };
        let has_new_selection = match &state.model {
            DiffModel::Added(w) | DiffModel::ModifiedWhole(w) | DiffModel::ModeOnly(w) => {
                !w.selected
            }
            DiffModel::Deleted(_) => false,
            DiffModel::TwoWay { diff, selected } => {
                diff.hunks.iter().any(|h| !selected.contains(&h.id))
            }
            DiffModel::ThreeWay { diff, selected, .. } => {
                diff.selectable().any(|e| !selected.contains(&e.id))
            }
        };
        if has_new_selection && Self::needs_secret_prompt(state) && !confirmed {
            self.open_modal_secret(state_idx, PendingAction::SelectAll { state_idx });
            return;
        }
        let Some(state) = self.states.get_mut(state_idx) else {
            return;
        };
        state.custom_override = None;
        match &mut state.model {
            DiffModel::Added(w)
            | DiffModel::Deleted(w)
            | DiffModel::ModifiedWhole(w)
            | DiffModel::ModeOnly(w) => {
                w.selected = true;
                state.placeholder_selected = false;
            }
            DiffModel::TwoWay { diff, selected } => {
                selected.clear();
                selected.extend(diff.hunks.iter().map(|h| h.id));
                state.placeholder_selected = false;
            }
            DiffModel::ThreeWay { diff, selected, .. } => {
                selected.clear();
                selected.extend(diff.selectable().map(|e| e.id));
                state.placeholder_selected = false;
            }
        }
    }

    fn set_conflict(
        &mut self,
        state_idx: usize,
        event_id: usize,
        choice: ConflictChoice,
        confirmed: bool,
    ) {
        let Some(state) = self.states.get(state_idx) else {
            return;
        };
        if choice == ConflictChoice::TakeTheirs && Self::needs_secret_prompt(state) && !confirmed {
            self.open_modal_secret(
                state_idx,
                PendingAction::SetConflict {
                    state_idx,
                    event_id,
                    choice,
                },
            );
            return;
        }
        if let Some(state) = self.states.get_mut(state_idx)
            && let DiffModel::ThreeWay { resolutions, .. } = &mut state.model
        {
            resolutions.insert(event_id, choice);
            state.custom_override = None;
        }
        self.status = format!(
            "冲突 #{event_id}: {}",
            match choice {
                ConflictChoice::KeepOurs => "已选择保留仓库侧",
                ConflictChoice::TakeTheirs => "已选择采用 home 侧",
            }
        );
    }

    fn apply_pending(&mut self, action: PendingAction) {
        match action {
            PendingAction::ToggleBlock {
                state_idx,
                block_cursor,
            } => self.toggle_block(state_idx, block_cursor, true),
            PendingAction::SelectAll { state_idx } => self.select_all(state_idx, true),
            PendingAction::SetConflict {
                state_idx,
                event_id,
                choice,
            } => self.set_conflict(state_idx, event_id, choice, true),
        }
    }

    fn handle_modal_key(&mut self, key: KeyEvent) -> Option<KeyOutcome> {
        let modal = self.modal.clone()?;
        match modal {
            // 占位符选项不会触发待处理的选择动作；其余模态键逻辑如下。
            Modal::Message { .. } => {
                self.modal = None;
            }
            Modal::BatchError {
                state_idx,
                editor_available,
                line,
                ..
            } => {
                if key.code == KeyCode::Char('e')
                    && editor_available
                    && let Some(req) = self.build_editor_request(state_idx)
                {
                    self.modal = None;
                    self.jump_to_state(state_idx, line);
                    return Some(KeyOutcome::Editor(req));
                }
                self.modal = None;
                self.jump_to_state(state_idx, line);
            }
            Modal::SecretPrompt {
                state_idx,
                placeholder_available,
                pending,
                ..
            } => match key.code {
                KeyCode::Char('p') if placeholder_available => {
                    self.mark_placeholder(state_idx);
                    self.modal = None;
                    self.status = "已选择占位符（真实文件不会纳入）".to_string();
                }
                KeyCode::Char('i') => {
                    if let Some(state) = self.states.get_mut(state_idx) {
                        state.secret_ack = true;
                        state.allow_secrets = true;
                    }
                    self.modal = None;
                    if let Some(action) = pending {
                        self.apply_pending(action);
                    }
                }
                KeyCode::Char('s') | KeyCode::Esc => {
                    self.modal = None;
                    self.status = "已跳过该文件".to_string();
                }
                _ => {}
            },
            Modal::ConfirmApply(batch) => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.modal = None;
                    let mut batch = batch;
                    for &idx in &batch.unconfirmed_secret_indices {
                        if let Some(plan) = batch.plans.get_mut(idx) {
                            plan.allow_secrets = true;
                        }
                    }
                    match apply::execute(&self.repo, &self.home, &self.config, &batch.plans) {
                        Ok(summary) => {
                            let n = summary.changed.len();
                            if let Err(e) = self.reload() {
                                self.modal = Some(Modal::Message {
                                    title: "重新扫描失败".to_string(),
                                    body: format!("{e:#}"),
                                });
                            } else {
                                self.status = format!("已写入并暂存 {n} 个文件");
                            }
                        }
                        Err(e) => {
                            self.modal = Some(Modal::Message {
                                title: "应用失败".to_string(),
                                body: format!("{e:#}"),
                            });
                        }
                    }
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.modal = None;
                    self.status = "已取消".to_string();
                }
                _ => {}
            },
        }
        None
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> KeyOutcome {
        if self.modal.is_some() {
            if let Some(outcome) = self.handle_modal_key(key) {
                return outcome;
            }
            return KeyOutcome::Continue;
        }
        if self.search_editing {
            match key.code {
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.search.push(c);
                    self.list_cursor = 0;
                    self.detail_cursor = 0;
                    self.detail_scroll = 0;
                    self.list_scroll.set(0);
                }
                KeyCode::Backspace => {
                    self.search.pop();
                    self.list_cursor = 0;
                    self.detail_cursor = 0;
                    self.detail_scroll = 0;
                    self.list_scroll.set(0);
                }
                KeyCode::Enter => {
                    self.search_editing = false;
                    self.list_cursor = 0;
                    self.detail_cursor = 0;
                    self.detail_scroll = 0;
                    self.list_scroll.set(0);
                    if self.search.is_empty() {
                        self.status = "已清空搜索".to_string();
                    } else {
                        self.focus = Focus::List;
                        self.status = format!("搜索: {}", self.search);
                    }
                }
                KeyCode::Esc => {
                    self.search.clear();
                    self.search_editing = false;
                    self.list_cursor = 0;
                    self.detail_cursor = 0;
                    self.detail_scroll = 0;
                    self.list_scroll.set(0);
                    self.status = "已取消搜索".to_string();
                }
                _ => {}
            }
            self.clamp_cursor();
            self.clamp_detail_cursor();
            return KeyOutcome::Continue;
        }
        if !key.modifiers.contains(KeyModifiers::CONTROL)
            && let KeyCode::Char(c) = key.code
            && c.is_ascii_digit()
        {
            let digit = c.to_digit(10).unwrap_or(0) as usize;
            if self.pending_count > 0 || digit != 0 {
                self.pending_count = self.pending_count.saturating_mul(10).saturating_add(digit);
                self.status = format!("计数: {}（等待 j/k 等动作）", self.pending_count);
            }
            return KeyOutcome::Continue;
        }
        if key.code == KeyCode::Char('g') {
            if self.pending_g {
                self.pending_g = false;
                let line = if self.pending_count > 0 {
                    Some(self.pending_count)
                } else {
                    None
                };
                self.pending_count = 0;
                self.goto_line_or_top(line);
            } else {
                self.pending_g = true;
                self.status = "g 前缀：再按 g 到顶部（N gg 跳到第 N 行）".to_string();
            }
            return KeyOutcome::Continue;
        }
        let had_count = self.pending_count > 0;
        let motion_count = if had_count { self.pending_count } else { 1 };
        self.pending_count = 0;
        self.pending_g = false;
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('d') => {
                    self.scroll_detail(true, 10);
                    return KeyOutcome::Continue;
                }
                KeyCode::Char('u') => {
                    self.scroll_detail(false, 10);
                    return KeyOutcome::Continue;
                }
                KeyCode::Char('c') => return KeyOutcome::Quit,
                _ => {}
            }
        }
        match key.code {
            KeyCode::Char('q') => return KeyOutcome::Quit,
            KeyCode::Char('G') => {
                if had_count {
                    self.goto_line(motion_count);
                } else {
                    self.goto_bottom();
                }
            }
            KeyCode::Char('/') => {
                self.search.clear();
                self.search_editing = true;
                self.focus = Focus::List;
                self.list_cursor = 0;
                self.list_scroll.set(0);
                self.detail_cursor = 0;
                self.detail_scroll = 0;
                self.status = "搜索模式：输入路径关键字，Enter 确认，Esc 取消".to_string();
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::List => Focus::Detail,
                    Focus::Detail => Focus::List,
                };
                self.detail_scroll = 0;
                self.clamp_detail_cursor();
            }
            KeyCode::Enter if self.focus == Focus::List => match self.current_row() {
                Some(ListRow::Dir { rel, expanded, .. }) => {
                    self.set_dir_expanded(&rel, !expanded);
                    self.clamp_cursor();
                }
                Some(ListRow::File { .. }) => {
                    self.focus = Focus::Detail;
                    self.detail_scroll = 0;
                    self.clamp_detail_cursor();
                }
                None => {}
            },
            KeyCode::Left | KeyCode::Char('h') if self.focus == Focus::List => {
                self.tree_left();
            }
            KeyCode::Left | KeyCode::Char('h') if self.focus == Focus::Detail => {
                self.focus = Focus::List;
                self.detail_scroll = 0;
            }
            KeyCode::Right | KeyCode::Char('l') if self.focus == Focus::List => {
                self.tree_right();
            }
            KeyCode::Esc if self.focus == Focus::Detail => {
                self.focus = Focus::List;
                self.detail_scroll = 0;
            }
            KeyCode::Esc if self.focus == Focus::List && !self.search.is_empty() => {
                self.search.clear();
                self.list_cursor = 0;
                self.list_scroll.set(0);
                self.detail_cursor = 0;
                self.detail_scroll = 0;
                self.status = "已清除搜索".to_string();
            }
            KeyCode::Char('f') if self.focus == Focus::List => {
                self.filter = self.filter.next();
                self.list_cursor = 0;
                self.list_scroll.set(0);
                self.detail_cursor = 0;
                self.detail_scroll = 0;
                self.clamp_cursor();
            }
            KeyCode::Up | KeyCode::Char('k') => match self.focus {
                Focus::List => {
                    self.list_cursor = self.list_cursor.saturating_sub(motion_count);
                    self.detail_cursor = 0;
                    self.detail_scroll = 0;
                }
                Focus::Detail => {
                    let blocks_len = self.current_state().map(|s| s.blocks().len()).unwrap_or(0);
                    if blocks_len <= 1 {
                        self.scroll_detail(false, motion_count);
                    } else {
                        self.detail_cursor = self.detail_cursor.saturating_sub(motion_count);
                        self.detail_scroll = 0;
                    }
                }
            },
            KeyCode::Down | KeyCode::Char('j') => match self.focus {
                Focus::List => {
                    let len = self.list_rows().len();
                    if len > 0 {
                        self.list_cursor = (self.list_cursor + motion_count).min(len - 1);
                    }
                    self.detail_cursor = 0;
                    self.detail_scroll = 0;
                }
                Focus::Detail => {
                    let blocks_len = self.current_state().map(|s| s.blocks().len()).unwrap_or(0);
                    if blocks_len <= 1 {
                        self.scroll_detail(true, motion_count);
                    } else {
                        self.detail_cursor =
                            (self.detail_cursor + motion_count).min(blocks_len - 1);
                        self.detail_scroll = 0;
                    }
                }
            },
            KeyCode::Char(' ') => match self.focus {
                Focus::List => {
                    if matches!(self.current_row(), Some(ListRow::Dir { .. })) {
                        self.toggle_directory_selection();
                    } else if let Some(idx) = self.current_state_idx() {
                        let is_whole = self.states[idx].blocks() == vec![BlockRef::Whole];
                        if is_whole {
                            self.toggle_block(idx, 0, false);
                        } else {
                            self.focus = Focus::Detail;
                            self.detail_scroll = 0;
                            self.clamp_detail_cursor();
                            self.status = "已进入详情：用 j/k 选择 hunk，Space 切换".to_string();
                        }
                    }
                }
                Focus::Detail => {
                    if let Some(idx) = self.current_state_idx() {
                        self.toggle_block(idx, self.detail_cursor, false);
                    } else if matches!(self.current_row(), Some(ListRow::Dir { .. })) {
                        self.toggle_directory_selection();
                    }
                }
            },
            KeyCode::Char('a') => {
                if let Some(ListRow::Dir { descendants, .. }) = self.current_row() {
                    self.select_all_directory(&descendants);
                } else if let Some(idx) = self.current_state_idx() {
                    self.select_all(idx, false);
                }
            }
            KeyCode::Char('n') => {
                if let Some(ListRow::Dir { descendants, .. }) = self.current_row() {
                    self.clear_directory(&descendants);
                } else if let Some(idx) = self.current_state_idx() {
                    Self::clear_state_selection(&mut self.states[idx]);
                    self.status = "已清空当前文件的选择".to_string();
                }
            }
            KeyCode::Char('o') => self.resolve_conflict_key(ConflictChoice::KeepOurs),
            KeyCode::Char('t') => self.resolve_conflict_key(ConflictChoice::TakeTheirs),
            KeyCode::Char('c') if self.focus == Focus::Detail => {
                self.jump_next_conflict();
            }
            KeyCode::Char('e') if self.focus == Focus::Detail => {
                if let Some(idx) = self.current_state_idx() {
                    if let Some(req) = self.build_editor_request(idx) {
                        return KeyOutcome::Editor(req);
                    } else {
                        self.status = "当前文件不支持编辑器合并".to_string();
                    }
                }
            }
            KeyCode::Char('p') => {
                if let Some(idx) = self.current_state_idx() {
                    if !self.states[idx].findings.is_empty() {
                        let Some(state) = self.states.get(idx) else {
                            return KeyOutcome::Continue;
                        };
                        self.modal = Some(Modal::SecretPrompt {
                            state_idx: idx,
                            findings: state.findings.clone(),
                            placeholder_available: state.placeholder.is_some(),
                            pending: None,
                        });
                    } else {
                        self.status = "当前文件没有疑似敏感信息".to_string();
                    }
                } else {
                    self.status = "请选择一个具体文件（目录不能生成占位符）".to_string();
                }
            }
            KeyCode::Char('s') => match self.build_batch() {
                Ok(batch) => {
                    if batch.plans.is_empty() {
                        self.status = "没有选中的改动".to_string();
                    } else {
                        self.modal = Some(Modal::ConfirmApply(batch));
                    }
                }
                Err(failure) => {
                    self.jump_to_state(failure.state_idx, failure.line);
                    let editor_available = self.build_editor_request(failure.state_idx).is_some();
                    self.modal = Some(Modal::BatchError {
                        state_idx: failure.state_idx,
                        message: failure.message,
                        editor_available,
                        line: failure.line,
                    });
                }
            },
            _ => {}
        }
        self.clamp_cursor();
        self.clamp_detail_cursor();
        KeyOutcome::Continue
    }

    fn scroll_detail(&mut self, down: bool, step: usize) {
        let cap = self.detail_scroll_cap.get();
        self.detail_scroll = self.detail_scroll.min(cap);
        if down {
            self.detail_scroll = self.detail_scroll.saturating_add(step).min(cap);
        } else {
            self.detail_scroll = self.detail_scroll.saturating_sub(step);
        }
    }

    fn goto_line_or_top(&mut self, line: Option<usize>) {
        match line {
            Some(line) => self.goto_line(line),
            None => self.goto_line(1),
        }
    }

    fn goto_line(&mut self, line: usize) {
        match self.focus {
            Focus::List => {
                let len = self.list_rows().len();
                if len > 0 {
                    self.list_cursor = line.saturating_sub(1).min(len - 1);
                }
                self.detail_cursor = 0;
                self.detail_scroll = 0;
            }
            Focus::Detail => {
                let blocks_len = self.current_state().map(|s| s.blocks().len()).unwrap_or(0);
                if blocks_len > 1 {
                    self.detail_cursor = line.saturating_sub(1).min(blocks_len - 1);
                    self.detail_scroll = 0;
                } else {
                    let cap = self.detail_scroll_cap.get();
                    self.detail_scroll = line.saturating_sub(1).min(cap);
                }
            }
        }
    }

    fn goto_bottom(&mut self) {
        match self.focus {
            Focus::List => {
                let len = self.list_rows().len();
                if len > 0 {
                    self.list_cursor = len - 1;
                }
                self.detail_cursor = 0;
                self.detail_scroll = 0;
            }
            Focus::Detail => {
                let blocks_len = self.current_state().map(|s| s.blocks().len()).unwrap_or(0);
                if blocks_len > 1 {
                    self.detail_cursor = blocks_len - 1;
                    self.detail_scroll = 0;
                } else {
                    self.detail_scroll = self.detail_scroll_cap.get();
                }
            }
        }
    }

    fn resolve_conflict_key(&mut self, choice: ConflictChoice) {
        if self.focus != Focus::Detail {
            self.status = "请先按 l / Tab 进入右侧详情，再把光标移到冲突块后按 o/t".to_string();
            return;
        }
        let Some(idx) = self.current_state_idx() else {
            self.status = "当前没有选中的文件".to_string();
            return;
        };
        let Some(block) = self.states[idx].blocks().get(self.detail_cursor).copied() else {
            self.status = "当前没有可操作的块".to_string();
            return;
        };
        match block {
            BlockRef::Event(event_id) => {
                let is_conflict = matches!(
                    &self.states[idx].model,
                    DiffModel::ThreeWay { diff, .. }
                        if diff.events.iter().any(|e| e.id == event_id && e.kind == MergeEventKind::Conflict)
                );
                if is_conflict {
                    self.set_conflict(idx, event_id, choice, false);
                } else {
                    self.status = "当前块不是冲突块；用 j/k 移到标有「冲突」的块".to_string();
                }
            }
            _ => {
                self.status = "当前块不是三路冲突块：文件内容自带的冲突标记请按 e 用编辑器处理（dotsync 不会生成或修改它们）".to_string();
            }
        }
    }

    fn jump_next_conflict(&mut self) {
        let Some(idx) = self.current_state_idx() else {
            return;
        };
        let blocks = self.states[idx].blocks();
        if blocks.is_empty() {
            return;
        }
        let conflict_ids: Vec<usize> = match &self.states[idx].model {
            DiffModel::ThreeWay { diff, .. } => diff.conflicts().map(|e| e.id).collect(),
            _ => Vec::new(),
        };
        if conflict_ids.is_empty() {
            self.status = "当前文件没有冲突块".to_string();
            return;
        }
        let current = self.detail_cursor.min(blocks.len() - 1);
        for step in 1..=blocks.len() {
            let pos = (current + step) % blocks.len();
            if let BlockRef::Event(id) = blocks[pos]
                && conflict_ids.contains(&id)
            {
                self.detail_cursor = pos;
                self.detail_scroll = 0;
                self.focus = Focus::Detail;
                self.status = format!("跳到冲突块 #{id}");
                return;
            }
        }
    }

    fn build_editor_request(&self, state_idx: usize) -> Option<EditorRequest> {
        let state = self.states.get(state_idx)?;
        let content = match &state.model {
            DiffModel::TwoWay { diff, selected } => state
                .custom_override
                .clone()
                .unwrap_or_else(|| diff.apply(selected)),
            DiffModel::ThreeWay {
                diff,
                selected,
                resolutions,
            } => state
                .custom_override
                .clone()
                .unwrap_or_else(|| render_three_way_editable(diff, selected, resolutions)),
            DiffModel::Added(_) | DiffModel::ModifiedWhole(_) => {
                if let Some(over) = &state.custom_override {
                    over.clone()
                } else {
                    let data = state.candidate.home.as_ref()?;
                    if data.kind != EntryKind::Regular
                        || std::str::from_utf8(&data.content).is_err()
                    {
                        return None;
                    }
                    data.content.clone()
                }
            }
            _ => return None,
        };
        Some(EditorRequest {
            state_idx,
            label: state.candidate.rel.clone(),
            content,
        })
    }

    pub fn apply_editor_result(
        &mut self,
        state_idx: usize,
        result: std::result::Result<Vec<u8>, String>,
    ) {
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(e) => {
                self.modal = Some(Modal::Message {
                    title: "编辑器失败".to_string(),
                    body: e,
                });
                return;
            }
        };
        let Some(state) = self.states.get(state_idx) else {
            return;
        };
        let rel = state.candidate.rel.clone();
        let report = check_content(&rel, &bytes, false);
        if !report.markers.is_empty() {
            self.modal = Some(Modal::Message {
                title: "编辑器结果仍有冲突标记".to_string(),
                body: format!(
                    "{} 第 {} 行: {}",
                    rel, report.markers[0].line, report.markers[0].message
                ),
            });
            return;
        }
        if let Some(SyntaxOutcome::Failed(msg)) = &report.syntax {
            self.modal = Some(Modal::Message {
                title: "编辑器结果语法校验失败".to_string(),
                body: format!("{rel}: {msg}"),
            });
            return;
        }
        if let Some(state) = self.states.get_mut(state_idx) {
            state.custom_override = Some(bytes);
            state.placeholder_selected = false;
            // 整文件候选没有 hunk 选择，编辑结果本身即视为「选中」。
            match &mut state.model {
                DiffModel::Added(w) | DiffModel::ModifiedWhole(w) => w.selected = true,
                _ => {}
            }
            if !report.secrets.is_empty() {
                state.findings = report.secrets;
                state.allow_secrets = false;
                state.secret_ack = false;
            }
            self.status = format!("已保存 {rel} 的编辑器结果（尚未暂存）");
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_plan(
        state_idx: usize,
        plan_rel: &str,
        kind: ChangeKind,
        action: FileAction,
        expected_home: Option<crate::scan::Fingerprint>,
        expected_repo: Option<crate::scan::Fingerprint>,
        allow_secrets: bool,
        report_target: Option<(&str, &[u8], bool)>,
    ) -> std::result::Result<(PlannedChange, CheckReport), BatchFailure> {
        let rel = plan_rel.to_string();
        let report = if let Some((r, content, is_symlink)) = report_target {
            let rep = check_content(r, content, is_symlink);
            if let Some(marker) = rep.markers.first() {
                return Err(BatchFailure {
                    state_idx,
                    message: format!("{r} 内容中已存在冲突标记（第 {} 行）", marker.line),
                    line: Some(marker.line),
                });
            }
            if let Some(SyntaxOutcome::Failed(msg)) = &rep.syntax {
                return Err(BatchFailure {
                    state_idx,
                    message: format!("{r} 语法校验失败: {msg}"),
                    line: None,
                });
            }
            rep
        } else {
            CheckReport::default()
        };
        Ok((
            PlannedChange {
                rel,
                kind,
                expected_home,
                expected_repo,
                action,
                allow_secrets,
            },
            report,
        ))
    }

    pub fn build_batch(&self) -> std::result::Result<ApplyBatch, BatchFailure> {
        let mut batch = ApplyBatch {
            plans: Vec::new(),
            summaries: Vec::new(),
            warnings: Vec::new(),
            unconfirmed_secret_indices: Vec::new(),
        };

        for (state_idx, state) in self.states.iter().enumerate() {
            let rel = &state.candidate.rel;
            let home_data = state.candidate.home.as_ref();
            let repo_data = state.candidate.repo.as_ref();

            // 占位符独立于真实文件；选择占位符时真实文件的选择已被清空。
            if state.placeholder_selected
                && let Some(ph) = &state.placeholder
            {
                let is_symlink = false;
                let (plan, report) = Self::build_plan(
                    state_idx,
                    &ph.rel,
                    ChangeKind::Added,
                    FileAction::Write(TargetData::Regular {
                        content: ph.content.clone(),
                        executable: ph.executable,
                    }),
                    None,
                    None,
                    false,
                    Some((&ph.rel, &ph.content, is_symlink)),
                )?;
                push_with_report(
                    &mut batch,
                    plan,
                    report,
                    format!("A {}（占位符）", ph.rel),
                    &ph.rel,
                );
            }

            match &state.model {
                DiffModel::Added(w) => {
                    if !w.selected && state.custom_override.is_none() {
                        continue;
                    }
                    let Some(hd) = home_data else { continue };
                    if state.placeholder_selected {
                        continue;
                    }
                    let allow = state.allow_secrets;
                    if let Some(over) = &state.custom_override {
                        let content = over.clone();
                        let (plan, report) = Self::build_plan(
                            state_idx,
                            rel,
                            ChangeKind::Added,
                            FileAction::Write(TargetData::Regular {
                                content: content.clone(),
                                executable: hd.executable,
                            }),
                            Some(hd.fingerprint.clone()),
                            None,
                            allow,
                            Some((rel.as_str(), content.as_slice(), false)),
                        )?;
                        push_with_report(
                            &mut batch,
                            plan,
                            report,
                            format!("A {rel}（编辑器结果）"),
                            rel,
                        );
                    } else {
                        match hd.kind {
                            EntryKind::Regular => {
                                let content = hd.content.clone();
                                let (plan, report) = Self::build_plan(
                                    state_idx,
                                    rel,
                                    ChangeKind::Added,
                                    FileAction::Write(TargetData::Regular {
                                        content: content.clone(),
                                        executable: hd.executable,
                                    }),
                                    Some(hd.fingerprint.clone()),
                                    None,
                                    allow,
                                    Some((rel.as_str(), content.as_slice(), false)),
                                )?;
                                push_with_report(&mut batch, plan, report, format!("A {rel}"), rel);
                            }
                            EntryKind::Symlink => {
                                use std::os::unix::ffi::OsStrExt;
                                let target = hd.link_target.clone().unwrap_or_default();
                                let target_bytes = target.as_os_str().as_bytes().to_vec();
                                let (plan, report) = Self::build_plan(
                                    state_idx,
                                    rel,
                                    ChangeKind::Added,
                                    FileAction::Write(TargetData::Symlink { target }),
                                    Some(hd.fingerprint.clone()),
                                    None,
                                    allow,
                                    Some((rel.as_str(), target_bytes.as_slice(), true)),
                                )?;
                                push_with_report(
                                    &mut batch,
                                    plan,
                                    report,
                                    format!("A {rel}（符号链接）"),
                                    rel,
                                );
                            }
                        }
                    }
                }
                DiffModel::Deleted(w) => {
                    if !w.selected {
                        continue;
                    }
                    let Some(rd) = repo_data else { continue };
                    let plan = PlannedChange {
                        rel: rel.clone(),
                        kind: ChangeKind::Deleted,
                        expected_home: None,
                        expected_repo: Some(rd.fingerprint.clone()),
                        action: FileAction::Delete,
                        allow_secrets: false,
                    };
                    batch.plans.push(plan);
                    batch.summaries.push(format!("D {rel}"));
                }
                DiffModel::ModifiedWhole(w) => {
                    if (!w.selected && state.custom_override.is_none())
                        || state.placeholder_selected
                    {
                        continue;
                    }
                    let (Some(hd), Some(rd)) = (home_data, repo_data) else {
                        continue;
                    };
                    let allow = state.allow_secrets;
                    if let Some(over) = &state.custom_override {
                        let content = over.clone();
                        let (plan, report) = Self::build_plan(
                            state_idx,
                            rel,
                            ChangeKind::Modified,
                            FileAction::Write(TargetData::Regular {
                                content: content.clone(),
                                executable: hd.executable,
                            }),
                            Some(hd.fingerprint.clone()),
                            Some(rd.fingerprint.clone()),
                            allow,
                            Some((rel.as_str(), content.as_slice(), false)),
                        )?;
                        push_with_report(
                            &mut batch,
                            plan,
                            report,
                            format!("M {rel}（编辑器结果）"),
                            rel,
                        );
                    } else {
                        match hd.kind {
                            EntryKind::Regular => {
                                let content = hd.content.clone();
                                let (plan, report) = Self::build_plan(
                                    state_idx,
                                    rel,
                                    ChangeKind::Modified,
                                    FileAction::Write(TargetData::Regular {
                                        content: content.clone(),
                                        executable: hd.executable,
                                    }),
                                    Some(hd.fingerprint.clone()),
                                    Some(rd.fingerprint.clone()),
                                    allow,
                                    Some((rel.as_str(), content.as_slice(), false)),
                                )?;
                                push_with_report(
                                    &mut batch,
                                    plan,
                                    report,
                                    format!("M {rel}（整文件）"),
                                    rel,
                                );
                            }
                            EntryKind::Symlink => {
                                use std::os::unix::ffi::OsStrExt;
                                let target = hd.link_target.clone().unwrap_or_default();
                                let target_bytes = target.as_os_str().as_bytes().to_vec();
                                let (plan, report) = Self::build_plan(
                                    state_idx,
                                    rel,
                                    ChangeKind::Modified,
                                    FileAction::Write(TargetData::Symlink { target }),
                                    Some(hd.fingerprint.clone()),
                                    Some(rd.fingerprint.clone()),
                                    allow,
                                    Some((rel.as_str(), target_bytes.as_slice(), true)),
                                )?;
                                push_with_report(
                                    &mut batch,
                                    plan,
                                    report,
                                    format!("M {rel}（整文件）"),
                                    rel,
                                );
                            }
                        }
                    }
                }
                DiffModel::ModeOnly(w) => {
                    if !w.selected || state.placeholder_selected {
                        continue;
                    }
                    let (Some(hd), Some(rd)) = (home_data, repo_data) else {
                        continue;
                    };
                    let (plan, report) = Self::build_plan(
                        state_idx,
                        rel,
                        ChangeKind::Modified,
                        FileAction::Write(TargetData::Regular {
                            content: rd.content.clone(),
                            executable: hd.executable,
                        }),
                        Some(hd.fingerprint.clone()),
                        Some(rd.fingerprint.clone()),
                        true,
                        Some((rel.as_str(), rd.content.as_slice(), false)),
                    )?;
                    push_with_report(&mut batch, plan, report, format!("M {rel}（仅权限）"), rel);
                }
                DiffModel::TwoWay { diff, selected } => {
                    if state.placeholder_selected {
                        continue;
                    }
                    let (Some(hd), Some(rd)) = (home_data, repo_data) else {
                        continue;
                    };
                    let content = if let Some(over) = &state.custom_override {
                        over.clone()
                    } else if !selected.is_empty() {
                        diff.apply(selected)
                    } else {
                        continue;
                    };
                    if content == rd.content {
                        continue;
                    }
                    let (plan, report) = Self::build_plan(
                        state_idx,
                        rel,
                        ChangeKind::Modified,
                        FileAction::Write(TargetData::Regular {
                            content: content.clone(),
                            executable: hd.executable,
                        }),
                        Some(hd.fingerprint.clone()),
                        Some(rd.fingerprint.clone()),
                        state.allow_secrets,
                        Some((rel.as_str(), content.as_slice(), false)),
                    )?;
                    let summary = if state.custom_override.is_some() {
                        format!("M {rel}（编辑器结果）")
                    } else {
                        format!("M {rel}（{} 个 hunk）", selected.len())
                    };
                    push_with_report(&mut batch, plan, report, summary, rel);
                }
                DiffModel::ThreeWay {
                    diff,
                    selected,
                    resolutions,
                } => {
                    if state.placeholder_selected {
                        continue;
                    }
                    let (Some(hd), Some(rd)) = (home_data, repo_data) else {
                        continue;
                    };
                    let content = if let Some(over) = &state.custom_override {
                        over.clone()
                    } else {
                        if selected.is_empty()
                            && resolutions.is_empty()
                            && diff.conflicts().next().is_none()
                        {
                            continue;
                        }
                        match diff.apply(selected, resolutions) {
                            Ok(c) => c,
                            Err(ThreeWayError::UnresolvedConflicts(ids)) => {
                                return Err(BatchFailure {
                                    state_idx,
                                    message: format!(
                                        "{rel} 还有未解决的冲突事件: {}",
                                        ids.iter()
                                            .map(|id| format!("#{id}"))
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    ),
                                    line: None,
                                });
                            }
                            Err(ThreeWayError::EventOverlap) => {
                                return Err(BatchFailure {
                                    state_idx,
                                    message: format!("{rel} 的合并事件发生重叠（内部错误）"),
                                    line: None,
                                });
                            }
                        }
                    };
                    if content == rd.content {
                        continue;
                    }
                    let (plan, report) = Self::build_plan(
                        state_idx,
                        rel,
                        ChangeKind::Modified,
                        FileAction::Write(TargetData::Regular {
                            content: content.clone(),
                            executable: hd.executable,
                        }),
                        Some(hd.fingerprint.clone()),
                        Some(rd.fingerprint.clone()),
                        state.allow_secrets,
                        Some((rel.as_str(), content.as_slice(), false)),
                    )?;
                    let summary = if state.custom_override.is_some() {
                        format!("M {rel}（编辑器结果）")
                    } else {
                        format!(
                            "M {rel}（选定 {} 个变更，冲突选择 {} 个）",
                            selected.len(),
                            resolutions.len()
                        )
                    };
                    push_with_report(&mut batch, plan, report, summary, rel);
                }
            }
        }

        Ok(batch)
    }
}

fn push_with_report(
    batch: &mut ApplyBatch,
    plan: PlannedChange,
    report: CheckReport,
    summary: String,
    check_rel: &str,
) {
    let idx = batch.plans.len();
    if !report.secrets.is_empty() && !plan.allow_secrets {
        batch.unconfirmed_secret_indices.push(idx);
        batch.warnings.push(format!(
            "疑似敏感信息: {check_rel}（{} 条命中，将按确认结果纳入）",
            report.secrets.len()
        ));
    }
    if let Some(SyntaxOutcome::Skipped(msg)) = &report.syntax {
        batch.warnings.push(format!("{check_rel}: {msg}"));
    }
    batch.plans.push(plan);
    batch.summaries.push(summary);
}

fn render_three_way_editable(
    diff: &ThreeWayDiff,
    selected: &BTreeSet<usize>,
    resolutions: &BTreeMap<usize, ConflictChoice>,
) -> Vec<u8> {
    let mut out = String::new();
    let mut cursor = 0usize;
    for event in &diff.events {
        if event.base_start > cursor {
            for line in &diff.base_lines[cursor..event.base_start] {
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
                if selected.contains(&event.id) {
                    for line in &event.theirs_lines {
                        out.push_str(line);
                    }
                } else {
                    for line in &event.base_lines {
                        out.push_str(line);
                    }
                }
            }
            MergeEventKind::Conflict => match resolutions.get(&event.id).copied() {
                Some(ConflictChoice::KeepOurs) => {
                    for line in &event.ours_lines {
                        out.push_str(line);
                    }
                }
                Some(ConflictChoice::TakeTheirs) => {
                    for line in &event.theirs_lines {
                        out.push_str(line);
                    }
                }
                None => {
                    out.push_str("<<<<<<< 仓库侧\n");
                    for line in &event.ours_lines {
                        out.push_str(line);
                    }
                    out.push_str("=======\n");
                    for line in &event.theirs_lines {
                        out.push_str(line);
                    }
                    out.push_str(">>>>>>> home\n");
                }
            },
        }
        cursor = cursor.max(event.base_end);
    }
    if cursor < diff.base_lines.len() {
        for line in &diff.base_lines[cursor..] {
            out.push_str(line);
        }
    }
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::scan;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::process::Command;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn press(app: &mut App, c: char) {
        let _ = app.handle_key(key(c));
    }

    fn press_tab(app: &mut App) {
        let _ = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    }

    fn setup(files: &[(&str, &str)], tracked: &[(&str, &str)]) -> (tempfile::TempDir, App) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["config", "user.email", "t@example.com"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["config", "user.name", "T"])
                .status()
                .unwrap()
                .success()
        );
        // 测试仓库不继承机器上的全局 core.hooksPath。
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["config", "core.hooksPath", ".git/no-hooks"])
                .status()
                .unwrap()
                .success()
        );
        for (rel, content) in tracked {
            fs::create_dir_all(repo.join(rel).parent().unwrap()).unwrap();
            fs::write(repo.join(rel), content).unwrap();
        }
        if !tracked.is_empty() {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&repo)
                    .args(["add", "-A"])
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&repo)
                    .args(["commit", "-q", "-m", "base"])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        for (rel, content) in files {
            fs::create_dir_all(home.join(rel).parent().unwrap()).unwrap();
            fs::write(home.join(rel), content).unwrap();
        }
        let config = Config::parse("roots = [\".zshrc\", \".env\", \".config/foo\"]").unwrap();
        let cfg = fs::read_to_string(repo.join(".dotsync.toml")).ok();
        let _ = cfg;
        fs::write(
            repo.join(".dotsync.toml"),
            "roots = [\".zshrc\", \".env\", \".config/foo\"]\n",
        )
        .unwrap();
        let scan_result = scan(&home, &repo, &config).unwrap();
        let app = App::new(
            scan_result.home.clone(),
            scan_result.repo.clone(),
            config,
            scan_result,
        );
        (tmp, app)
    }

    #[test]
    fn added_file_selection_applies_and_stages() {
        let (_tmp, mut app) = setup(&[(".config/foo/new.json", "{\"a\": 1}\n")], &[]);
        assert_eq!(app.states.len(), 1);
        assert!(matches!(app.states[0].model, DiffModel::Added(_)));
        press(&mut app, ' ');
        assert!(matches!(&app.states[0].model, DiffModel::Added(w) if w.selected));
        press(&mut app, 's');
        assert!(matches!(app.modal, Some(Modal::ConfirmApply(_))));
        press(&mut app, 'y');
        assert!(app.modal.is_none(), "status={}", app.status);
        assert_eq!(
            fs::read_to_string(app.repo.join(".config/foo/new.json")).unwrap(),
            "{\"a\": 1}\n"
        );
        let staged = git::staged_paths(&app.repo).unwrap();
        assert!(staged.contains(&".config/foo/new.json".to_string()));
        // 重新扫描后已无候选
        assert!(app.states.is_empty());
    }

    #[test]
    fn two_way_hunk_selection_only_applies_selected_hunk() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
        let new = "a\nB\nc\nd\ne\nf\ng\nh\ni\nJ\n";
        let (_tmp, mut app) = setup(&[(".zshrc", new)], &[(".zshrc", old)]);
        assert!(matches!(app.states[0].model, DiffModel::TwoWay { .. }));
        press_tab(&mut app); // 进入详情
        press(&mut app, ' ');
        let DiffModel::TwoWay { selected, .. } = &app.states[0].model else {
            panic!("expected two-way");
        };
        assert_eq!(selected.len(), 1);
        press(&mut app, 's');
        let Some(Modal::ConfirmApply(batch)) = &app.modal else {
            panic!("expected confirm modal, status={}", app.status);
        };
        assert_eq!(batch.plans.len(), 1);
        press(&mut app, 'y');
        let written = fs::read_to_string(app.repo.join(".zshrc")).unwrap();
        assert_eq!(written, "a\nB\nc\nd\ne\nf\ng\nh\ni\nj\n");
    }

    #[test]
    fn secret_add_prompts_and_placeholder_does_not_include_real_file() {
        let text = "TOKEN=ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij\n";
        let (_tmp, mut app) = setup(&[(".env", text)], &[]);
        assert!(!app.states[0].findings.is_empty());
        assert!(app.states[0].placeholder.is_some());
        press(&mut app, ' ');
        assert!(matches!(app.modal, Some(Modal::SecretPrompt { .. })));
        assert!(matches!(
            &app.states[0].model,
            DiffModel::Added(w) if !w.selected
        ));
        press(&mut app, 'p');
        assert!(app.states[0].placeholder_selected);
        press(&mut app, 's');
        let Some(Modal::ConfirmApply(batch)) = &app.modal else {
            panic!("expected confirm modal");
        };
        assert_eq!(batch.plans.len(), 1);
        assert_eq!(batch.plans[0].rel, ".env.example");
        press(&mut app, 'y');
        assert!(
            !app.repo.join(".env").exists(),
            "real secret must not be written"
        );
        let ph = fs::read_to_string(app.repo.join(".env.example")).unwrap();
        assert!(!ph.contains("ghp_"));
        assert!(ph.contains("REPLACE_ME"));
    }

    #[test]
    fn three_way_conflict_requires_resolution() {
        let base = "a\nb\nc\n";
        let ours = "a\nOURS\nc\n";
        let theirs = "a\nTHEIRS\nc\n";
        let (_tmp, app) = setup(&[(".zshrc", theirs)], &[(".zshrc", base)]);
        // 让仓库工作区相对 HEAD 也有改动，触发三路合并。
        fs::write(app.repo.join(".zshrc"), ours).unwrap();
        let config = app.config.clone();
        let scan_result = scan(&app.home, &app.repo, &config).unwrap();
        let mut app = App::new(
            scan_result.home.clone(),
            scan_result.repo.clone(),
            config,
            scan_result,
        );
        assert!(
            matches!(&app.states[0].model, DiffModel::ThreeWay { diff, .. } if diff.conflicts().count() == 1)
        );
        press(&mut app, 's');
        assert!(
            matches!(app.modal, Some(Modal::BatchError { .. })),
            "unresolved conflict must block apply"
        );
        assert_eq!(
            app.focus,
            Focus::Detail,
            "error should jump to target file detail"
        );
        // 关闭错误弹窗后已停在目标文件详情，用 t 采用 home 侧
        press(&mut app, 'x');
        assert_eq!(app.focus, Focus::Detail);
        press(&mut app, 't');
        assert!(app.status.contains("冲突 #0"), "status={}", app.status);
        assert!(app.status.contains("home"), "status={}", app.status);
        press(&mut app, 's');
        assert!(
            matches!(app.modal, Some(Modal::ConfirmApply(_))),
            "status={}",
            app.status
        );
        press(&mut app, 'y');
        assert_eq!(fs::read_to_string(app.repo.join(".zshrc")).unwrap(), theirs);
    }

    #[test]
    fn list_rows_builds_collapsible_directory_tree() {
        let (_tmp, mut app) = setup(
            &[
                (".zshrc", "alias a=b\n"),
                (".config/foo/a.json", "{\"a\": 1}\n"),
                (".config/foo/sub/b.json", "{\"b\": 2}\n"),
            ],
            &[],
        );
        // 默认不展开：只有顶层目录和根文件
        let rows = app.list_rows();
        assert_eq!(rows.len(), 2);
        assert!(
            matches!(&rows[0], ListRow::Dir { rel, depth: 0, expanded: false, descendants, .. } if rel == ".config" && descendants.len() == 2)
        );
        assert!(matches!(&rows[1], ListRow::File { rel, depth: 0, .. } if rel == ".zshrc"));

        // 光标在 .config；l 展开 .config，但更深层目录仍默认折叠
        press(&mut app, 'l');
        let rows = app.list_rows();
        assert_eq!(rows.len(), 3);
        assert!(
            matches!(&rows[0], ListRow::Dir { rel, depth: 0, expanded: true, .. } if rel == ".config")
        );
        assert!(
            matches!(&rows[1], ListRow::Dir { rel, depth: 1, expanded: false, .. } if rel == ".config/foo")
        );
        assert!(matches!(&rows[2], ListRow::File { rel, depth: 0, .. } if rel == ".zshrc"));

        // 逐层展开 .config/foo 与 .config/foo/sub
        press(&mut app, 'j');
        press(&mut app, 'l');
        press(&mut app, 'j');
        press(&mut app, 'l');
        let rows = app.list_rows();
        assert_eq!(rows.len(), 6);
        assert!(
            matches!(&rows[1], ListRow::Dir { rel, depth: 1, expanded: true, .. } if rel == ".config/foo")
        );
        assert!(
            matches!(&rows[2], ListRow::Dir { rel, depth: 2, expanded: true, .. } if rel == ".config/foo/sub")
        );
        assert!(
            matches!(&rows[3], ListRow::File { rel, depth: 3, .. } if rel == ".config/foo/sub/b.json")
        );
        assert!(
            matches!(&rows[4], ListRow::File { rel, depth: 2, .. } if rel == ".config/foo/a.json")
        );
        assert!(matches!(&rows[5], ListRow::File { rel, depth: 0, .. } if rel == ".zshrc"));

        // 移到 .zshrc 文件（根文件在列表末尾）
        for _ in 0..3 {
            press(&mut app, 'j');
        }
        assert!(
            matches!(&app.list_rows()[app.list_cursor], ListRow::File { rel, .. } if rel == ".zshrc")
        );
        // h 从根文件无父目录可回，保持不动
        press(&mut app, 'h');
        assert!(
            matches!(&app.list_rows()[app.list_cursor], ListRow::File { rel, .. } if rel == ".zshrc")
        );
        // 回到 .config 折叠
        for _ in 0..5 {
            press(&mut app, 'k');
        }
        press(&mut app, 'h');
        assert_eq!(app.list_rows().len(), 2);
    }

    #[test]
    fn directory_selection_selects_all_but_unconfirmed_secret_files() {
        let secret = "token = ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij\n";
        let (_tmp, mut app) = setup(
            &[
                (".config/foo/a.json", "{\"a\": 1}\n"),
                (".config/foo/secret.txt", secret),
            ],
            &[],
        );
        let rows = app.list_rows();
        assert_eq!(rows.len(), 1); // 默认折叠，只剩顶层 .config 目录
        let dir_row = rows
            .iter()
            .position(|row| matches!(row, ListRow::Dir { rel, depth: 0, .. } if rel == ".config"))
            .unwrap();
        app.list_cursor = dir_row;
        press(&mut app, ' ');
        let selected = app.states.iter().filter(|s| s.has_selection()).count();
        assert_eq!(selected, 1, "secret file must stay unselected");
        assert!(app.status.contains("跳过 1"));
        assert!(
            app.states
                .iter()
                .any(|s| s.candidate.rel.ends_with("secret.txt") && !s.has_selection())
        );
        // 再按 Space：已选的可选文件全部取消
        press(&mut app, ' ');
        assert_eq!(app.states.iter().filter(|s| s.has_selection()).count(), 0);
        // a 全选当前目录（仅非敏感），n 清空
        press(&mut app, 'a');
        assert_eq!(app.states.iter().filter(|s| s.has_selection()).count(), 1);
        press(&mut app, 'n');
        assert_eq!(app.states.iter().filter(|s| s.has_selection()).count(), 0);
    }

    #[test]
    fn search_filters_tree_and_esc_exits_detail() {
        let (_tmp, mut app) = setup(
            &[
                (".zshrc", "alias x=y\n"),
                (".config/foo/a.json", "{\"a\": 1}\n"),
                (".config/foo/bar/b.lua", "return {}\n"),
            ],
            &[],
        );
        // 默认折叠：只有顶层 .config 和 .zshrc 两行
        assert_eq!(app.list_rows().len(), 2);

        press(&mut app, '/');
        assert!(app.search_editing);
        for c in "BAR".chars() {
            press(&mut app, c);
        }
        assert_eq!(app.search, "BAR");
        // 搜索时路径子树自动展开，只显示匹配项的祖先目录和匹配文件
        let rows = app.list_rows();
        assert!(
            rows.iter()
                .any(|r| matches!(r, ListRow::File { rel, .. } if rel == ".config/foo/bar/b.lua"))
        );
        assert!(!rows.iter().any(|r| matches!(r, ListRow::File { rel, .. } if rel == ".config/foo/a.json" || rel == ".zshrc")));
        // Enter 确认搜索并退出输入状态
        let _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!app.search_editing);
        assert_eq!(app.search, "BAR");

        // 移到匹配文件并进入详情，Esc 退出详情回到列表
        for _ in 0..3 {
            press(&mut app, 'j');
        }
        assert!(
            matches!(app.current_row(), Some(ListRow::File { rel, .. }) if rel == ".config/foo/bar/b.lua")
        );
        let _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Detail);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::List);
        // 列表焦点下再按 Esc 清除搜索
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.search.is_empty());
        assert_eq!(app.list_rows().len(), 2);

        // 搜索输入中按 Esc 直接取消
        press(&mut app, '/');
        press(&mut app, 'x');
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.search_editing);
        assert!(app.search.is_empty());
    }

    #[test]
    fn batch_error_jumps_to_target_and_editor_override_resolves_markers() {
        let conflict = "line1\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> branch\n";
        let (_tmp, mut app) = setup(&[(".config/foo/conf.txt", conflict)], &[]);
        // 选中顶层 .config 目录下的文件
        press(&mut app, ' ');
        // 此时还处于 List；build_batch 会报冲突标记错误，应跳到文件详情并给出 BatchError
        press(&mut app, 's');
        let editor_available = match &app.modal {
            Some(Modal::BatchError {
                state_idx,
                editor_available,
                ..
            }) => {
                assert_eq!(*state_idx, 0);
                *editor_available
            }
            other => panic!("expected BatchError modal, got {other:?}"),
        };
        assert!(editor_available);
        assert_eq!(app.focus, Focus::Detail);
        assert!(matches!(
            app.current_row(),
            Some(ListRow::File { state_idx: 0, rel, .. }) if rel == ".config/foo/conf.txt"
        ));

        let outcome = app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        let KeyOutcome::Editor(req) = outcome else {
            panic!("pressing e in BatchError should open editor");
        };
        assert_eq!(req.state_idx, 0);
        assert!(String::from_utf8_lossy(&req.content).contains("<<<<<<<"));
        app.apply_editor_result(req.state_idx, Ok(b"line1\nresolved\n".to_vec()));
        assert!(app.states[0].custom_override.is_some());

        press(&mut app, 's');
        assert!(
            matches!(app.modal, Some(Modal::ConfirmApply(_))),
            "status={}",
            app.status
        );
        press(&mut app, 'y');
        assert_eq!(
            fs::read_to_string(app.repo.join(".config/foo/conf.txt")).unwrap(),
            "line1\nresolved\n"
        );
    }

    #[test]
    fn detail_focus_scrolls_whole_file_preview() {
        let long_text = (0..40).map(|i| format!("line {i}\n")).collect::<String>();
        let (tmp, mut app) = setup(&[(".zshrc", &long_text)], &[]);
        let _ = tmp;
        // 根目录文件 .zshrc 是第一个可见行
        app.list_cursor = 0;
        assert!(matches!(app.current_row(), Some(ListRow::File { rel, .. }) if rel == ".zshrc"));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Detail);
        // 渲染时会写入可滚动上限；这里模拟已经渲染过
        app.detail_scroll_cap.set(20);
        press(&mut app, 'j');
        assert_eq!(app.detail_scroll, 1);
        press(&mut app, 'j');
        assert_eq!(app.detail_scroll, 2);
        press(&mut app, 'k');
        assert_eq!(app.detail_scroll, 1);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.detail_scroll, 11);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.detail_scroll, 20, "scroll must clamp at cap");
        press(&mut app, 'j');
        assert_eq!(app.detail_scroll, 20);
        // Space 仍然是整文件选择开关
        press(&mut app, ' ');
        assert!(app.states[0].has_selection());
        // gg 到顶、G 到底、N G 到第 N 行
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::List);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        assert_eq!(app.detail_scroll, 20);
        press(&mut app, 'g');
        press(&mut app, 'g');
        assert_eq!(app.detail_scroll, 0);
        press(&mut app, '1');
        press(&mut app, '0');
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        assert_eq!(app.detail_scroll, 9);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        // 列表也能 gg / G
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        assert_eq!(app.list_cursor, app.list_rows().len() - 1);
        press(&mut app, 'g');
        press(&mut app, 'g');
        assert_eq!(app.list_cursor, 0);
    }

    #[test]
    fn hl_switches_panes_and_vim_count_moves_by_n() {
        let long_text = (0..60).map(|i| format!("line {i}\n")).collect::<String>();
        let (_tmp, mut app) = setup(
            &[
                (".zshrc", &long_text),
                (".config/foo/a.json", "{\"a\": 1}\n"),
                (".config/foo/b.json", "{\"b\": 2}\n"),
                (".config/foo/c.json", "{\"c\": 3}\n"),
            ],
            &[],
        );
        // 默认 .config 折叠：第一行 .config 目录，l 展开；再按 l 进入右侧目录详情，h 回左侧
        assert_eq!(app.focus, Focus::List);
        press(&mut app, 'l');
        assert_eq!(app.focus, Focus::List);
        press(&mut app, 'l');
        assert_eq!(app.focus, Focus::Detail);
        press(&mut app, 'h');
        assert_eq!(app.focus, Focus::List);

        // 进入 .zshrc 详情，测试 5j / 2k 滚动
        // 先把光标移到 .zshrc：展开后树里有 .config、.config/foo、.zshrc
        let rows = app.list_rows();
        let pos = rows
            .iter()
            .position(|row| matches!(row, ListRow::File { rel, .. } if rel == ".zshrc"))
            .unwrap();
        app.list_cursor = pos;
        let _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Detail);
        app.detail_scroll_cap.set(30);
        press(&mut app, '5');
        assert_eq!(app.pending_count, 5);
        press(&mut app, 'j');
        assert_eq!(app.pending_count, 0);
        assert_eq!(app.detail_scroll, 5);
        press(&mut app, '2');
        press(&mut app, 'k');
        assert_eq!(app.detail_scroll, 3);

        // h 从详情回到列表，j/k 可以继续移动列表光标并滚动左栏
        press(&mut app, 'h');
        assert_eq!(app.focus, Focus::List);
        app.list_cursor = 0;
        press(&mut app, '3');
        press(&mut app, 'j');
        assert_eq!(app.list_cursor, 3.min(app.list_rows().len() - 1));
    }

    #[test]
    fn config_picker_supports_numeric_count_moves() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
            fs::write(home.join(name), "x").unwrap();
        }
        let mut picker = super::super::config_picker::ConfigPicker::new(repo, home, None).unwrap();
        let _ = picker.handle_key(key('3'));
        let _ = picker.handle_key(key('j'));
        assert_eq!(picker.cursor, 3);
        let _ = picker.handle_key(key('2'));
        let _ = picker.handle_key(key('k'));
        assert_eq!(picker.cursor, 1);
    }

    #[test]
    fn conflict_marker_error_jumps_to_line_and_explains_source() {
        let mut text = String::new();
        for i in 0..80 {
            text.push_str(&format!("line {i}\n"));
        }
        text.push_str("<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> branch\n");
        let (_tmp, mut app) = setup(&[(".config/foo/big.py", &text)], &[]);
        press(&mut app, ' '); // 选 .config 目录
        press(&mut app, 's');
        let line = match &app.modal {
            Some(Modal::BatchError { line, .. }) => *line,
            other => panic!("expected BatchError, got {other:?}"),
        };
        assert_eq!(line, Some(81));
        assert_eq!(app.focus, Focus::Detail);
        assert!(
            app.detail_scroll >= 70,
            "preview should jump near line 81, scroll={}",
            app.detail_scroll
        );
    }

    #[test]
    fn ot_on_non_conflict_block_gives_feedback_instead_of_silence() {
        let (_tmp, mut app) = setup(&[(".zshrc", "alias x=y\n")], &[]);
        // 整文件候选详情
        let _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::Detail);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
        assert!(app.status.contains("不是"), "status={}", app.status);
        assert!(!app.status.is_empty());
        // 列表焦点按 o 也会提示
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        assert_eq!(app.focus, Focus::List);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        assert!(
            app.status.contains("详情") || app.status.contains("进入"),
            "status={}",
            app.status
        );
    }
}
