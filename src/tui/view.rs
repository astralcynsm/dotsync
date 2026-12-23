use super::app::{App, BlockRef, DiffModel, Filter, Focus, ListRow, Modal};
use crate::diff::{ConflictChoice, LineTag, MergeEventKind, TwoWayDiff};
use crate::scan::{EntryData, EntryKind};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use std::collections::BTreeSet;

#[derive(Clone)]
struct DLine {
    text: String,
    style: Style,
}

impl DLine {
    fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }
}

fn plain_style() -> Style {
    Style::default()
}

fn dim_style() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn bold_style() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

fn cursor_style() -> Style {
    Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

fn selected_style() -> Style {
    Style::default().fg(Color::Green)
}

fn secret_style() -> Style {
    Style::default()
        .fg(Color::Black)
        .bg(Color::Yellow)
        .add_modifier(Modifier::BOLD)
}

fn marker_style() -> Style {
    Style::default()
        .fg(Color::White)
        .bg(Color::Red)
        .add_modifier(Modifier::BOLD)
}

fn has_conflict_marker(text: &str) -> bool {
    let t = text.trim_start();
    let t = t.trim_start_matches(|c: char| c.is_ascii_digit() || c == ' ' || c == '|');
    t.starts_with("<<<<<<<") || t.starts_with("=======") || t.starts_with(">>>>>>>")
}

fn secret_lines(state: &super::app::CandidateState) -> BTreeSet<usize> {
    state
        .findings
        .iter()
        .filter(|f| f.line > 0)
        .map(|f| f.line)
        .collect()
}

struct DetailView {
    header: Vec<DLine>,
    body: Vec<DLine>,
    /// 与 `state.blocks()` 一一对应的 body 起始行号。
    block_starts: Vec<usize>,
}

fn preview_content(content: &[u8], max_lines: usize) -> Vec<String> {
    let Ok(text) = std::str::from_utf8(content) else {
        return vec![format!("[二进制文件，{} 字节]", content.len())];
    };
    let mut out = Vec::new();
    for (i, line) in text.split_inclusive('\n').enumerate() {
        if i >= max_lines {
            out.push(format!("…（仅预览前 {max_lines} 行，共更多行）"));
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        out.push(format!("{:>5} | {}", i + 1, trimmed));
    }
    if out.is_empty() {
        out.push("（空文件）".to_string());
    }
    out
}

fn preview_lines(data: Option<&EntryData>, max_lines: usize) -> Vec<String> {
    let Some(data) = data else {
        return vec!["（文件不存在）".to_string()];
    };
    if data.kind == EntryKind::Symlink {
        return vec![format!(
            "符号链接 -> {}",
            data.link_target
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        )];
    }
    preview_content(&data.content, max_lines)
}

/// 给三路合并事件展示「base → side」的行级 diff 区块。
fn push_diff_section(
    body: &mut Vec<DLine>,
    base: &[String],
    side: &[String],
    label: &str,
    label_style: Style,
    indent: &str,
) {
    body.push(DLine::new(label, label_style));
    let base_text: String = base.concat();
    let side_text: String = side.concat();
    let diff = TwoWayDiff::from_text(&base_text, &side_text);
    for line in &diff.lines {
        let text = line.text.trim_end_matches(['\r', '\n']);
        let style = if has_conflict_marker(text) {
            marker_style()
        } else {
            match line.tag {
                LineTag::Equal => dim_style(),
                LineTag::Delete => Style::default().fg(Color::Red),
                LineTag::Insert => Style::default().fg(Color::Green),
            }
        };
        let prefix = match line.tag {
            LineTag::Equal => "  ",
            LineTag::Delete => "- ",
            LineTag::Insert => "+ ",
        };
        body.push(DLine::new(format!("{indent}{prefix}{text}"), style));
    }
}

fn selection_marker(state: &super::app::CandidateState) -> String {
    if state.placeholder_selected {
        return "[P]".to_string();
    }
    if state.custom_override.is_some() {
        return "[E]".to_string();
    }
    match &state.model {
        DiffModel::Added(w)
        | DiffModel::Deleted(w)
        | DiffModel::ModifiedWhole(w)
        | DiffModel::ModeOnly(w) => {
            if w.selected {
                "[x]".to_string()
            } else {
                "[ ]".to_string()
            }
        }
        DiffModel::TwoWay { diff, selected } => {
            if selected.is_empty() {
                "[ ]".to_string()
            } else {
                format!("[{}/{}]", selected.len(), diff.hunks.len())
            }
        }
        DiffModel::ThreeWay {
            diff,
            selected,
            resolutions,
        } => {
            let selectable = diff.selectable().count();
            if selected.is_empty() && resolutions.is_empty() {
                "[ ]".to_string()
            } else {
                format!(
                    "[{}/{} + {}c]",
                    selected.len(),
                    selectable,
                    resolutions.len()
                )
            }
        }
    }
}

fn build_detail(state: &super::app::CandidateState, app: &App) -> DetailView {
    let blocks = state.blocks();
    let current_block = if app.focus == Focus::Detail {
        blocks.get(app.detail_cursor).copied()
    } else {
        None
    };
    let mut header = Vec::new();
    header.push(DLine::new(
        format!(
            "{} {}  {}",
            state.candidate.kind.short(),
            state.candidate.rel,
            selection_marker(state)
        ),
        bold_style(),
    ));
    for warning in &state.candidate.warnings {
        header.push(DLine::new(
            format!("! {warning}"),
            Style::default().fg(Color::Yellow),
        ));
    }
    if !state.findings.is_empty() {
        header.push(DLine::new(
            format!(
                "! 疑似敏感信息：{} 处命中（默认不选；命中行已高亮）{}",
                state.findings.len(),
                if state.secret_ack { "；已确认" } else { "" }
            ),
            Style::default().fg(Color::Yellow),
        ));
        for finding in state.findings.iter().take(8) {
            let loc = if finding.line == 0 {
                "文件名".to_string()
            } else {
                format!("第 {} 行", finding.line)
            };
            header.push(DLine::new(
                format!("    {loc}: {} [{}]", finding.description, finding.rule),
                Style::default().fg(Color::Yellow),
            ));
        }
        if state.findings.len() > 8 {
            header.push(DLine::new(
                format!(
                    "    … 另有 {} 处命中（见文件内高亮行）",
                    state.findings.len() - 8
                ),
                Style::default().fg(Color::Yellow),
            ));
        }
    }
    if let Some(ph) = &state.placeholder
        && state.placeholder_selected
    {
        header.push(DLine::new(
            format!("占位符已选择：{}", ph.rel),
            selected_style(),
        ));
    }
    if state.custom_override.is_some() {
        header.push(DLine::new(
            "已有编辑器结果（覆盖 hunk 选择；按 n 清除）",
            Style::default().fg(Color::Magenta),
        ));
    }
    if let DiffModel::ThreeWay {
        diff, resolutions, ..
    } = &state.model
    {
        let total = diff.conflicts().count();
        if total > 0 {
            let unresolved = diff
                .conflicts()
                .filter(|event| !resolutions.contains_key(&event.id))
                .count();
            header.push(DLine::new(
                format!(
                    "冲突: 共 {total} 个，未解决 {unresolved} 个（o 保留仓库侧 / t 采用 home 侧 / e 编辑器 / c 下一个）"
                ),
                if unresolved > 0 {
                    Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
                } else {
                    selected_style()
                },
            ));
        }
    }

    let mut body: Vec<DLine> = Vec::new();
    let mut block_starts: Vec<usize> = Vec::new();

    match &state.model {
        DiffModel::Added(w) | DiffModel::ModifiedWhole(w) | DiffModel::ModeOnly(w) => {
            block_starts.push(0);
            if matches!(&state.model, DiffModel::ModeOnly(_)) {
                let h_exec = state
                    .candidate
                    .home
                    .as_ref()
                    .map(|d| d.executable)
                    .unwrap_or(false);
                let r_exec = state
                    .candidate
                    .repo
                    .as_ref()
                    .map(|d| d.executable)
                    .unwrap_or(false);
                body.push(DLine::new(
                    format!("可执行位: 仓库 {r_exec} -> home {h_exec}"),
                    plain_style(),
                ));
            }
            let max = 2000;
            let lines = if let Some(over) = &state.custom_override {
                preview_content(over, max)
            } else {
                preview_lines(state.candidate.home.as_ref(), max)
            };
            let secret = secret_lines(state);
            for (idx, line) in lines.into_iter().enumerate() {
                let line_no = idx + 1;
                let style = if has_conflict_marker(&line) {
                    marker_style()
                } else if secret.contains(&line_no) {
                    secret_style()
                } else {
                    plain_style()
                };
                body.push(DLine::new(line, style));
            }
            let _ = w;
        }
        DiffModel::Deleted(w) => {
            block_starts.push(0);
            body.push(DLine::new("将从仓库删除（不动 home）：", plain_style()));
            for line in preview_lines(state.candidate.repo.as_ref(), 2000) {
                let style = if has_conflict_marker(&line) {
                    marker_style()
                } else {
                    Style::default().fg(Color::Red)
                };
                body.push(DLine::new(line, style));
            }
            let _ = w;
        }
        DiffModel::TwoWay { diff, selected } => {
            let secret = secret_lines(state);
            for hunk in &diff.hunks {
                let bidx = block_starts.len();
                block_starts.push(body.len());
                let is_selected = selected.contains(&hunk.id);
                let is_cursor =
                    current_block == Some(BlockRef::Hunk(hunk.id)) && app.focus == Focus::Detail;
                let marker = if is_cursor { "▶" } else { " " };
                let head = format!(
                    "{marker} ── hunk #{bidx}  {}  +{} -{} ──",
                    if is_selected {
                        "[x] 采用 home"
                    } else {
                        "[ ] 保留仓库"
                    },
                    hunk.added,
                    hunk.removed
                );
                let style = if is_cursor {
                    cursor_style()
                } else if is_selected {
                    selected_style().add_modifier(Modifier::BOLD)
                } else {
                    Style::default().add_modifier(Modifier::BOLD)
                };
                body.push(DLine::new(head, style));
                for line in &diff.lines[hunk.display_start..hunk.display_end] {
                    let (prefix, base_style) = match line.tag {
                        LineTag::Equal => ("  ", dim_style()),
                        LineTag::Delete => {
                            if is_selected {
                                ("- ", dim_style())
                            } else {
                                ("- ", Style::default().fg(Color::Red))
                            }
                        }
                        LineTag::Insert => {
                            if is_selected {
                                ("+ ", Style::default().fg(Color::Green))
                            } else {
                                ("+ ", dim_style())
                            }
                        }
                    };
                    let style = if has_conflict_marker(&line.text) {
                        marker_style()
                    } else if line.new_no.is_some_and(|n| secret.contains(&n)) {
                        secret_style()
                    } else {
                        base_style
                    };
                    let old_no = line
                        .old_no
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "·".to_string());
                    let new_no = line
                        .new_no
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "·".to_string());
                    let text = line.text.trim_end_matches(['\r', '\n']);
                    body.push(DLine::new(
                        format!("{old_no:>4} {new_no:>4} {prefix}{text}"),
                        style,
                    ));
                }
            }
            if diff.hunks.is_empty() {
                body.push(DLine::new("没有差异 hunk", dim_style()));
            }
        }
        DiffModel::ThreeWay {
            diff,
            selected,
            resolutions,
        } => {
            for event in &diff.events {
                let interactive = event.kind != MergeEventKind::OursOnly;
                let is_cursor = interactive
                    && current_block == Some(BlockRef::Event(event.id))
                    && app.focus == Focus::Detail;
                if interactive {
                    block_starts.push(body.len());
                }
                let marker = if is_cursor { "▶" } else { " " };
                match event.kind {
                    MergeEventKind::OursOnly => {
                        push_diff_section(
                            &mut body,
                            &event.base_lines,
                            &event.ours_lines,
                            &format!("{marker} ── 仓库侧 (ours) 已有改动（自动保留） ──"),
                            Style::default()
                                .fg(Color::Blue)
                                .add_modifier(Modifier::BOLD),
                            "    ",
                        );
                    }
                    MergeEventKind::TheirsChange => {
                        let is_selected = selected.contains(&event.id);
                        let head = format!(
                            "{marker} ── 可并入变更 {}  {} ──",
                            event.id,
                            if is_selected {
                                "[x] 采用 home"
                            } else {
                                "[ ] 保留仓库"
                            }
                        );
                        let style = if is_cursor {
                            cursor_style()
                        } else if is_selected {
                            selected_style().add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().add_modifier(Modifier::BOLD)
                        };
                        body.push(DLine::new(head, style));
                        let label_style = if is_selected {
                            Style::default()
                                .fg(Color::Green)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().add_modifier(Modifier::BOLD)
                        };
                        push_diff_section(
                            &mut body,
                            &event.base_lines,
                            &event.theirs_lines,
                            "    home 侧 (theirs) 相比 HEAD 的改动：",
                            label_style,
                            "      ",
                        );
                        body.push(DLine::new(
                            "    Space 切换是否并入；未选中时保留仓库原内容",
                            dim_style(),
                        ));
                    }
                    MergeEventKind::Conflict => {
                        let choice = resolutions.get(&event.id).copied();
                        let state_label = match choice {
                            None => "未解决",
                            Some(ConflictChoice::KeepOurs) => "已选：保留仓库侧",
                            Some(ConflictChoice::TakeTheirs) => "已选：采用 home 侧",
                        };
                        let head = format!("{marker} ── 冲突 {}  {state_label} ──", event.id);
                        let style = if is_cursor {
                            cursor_style()
                        } else if choice.is_none() {
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            selected_style().add_modifier(Modifier::BOLD)
                        };
                        body.push(DLine::new(head, style));
                        let ours_label = match choice {
                            Some(ConflictChoice::KeepOurs) => {
                                "    仓库侧 (ours) 相比 HEAD 的改动  ← 当前选择"
                            }
                            _ => "    仓库侧 (ours) 相比 HEAD 的改动",
                        };
                        let theirs_label = match choice {
                            Some(ConflictChoice::TakeTheirs) => {
                                "    home 侧 (theirs) 相比 HEAD 的改动  ← 当前选择"
                            }
                            _ => "    home 侧 (theirs) 相比 HEAD 的改动",
                        };
                        push_diff_section(
                            &mut body,
                            &event.base_lines,
                            &event.ours_lines,
                            ours_label,
                            Style::default()
                                .fg(Color::Blue)
                                .add_modifier(Modifier::BOLD),
                            "      ",
                        );
                        push_diff_section(
                            &mut body,
                            &event.base_lines,
                            &event.theirs_lines,
                            theirs_label,
                            Style::default()
                                .fg(Color::Green)
                                .add_modifier(Modifier::BOLD),
                            "      ",
                        );
                        body.push(DLine::new(
                            "    操作: o 保留仓库侧   t 采用 home 侧   e 用编辑器手动合并   Space 循环选择",
                            Style::default().fg(Color::Yellow),
                        ));
                    }
                }
            }
            if diff.events.is_empty() {
                body.push(DLine::new("与 HEAD 相比没有需要处理的改动", dim_style()));
            }
        }
    }

    DetailView {
        header,
        body,
        block_starts,
    }
}

