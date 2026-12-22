use crate::config::{CONFIG_FILE, Config};
use anyhow::{Context, Result, bail};
use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::IsTerminal;
use std::path::PathBuf;

/// 展开单个目录时最多列出的条目数；目录本身始终可以直接选为 root。
const MAX_VISIBLE_CHILDREN: usize = 1000;

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    rel: String,
    is_dir: bool,
}

#[derive(Clone, Debug, Default)]
struct DirListing {
    entries: Vec<Entry>,
    truncated: bool,
    error: Option<String>,
}

#[derive(Clone, Debug)]
enum PickerRow {
    Entry {
        rel: String,
        name: String,
        depth: usize,
        is_dir: bool,
        expanded: bool,
    },
    Note {
        text: String,
        depth: usize,
    },
}

#[derive(Debug)]
pub enum PickerOutcome {
    Continue,
    Saved(Config),
    Cancelled,
}

pub struct ConfigPicker {
    repo: PathBuf,
    home: PathBuf,
    existing: Option<Config>,
    selected: BTreeSet<String>,
    expanded: BTreeSet<String>,
    cache: BTreeMap<String, DirListing>,
    pub cursor: usize,
    /// vim 风格数字前缀（例如 5j）。
    pending_count: usize,
    /// 列表视口顶部行号（由渲染时的平滑滚动更新）。
    pub list_scroll: Cell<usize>,
    pub status: String,
}

fn is_strict_ancestor(ancestor: &str, path: &str) -> bool {
    path.strip_prefix(ancestor)
        .is_some_and(|rest| rest.starts_with('/'))
}

impl ConfigPicker {
    pub fn new(repo: PathBuf, home: PathBuf, existing: Option<Config>) -> Result<Self> {
        let home = fs::canonicalize(&home)
            .with_context(|| format!("无法解析 home 目录 {}", home.display()))?;
        let repo = fs::canonicalize(&repo)
            .with_context(|| format!("无法解析仓库目录 {}", repo.display()))?;
        let selected: BTreeSet<String> = existing
            .as_ref()
            .map(|c| c.roots.iter().cloned().collect())
            .unwrap_or_default();
        let status = if selected.is_empty() {
            "用 Space 选择要同步的文件或目录，l/右方向展开目录，s 保存".to_string()
        } else {
            format!(
                "已载入现有配置的 {} 个 root；用 Space 增删，s 保存",
                selected.len()
            )
        };
        let mut picker = Self {
            repo,
            home,
            existing,
            selected,
            expanded: BTreeSet::new(),
            cache: BTreeMap::new(),
            cursor: 0,
            pending_count: 0,
            list_scroll: Cell::new(0),
            status,
        };
        picker.load_dir("")?;
        Ok(picker)
    }