fn render_list(frame: &mut Frame, app: &App, area: Rect) {
    let rows = app.list_rows();
    let inner_height = area.height.saturating_sub(2) as usize;
    let cursor = app.list_cursor.min(rows.len().saturating_sub(1));
    let start = super::adjust_scroll(cursor, app.list_scroll.get(), rows.len(), inner_height);
    app.list_scroll.set(start);
    let mut lines: Vec<Line<'static>> = Vec::new();
    if rows.is_empty() {
        lines.push(Line::from(if app.search.is_empty() {
            "没有待处理的差异"
        } else {
            "没有匹配的候选"
        }));
    }
    for (pos, row) in rows.iter().enumerate().skip(start).take(inner_height) {
        let is_current = app.focus == Focus::List && pos == app.list_cursor;
        let (text, has_selection, is_dir) = match row {
            ListRow::Dir {
                name,
                depth,
                expanded,
                descendants,
                ..
            } => {
                let total = descendants.len();
                let selected = descendants
                    .iter()
                    .filter(|&&idx| app.states[idx].has_selection())
                    .count();
                let marker = if selected == 0 {
                    "[ ]"
                } else if selected == total {
                    "[x]"
                } else {
                    "[~]"
                };
                let arrow = if *expanded { "▾" } else { "▸" };
                let indent = "  ".repeat(*depth);
                let counter = if selected == 0 {
                    format!("({total})")
                } else {
                    format!("({selected}/{total})")
                };
                (
                    format!("{indent}{arrow} {marker} {name}/ {counter}"),
                    selected > 0,
                    true,
                )
            }
            ListRow::File {
                state_idx,
                name,
                depth,
                ..
            } => {
                let state = &app.states[*state_idx];
                let marker = selection_marker(state);
                let secret = if state.is_flagged() && !state.secret_ack {
                    "!"
                } else {
                    " "
                };
                let indent = "  ".repeat(*depth);
                (
                    format!(
                        "{indent}{marker} {}{} {name}",
                        state.candidate.kind.short(),
                        secret
                    ),
                    marker != "[ ]",
                    false,
                )
            }
        };
        let style = if is_current {
            cursor_style()
        } else if is_dir {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else if has_selection {
            selected_style()
        } else {
            plain_style()
        };
        lines.push(Line::from(Span::styled(text, style)));
    }
    let title = if app.search_editing {
        format!(" 搜索: /{}_  (Enter 确认, Esc 取消) ", app.search)
    } else if !app.search.is_empty() {
        format!(
            " 候选 {} [{}] 搜索: \"{}\" ",
            app.visible_indices().len(),
            app.filter.label(),
            app.search
        )
    } else {
        format!(
            " 候选 {} [{}]{} ",
            app.visible_indices().len(),
            app.filter.label(),
            if app.filter != Filter::All {
                "（f 切换）"
            } else {
                ""
            }
        )
    };
    let border_style = if app.focus == Focus::List {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let paragraph = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(border_style)
            .title(title),
    );
    frame.render_widget(paragraph, area);
}

fn render_directory_detail(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    rel: &str,
    expanded: bool,
    descendants: &[usize],
) {
    let mut added = 0usize;
    let mut modified = 0usize;
    let mut deleted = 0usize;
    let mut selected = 0usize;
    let mut flagged = 0usize;
    for &idx in descendants {
        let state = &app.states[idx];
        match state.candidate.kind {
            crate::scan::ChangeKind::Added => added += 1,
            crate::scan::ChangeKind::Modified => modified += 1,
            crate::scan::ChangeKind::Deleted => deleted += 1,
        }
        if state.has_selection() {
            selected += 1;
        }
        if state.is_flagged() && !state.secret_ack {
            flagged += 1;
        }
    }
    let total = descendants.len();
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        format!("目录 {rel}/"),
        bold_style(),
    )));
    lines.push(Line::from(if expanded {
        "状态: 展开".to_string()
    } else {
        "状态: 折叠".to_string()
    }));
    lines.push(Line::from(format!(
        "本目录候选: {total} 个（新增 {added} / 修改 {modified} / 删除 {deleted}）"
    )));
    lines.push(Line::from(format!(
        "本目录已选: {selected}/{total}（顶部为全部已选）"
    )));
    if flagged > 0 {
        lines.push(Line::from(Span::styled(
            format!("! 本目录未确认疑似敏感文件: {flagged}（目录全选会跳过它们）"),
            Style::default().fg(Color::Yellow),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(
        "Space  全选 / 取消此目录（跳过未确认的敏感文件）",
    ));
    lines.push(Line::from("a      全选非敏感文件      n  清空此目录"));
    lines.push(Line::from("l / Enter  展开    h  折叠或回到父目录"));
    lines.push(Line::from("Tab / Esc  返回列表"));
    let border_style = if app.focus == Focus::Detail {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let paragraph = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(border_style)
            .title(" 目录详情 "),
    );
    frame.render_widget(paragraph, area);
}

fn render_detail(frame: &mut Frame, app: &App, area: Rect) {
    if let Some(ListRow::Dir {
        rel,
        expanded,
        descendants,
        ..
    }) = app.current_row()
    {
        render_directory_detail(frame, app, area, &rel, expanded, &descendants);
        return;
    }
    let Some(state) = app.current_state() else {
        let p = Paragraph::new("没有候选文件")
            .block(Block::default().borders(Borders::ALL).title(" 详情 "));
        frame.render_widget(p, area);
        return;
    };
    let detail = build_detail(state, app);
    let inner_height = area.height.saturating_sub(2) as usize;
    let header_len = detail.header.len();
    let mut lines: Vec<Line<'static>> = Vec::new();
    for line in &detail.header {
        lines.push(Line::from(Span::styled(line.text.clone(), line.style)));
    }
    let current_idx = app.detail_cursor;
    let block_start = detail.block_starts.get(current_idx).copied().unwrap_or(0);
    let body_height = inner_height.saturating_sub(header_len);
    if body_height == 0 {
        // 空间极小时至少显示一行正文
    }
    let take = body_height.max(1);
    let max_offset = detail.body.len().saturating_sub(take);
    let max_extra = max_offset.saturating_sub(block_start);
    app.detail_scroll_cap.set(max_extra);
    let effective_scroll = app.detail_scroll.min(max_extra);
    let offset = block_start.saturating_add(effective_scroll);
    let start = offset.min(detail.body.len());
    for line in detail.body.iter().skip(start).take(take) {
        lines.push(Line::from(Span::styled(line.text.clone(), line.style)));
    }
    let title = format!(
        " 详情 {} ",
        match app.focus {
            Focus::List => "（Tab 进入）",
            Focus::Detail => {
                "（j/k 选块/滚动，Space 切换，o/t 冲突，c 下一个冲突，e 编辑器，h/Esc 返回左侧）"
            }
        }
    );
    let border_style = if app.focus == Focus::Detail {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let paragraph = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(title),
        )
        .wrap(ratatui::widgets::Wrap { trim: false });
    frame.render_widget(paragraph, area);
}

fn render_secret_modal(frame: &mut Frame, app: &App, rect: Rect) {
    let Some(Modal::SecretPrompt {
        state_idx,
        findings,
        placeholder_available,
        pending,
    }) = &app.modal
    else {
        return;
    };
    let rel = app
        .states
        .get(*state_idx)
        .map(|s| s.candidate.rel.as_str())
        .unwrap_or("?");
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        format!("{rel} 疑似包含敏感信息，默认不选："),
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )));
    for f in findings.iter().take(12) {
        let where_ = if f.line == 0 {
            "文件名".to_string()
        } else {
            format!("第 {} 行", f.line)
        };
        lines.push(Line::from(format!(
            "  - {where_}: {}（{}）",
            f.description, f.rule
        )));
    }
    if findings.len() > 12 {
        lines.push(Line::from(format!("  … 另有 {} 条", findings.len() - 12)));
    }
    lines.push(Line::from(""));
    if *placeholder_available {
        lines.push(Line::from(
            "[p] 创建占位符文件（.example，不含敏感信息；不纳入真实文件）",
        ));
    } else {
        lines.push(Line::from("[p] 创建占位符（不可用：无法生成或目标已存在）"));
    }
    lines.push(Line::from("[i] 仍然纳入真实文件（需确认）"));
    lines.push(Line::from("[s]/Esc 跳过（保持未选）"));
    let _ = pending;
    let p = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" 疑似敏感信息 "),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(Clear, rect);
    frame.render_widget(p, rect);
}

fn render_confirm_modal(frame: &mut Frame, app: &App, rect: Rect) {
    let Some(Modal::ConfirmApply(batch)) = &app.modal else {
        return;
    };
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        format!("将写入仓库并暂存 {} 个路径：", batch.plans.len()),
        bold_style(),
    )));
    for s in &batch.summaries {
        lines.push(Line::from(format!("  {s}")));
    }
    if !batch.warnings.is_empty() {
        lines.push(Line::from(""));
        for w in &batch.warnings {
            lines.push(Line::from(Span::styled(
                format!("! {w}"),
                Style::default().fg(Color::Yellow),
            )));
        }
    }
    if !batch.unconfirmed_secret_indices.is_empty() {
        lines.push(Line::from(Span::styled(
            "! 以上包含疑似敏感信息；按 y 将确认纳入这些文件。",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from("[y] 确认写入并暂存    [n]/Esc 取消"));
    let p = Paragraph::new(lines)
        .block(Block::default().borders(Borders::ALL).title(" 确认应用 "))
        .wrap(Wrap { trim: false });
    frame.render_widget(Clear, rect);
    frame.render_widget(p, rect);
}

fn render_message_modal(frame: &mut Frame, app: &App, rect: Rect) {
    let Some(Modal::Message { title, body }) = &app.modal else {
        return;
    };
    let mut lines: Vec<Line<'static>> = body
        .split('\n')
        .map(|l| Line::from(l.to_string()))
        .collect();
    lines.push(Line::from(""));
    lines.push(Line::from("按任意键关闭"));
    let p = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" {title} ")),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(Clear, rect);
    frame.render_widget(p, rect);
}