    fn load_dir(&mut self, rel: &str) -> Result<()> {
        if self.cache.contains_key(rel) {
            return Ok(());
        }
        let path = if rel.is_empty() {
            self.home.clone()
        } else {
            crate::paths::safe_join(&self.home, rel)?
        };
        let mut listing = DirListing::default();
        let read_dir = match fs::read_dir(&path) {
            Ok(rd) => rd,
            Err(e) => {
                listing.error = Some(e.to_string());
                self.cache.insert(rel.to_string(), listing);
                return Ok(());
            }
        };
        let mut entries: Vec<(bool, String, Entry)> = Vec::new();
        for item in read_dir {
            let Ok(item) = item else { continue };
            let Ok(name) = item.file_name().into_string() else {
                continue;
            };
            if name == ".git" || name == CONFIG_FILE {
                continue;
            }
            let Ok(ft) = item.file_type() else { continue };
            let is_dir = ft.is_dir();
            let entry_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let sort_key = name.to_lowercase();
            entries.push((
                is_dir,
                sort_key,
                Entry {
                    name,
                    rel: entry_rel,
                    is_dir,
                },
            ));
        }
        entries.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.name.cmp(&b.2.name))
        });
        if entries.len() > MAX_VISIBLE_CHILDREN {
            entries.truncate(MAX_VISIBLE_CHILDREN);
            listing.truncated = true;
        }
        listing.entries = entries.into_iter().map(|(_, _, e)| e).collect();
        self.cache.insert(rel.to_string(), listing);
        Ok(())
    }

    fn append_rows(&self, dir_rel: &str, depth: usize, rows: &mut Vec<PickerRow>) {
        let Some(listing) = self.cache.get(dir_rel) else {
            return;
        };
        if let Some(err) = &listing.error {
            rows.push(PickerRow::Note {
                text: format!("读取失败: {err}"),
                depth,
            });
            return;
        }
        for entry in &listing.entries {
            let expanded = entry.is_dir && self.expanded.contains(&entry.rel);
            rows.push(PickerRow::Entry {
                rel: entry.rel.clone(),
                name: entry.name.clone(),
                depth,
                is_dir: entry.is_dir,
                expanded,
            });
            if expanded {
                self.append_rows(&entry.rel, depth + 1, rows);
            }
        }
        if listing.truncated {
            rows.push(PickerRow::Note {
                text: format!(
                    "… 条目超过 {MAX_VISIBLE_CHILDREN} 项，仅显示前 {MAX_VISIBLE_CHILDREN} 项；可直接选择整个目录"
                ),
                depth,
            });
        }
    }

    fn rows(&self) -> Vec<PickerRow> {
        let mut rows = Vec::new();
        self.append_rows("", 0, &mut rows);
        rows
    }

    /// (选择标记, 是否被上级已选 root 覆盖)
    fn marker(&self, rel: &str) -> (&'static str, bool) {
        if self.selected.contains(rel) {
            ("[x]", false)
        } else if self
            .selected
            .iter()
            .any(|root| is_strict_ancestor(root, rel))
        {
            ("[=]", true)
        } else {
            ("[ ]", false)
        }
    }

    fn clamp_cursor(&mut self) {
        let len = self.rows().len();
        if len == 0 {
            self.cursor = 0;
        } else if self.cursor >= len {
            self.cursor = len - 1;
        }
    }

    fn current_row(&self) -> Option<PickerRow> {
        self.rows().into_iter().nth(self.cursor)
    }

    fn move_cursor(&mut self, down: bool, count: usize) {
        if down {
            let len = self.rows().len();
            if len > 0 {
                self.cursor = (self.cursor + count).min(len - 1);
            }
        } else {
            self.cursor = self.cursor.saturating_sub(count);
        }
    }

    fn expand_dir(&mut self, rel: &str) {
        if let Err(e) = self.load_dir(rel) {
            self.status = format!("无法读取目录 {rel}: {e}");
            return;
        }
        self.expanded.insert(rel.to_string());
    }

    fn toggle_expand_current(&mut self) {
        match self.current_row() {
            Some(PickerRow::Entry {
                rel,
                is_dir: true,
                expanded,
                ..
            }) => {
                if expanded {
                    self.expanded.remove(&rel);
                } else {
                    self.expand_dir(&rel);
                }
            }
            Some(PickerRow::Entry {
                is_dir: false, rel, ..
            }) => {
                self.toggle_path(&rel);
            }
            _ => {}
        }
        self.clamp_cursor();
    }

    fn expand_right(&mut self) {
        if let Some(PickerRow::Entry {
            rel,
            is_dir: true,
            expanded: false,
            ..
        }) = self.current_row()
        {
            self.expand_dir(&rel);
            self.clamp_cursor();
        }
    }

    fn jump_to_parent(&mut self, rel: &str) {
        let Some((parent, _)) = rel.rsplit_once('/') else {
            return;
        };
        if let Some(pos) = self
            .rows()
            .iter()
            .position(|row| matches!(row, PickerRow::Entry { rel, .. } if rel == parent))
        {
            self.cursor = pos;
        }
    }

    fn left(&mut self) {
        match self.current_row() {
            Some(PickerRow::Entry {
                rel,
                is_dir: true,
                expanded: true,
                ..
            }) => {
                self.expanded.remove(&rel);
                self.clamp_cursor();
            }
            Some(PickerRow::Entry { rel, .. }) => self.jump_to_parent(&rel),
            _ => {}
        }
    }

    pub fn toggle_path(&mut self, rel: &str) {
        if self.selected.remove(rel) {
            self.status = format!("已取消 root: {rel}");
            return;
        }
        if let Some(ancestor) = self
            .selected
            .iter()
            .find(|root| is_strict_ancestor(root, rel))
            .cloned()
        {
            self.status = format!("{rel} 已被上级 root {ancestor} 覆盖；先取消上级目录");
            return;
        }
        let removed_children = self
            .selected
            .iter()
            .filter(|root| is_strict_ancestor(rel, root))
            .count();
        self.selected.retain(|root| !is_strict_ancestor(rel, root));
        self.selected.insert(rel.to_string());
        self.status = if removed_children > 0 {
            format!("已选择 root: {rel}（覆盖并移除 {removed_children} 个下级 root）")
        } else {
            format!("已选择 root: {rel}")
        };
    }

    fn toggle_current_path(&mut self) {
        if let Some(PickerRow::Entry { rel, .. }) = self.current_row() {
            self.toggle_path(&rel);
        }
    }

    fn clear_selection(&mut self) {
        self.selected.clear();
        self.status = "已清空所有选择".to_string();
    }

    pub fn save(&mut self) -> std::result::Result<Config, String> {
        let roots: Vec<String> = self.selected.iter().cloned().collect();
        match Config::save_roots(&self.repo, &roots, self.existing.as_ref()) {
            Ok(config) => {
                self.status = format!("已写入 {}", self.repo.join(CONFIG_FILE).display());
                self.existing = Some(config.clone());
                Ok(config)
            }
            Err(e) => {
                let msg = format!("{e:#}");
                self.status = format!("保存失败: {msg}");
                Err(msg)
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PickerOutcome {
        if !key.modifiers.contains(KeyModifiers::CONTROL)
            && let KeyCode::Char(c) = key.code
            && c.is_ascii_digit()
        {
            let digit = c.to_digit(10).unwrap_or(0) as usize;
            if self.pending_count > 0 || digit != 0 {
                self.pending_count = self.pending_count.saturating_mul(10).saturating_add(digit);
                self.status = format!("计数: {}（等待 j/k）", self.pending_count);
            }
            return PickerOutcome::Continue;
        }
        let motion_count = if self.pending_count > 0 {
            self.pending_count
        } else {
            1
        };
        self.pending_count = 0;
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return PickerOutcome::Cancelled,
            KeyCode::Char('s') => {
                if let Ok(config) = self.save() {
                    return PickerOutcome::Saved(config);
                }
                return PickerOutcome::Continue;
            }
            KeyCode::Char('n') => self.clear_selection(),
            KeyCode::Up | KeyCode::Char('k') => self.move_cursor(false, motion_count),
            KeyCode::Down | KeyCode::Char('j') => self.move_cursor(true, motion_count),
            KeyCode::Right | KeyCode::Char('l') => self.expand_right(),
            KeyCode::Left | KeyCode::Char('h') => self.left(),
            KeyCode::Enter => self.toggle_expand_current(),
            KeyCode::Char(' ') => self.toggle_current_path(),
            _ => {}
        }
        self.clamp_cursor();
        PickerOutcome::Continue
    }
}

fn render_picker(frame: &mut Frame, picker: &ConfigPicker) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(5),
            Constraint::Length(5),
        ])
        .split(area);

    let header = format!(
        "dotsync config  仓库: {}  home: {}  已选: {} 项",
        picker.repo.display(),
        picker.home.display(),
        picker.selected.len()
    );
    frame.render_widget(
        Paragraph::new(header).style(Style::default().add_modifier(Modifier::BOLD)),
        chunks[0],
    );

    let main = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(68), Constraint::Percentage(32)])
        .split(chunks[1]);

    let rows = picker.rows();
    let inner_height = main[0].height.saturating_sub(2) as usize;
    let cursor = picker.cursor.min(rows.len().saturating_sub(1));
    let start = super::adjust_scroll(cursor, picker.list_scroll.get(), rows.len(), inner_height);
    picker.list_scroll.set(start);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (pos, row) in rows.iter().enumerate().skip(start).take(inner_height) {
        let is_current = pos == picker.cursor;
        match row {
            PickerRow::Entry {
                rel,
                name,
                depth,
                is_dir,
                expanded,
            } => {
                let (marker, covered) = picker.marker(rel);
                let indent = "  ".repeat(*depth);
                let arrow = if *is_dir {
                    if *expanded { "▾" } else { "▸" }
                } else {
                    " "
                };
                let suffix = if *is_dir { "/" } else { "" };
                let covered_note = if covered {
                    "  (由上级 root 覆盖)"
                } else {
                    ""
                };
                let text = format!("{indent}{arrow} {marker} {name}{suffix}{covered_note}");
                let style = if is_current {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else if covered {
                    Style::default().fg(Color::DarkGray)
                } else if picker.selected.contains(rel) {
                    Style::default().fg(Color::Green)
                } else if *is_dir {
                    Style::default().fg(Color::Cyan)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(text, style)));
            }
            PickerRow::Note { text, depth } => {
                let line = format!("{}{}", "  ".repeat(*depth), text);
                lines.push(Line::from(Span::styled(
                    line,
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
    }
    let left = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" 选择要同步的路径，保存为 .dotsync.toml roots "),
    );
    frame.render_widget(left, main[0]);

    let max_rows = main[1].height.saturating_sub(2) as usize;
    let mut selected_lines: Vec<Line<'static>> = Vec::new();
    if picker.selected.is_empty() {
        selected_lines.push(Line::from(Span::styled(
            "（尚未选择任何路径）",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for (i, root) in picker.selected.iter().enumerate() {
            if i >= max_rows.saturating_sub(1) {
                selected_lines.push(Line::from(format!(
                    "… 另有 {} 项",
                    picker.selected.len() - i
                )));
                break;
            }
            selected_lines.push(Line::from(Span::styled(
                format!("• {root}"),
                Style::default().fg(Color::Green),
            )));
        }
    }
    let right = Paragraph::new(selected_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!(" 已选 roots ({}) ", picker.selected.len())),
    );
    frame.render_widget(right, main[1]);

    let footer = Paragraph::new(format!(
        "{}\nj/k 移动  Space 选择/取消  n 清空  s 保存  q/Esc 取消\nl/右方向 展开目录   h/左方向 折叠或回父目录   Enter 展开目录/选择文件",
        picker.status
    ))
    .block(Block::default().borders(Borders::ALL));
    frame.render_widget(footer, chunks[2]);
}

fn picker_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    picker: &mut ConfigPicker,
) -> Result<Option<Config>> {
    loop {
        terminal.draw(|frame| render_picker(frame, picker))?;
        let event = event::read().context("读取终端事件失败")?;
        let Event::Key(key) = event else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match picker.handle_key(key) {
            PickerOutcome::Continue => {}
            PickerOutcome::Saved(config) => return Ok(Some(config)),
            PickerOutcome::Cancelled => return Ok(None),
        }
    }
}

/// 交互选择 roots 并写入 `.dotsync.toml`。返回保存后的配置；取消时返回 None。
pub fn run_config_picker(
    repo: PathBuf,
    home: PathBuf,
    existing: Option<Config>,
) -> Result<Option<Config>> {
    if !std::io::stdout().is_terminal() {
        bail!("dotsync config 需要在终端中运行");
    }
    let mut picker = ConfigPicker::new(repo, home, existing)?;
    enable_raw_mode().context("无法进入终端 raw 模式")?;
    let mut stdout = std::io::stdout();
    if let Err(e) = execute!(stdout, EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(e).context("无法进入备用屏幕");
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = match Terminal::new(backend) {
        Ok(t) => t,
        Err(e) => {
            let _ = disable_raw_mode();
            let mut out = std::io::stdout();
            let _ = execute!(out, LeaveAlternateScreen, Show);
            return Err(e).context("初始化终端失败");
        }
    };

    let result = picker_loop(&mut terminal, &mut picker);

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen, Show);
    let _ = terminal.show_cursor();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use tempfile::tempdir;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(home.join(".config/nvim")).unwrap();
        fs::create_dir_all(home.join(".config/foot")).unwrap();
        fs::create_dir_all(home.join("notes/sub")).unwrap();
        fs::create_dir_all(&repo).unwrap();
        fs::write(home.join(".zshrc"), "x\n").unwrap();
        fs::write(home.join(".config/nvim/init.lua"), "x\n").unwrap();
        fs::write(home.join(".config/foot/foot.ini"), "x\n").unwrap();
        fs::write(home.join("notes/a.txt"), "x\n").unwrap();
        (tmp, home, repo)
    }

    #[test]
    fn lists_dirs_first_and_selects_nested_roots_consistently() {
        let (_tmp, home, repo) = setup();
        let mut picker = ConfigPicker::new(repo, home, None).unwrap();
        let rows = picker.rows();
        assert!(
            matches!(&rows[0], PickerRow::Entry { name, is_dir: true, .. } if name == ".config")
        );
        assert!(matches!(&rows[1], PickerRow::Entry { name, is_dir: true, .. } if name == "notes"));
        assert!(
            matches!(&rows[2], PickerRow::Entry { name, is_dir: false, .. } if name == ".zshrc")
        );

        // 先选子目录，再选父目录会移除子目录 root
        picker.toggle_path(".config/nvim");
        picker.toggle_path(".config/foot");
        assert_eq!(picker.selected.len(), 2);
        picker.toggle_path(".config");
        assert_eq!(
            picker.selected.iter().cloned().collect::<Vec<_>>(),
            vec![".config".to_string()]
        );
        // 选被父目录覆盖的子路径会被拒绝
        picker.toggle_path(".config/nvim");
        assert_eq!(
            picker.selected.iter().cloned().collect::<Vec<_>>(),
            vec![".config".to_string()]
        );
        // 再取消父目录后可单独选子目录
        picker.toggle_path(".config");
        picker.toggle_path(".config/nvim");
        assert_eq!(
            picker.selected.iter().cloned().collect::<Vec<_>>(),
            vec![".config/nvim".to_string()]
        );
    }

    #[test]
    fn expands_collapses_and_saves_to_dotfile() {
        let (_tmp, home, repo) = setup();
        let existing = Config::parse(
            "roots = [\".zshrc\"]\nexclude = [\"**/*.log\"]\nmax_file_size_kb = 64\n",
        )
        .unwrap();
        let mut picker = ConfigPicker::new(repo.clone(), home, Some(existing)).unwrap();
        assert_eq!(
            picker.selected.iter().cloned().collect::<Vec<_>>(),
            vec![".zshrc".to_string()]
        );
        // 光标初始在 .config 目录；l 展开
        assert!(matches!(
            picker.current_row(),
            Some(PickerRow::Entry { name, is_dir: true, .. }) if name == ".config"
        ));
        assert!(matches!(
            picker.handle_key(key('l')),
            PickerOutcome::Continue
        ));
        let rows = picker.rows();
        assert!(
            matches!(&rows[0], PickerRow::Entry { rel, is_dir: true, expanded: true, .. } if rel == ".config")
        );
        assert!(matches!(&rows[1], PickerRow::Entry { rel, .. } if rel == ".config/foot"));
        assert!(matches!(&rows[2], PickerRow::Entry { rel, .. } if rel == ".config/nvim"));
        // 光标移到 .config/foot 选择
        picker.handle_key(key('j'));
        assert!(matches!(
            picker.current_row(),
            Some(PickerRow::Entry { rel, .. }) if rel == ".config/foot"
        ));
        picker.handle_key(key(' '));
        assert!(picker.selected.contains(".config/foot"));
        // h 折叠回到 .config
        picker.handle_key(key('h'));
        assert!(matches!(
            picker.current_row(),
            Some(PickerRow::Entry { rel, .. }) if rel == ".config"
        ));
        let outcome = picker.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        let PickerOutcome::Saved(config) = outcome else {
            panic!("expected Saved, status={}", picker.status);
        };
        assert_eq!(
            config.roots,
            vec![".config/foot".to_string(), ".zshrc".to_string()]
        );
        assert_eq!(config.exclude_patterns, vec!["**/*.log"]);
        assert_eq!(config.max_file_size_kb, 64);
        let text = fs::read_to_string(repo.join(CONFIG_FILE)).unwrap();
        assert!(text.contains(".config/foot"));
        assert!(text.contains("**/*.log"));
    }

    #[test]
    fn refuses_to_save_with_no_selection() {
        let (_tmp, home, repo) = setup();
        let mut picker = ConfigPicker::new(repo.clone(), home, None).unwrap();
        picker.handle_key(key('s'));
        assert!(picker.status.contains("至少选择一个"));
        assert!(!repo.join(CONFIG_FILE).exists());
    }
}