fn render_batch_error_modal(frame: &mut Frame, app: &App, rect: Rect) {
    let Some(Modal::BatchError {
        state_idx,
        message,
        editor_available,
        line,
    }) = &app.modal
    else {
        return;
    };
    let rel = app
        .states
        .get(*state_idx)
        .map(|s| s.candidate.rel.as_str())
        .unwrap_or("?");
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        format!("目标文件: {rel}"),
        bold_style(),
    )));
    lines.push(Line::from(message.clone()));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        if let Some(line) = line {
            format!("已跳到第 {line} 行附近（命中行已高亮）。")
        } else {
            "已跳到目标文件详情。".to_string()
        },
        Style::default().fg(Color::Cyan),
    )));
    lines.push(Line::from(
        "注意：<<<<<<< / ======= / >>>>>>> 是该文件现有内容自带的，不是 dotsync 生成的；dotsync 还没有写入任何文件。",
    ));
    if *editor_available {
        lines.push(Line::from(
            "按 e 用编辑器打开该文件，删除或解决这些标记；保存后会自动重新检查，再按 s 应用。",
        ));
    } else {
        lines.push(Line::from(
            "该文件不支持编辑器；请手动处理、调整 hunk 选择，或取消选择。",
        ));
    }
    lines.push(Line::from("其他按键 / Esc 关闭本提示（留在目标文件详情）"));
    let p = Paragraph::new(lines)
        .block(Block::default().borders(Borders::ALL).title(" 无法应用 "))
        .wrap(Wrap { trim: false });
    frame.render_widget(Clear, rect);
    frame.render_widget(p, rect);
}

pub fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(4),
        ])
        .split(area);

    let selected = app.states.iter().filter(|s| s.has_selection()).count();
    let header_text = format!(
        "dotsync  仓库: {}  home: {}  候选: {}  已选: {}/{}  扫描跳过(不计入候选): {}",
        app.repo.display(),
        app.home.display(),
        app.states.len(),
        selected,
        app.states.len(),
        app.skipped.len()
    );
    frame.render_widget(Paragraph::new(header_text).style(bold_style()), chunks[0]);

    let main = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(38), Constraint::Percentage(62)])
        .split(chunks[1]);
    render_list(frame, app, main[0]);
    render_detail(frame, app, main[1]);

    let hints = if app.search_editing {
        "输入路径关键字  Enter 确认  Esc 取消  Backspace 删除"
    } else {
        match app.focus {
            Focus::List => {
                "j/k 移动  gg/G 顶/底  10j/10k  h 折叠/父目录  l 展开/进右侧  / 搜索  Space 切换/目录全选  a 全选  n 清空  f 筛选  s 应用  q 退出"
            }
            Focus::Detail => {
                "j/k 选块/滚动  gg/G 顶/底  10j/10k  Space 切换  o/t 冲突取舍  c 下一个冲突  a 全选  n 清空  e 编辑器  h/Esc 回左侧  s 应用  q 退出"
            }
        }
    };
    let footer = Paragraph::new(format!("{}\n{hints}", app.status))
        .block(Block::default().borders(Borders::ALL));
    frame.render_widget(footer, chunks[2]);

    if let Some(modal) = &app.modal {
        let title_lines = match modal {
            Modal::Message { body, .. } => body.lines().count() as u16 + 3,
            Modal::SecretPrompt { findings, .. } => findings.len().min(12) as u16 + 9,
            Modal::ConfirmApply(batch) => (batch.summaries.len() + batch.warnings.len()) as u16 + 7,
            Modal::BatchError { .. } => 12,
        };
        let width = area.width.saturating_sub(4).clamp(1, 100);
        let height = if area.height > 2 {
            title_lines.max(5).min(area.height - 2)
        } else {
            area.height
        };
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let rect = Rect::new(x, y, width, height);
        match modal {
            Modal::Message { .. } => render_message_modal(frame, app, rect),
            Modal::SecretPrompt { .. } => render_secret_modal(frame, app, rect),
            Modal::ConfirmApply(_) => render_confirm_modal(frame, app, rect),
            Modal::BatchError { .. } => render_batch_error_modal(frame, app, rect),
        }
    }
}
