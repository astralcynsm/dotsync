pub mod app;
pub mod config_picker;
pub mod view;

use crate::config::Config;
use crate::scan::scan;
use anyhow::{Context, Result};
use app::{App, EditorRequest, KeyOutcome};
use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::Command;

/// 列表视口的平滑滚动：只有光标越出当前视口时才移动 `start`，
/// 因此在底部往回移动时选中框会先在列表内往上走，而不是把光标钉在底部。
pub(crate) fn adjust_scroll(cursor: usize, scroll: usize, total: usize, height: usize) -> usize {
    if total == 0 || height == 0 {
        return 0;
    }
    let cursor = cursor.min(total - 1);
    let max_start = total.saturating_sub(height);
    let mut start = scroll.min(max_start);
    if cursor < start {
        start = cursor;
    } else if cursor >= start + height {
        start = cursor + 1 - height;
    }
    start.min(max_start)
}

pub fn run(repo: PathBuf, home: PathBuf) -> Result<()> {
    if !std::io::stdout().is_terminal() {
        anyhow::bail!("dotsync TUI 需要在终端中运行");
    }
    let config_path = repo.join(crate::config::CONFIG_FILE);
    let config = if config_path.exists() {
        Config::load(&repo)?
    } else {
        match config_picker::run_config_picker(repo.clone(), home.clone(), None)? {
            Some(config) => config,
            None => {
                println!("未创建 {}，已退出", config_path.display());
                return Ok(());
            }
        }
    };
    let scan_result = scan(&home, &repo, &config)?;
    let home = scan_result.home.clone();
    let repo = scan_result.repo.clone();
    let mut app = App::new(home, repo, config, scan_result);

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

    let result = run_loop(&mut terminal, &mut app);

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen, Show);
    let _ = terminal.show_cursor();
    result
}

fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
) -> Result<()> {
    loop {
        terminal.draw(|frame| view::render(frame, app))?;
        let event = event::read().context("读取终端事件失败")?;
        let Event::Key(key) = event else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match app.handle_key(key) {
            KeyOutcome::Continue => {}
            KeyOutcome::Quit => break,
            KeyOutcome::Editor(req) => {
                let state_idx = req.state_idx;
                // 暂时退出 TUI，把终端交给编辑器。
                disable_raw_mode().ok();
                execute!(terminal.backend_mut(), LeaveAlternateScreen, Show).ok();
                let result = edit_file(&req);
                enable_raw_mode().ok();
                execute!(terminal.backend_mut(), EnterAlternateScreen).ok();
                let _ = terminal.clear();
                app.apply_editor_result(state_idx, result);
            }
        }
    }
    Ok(())
}

fn edit_file(req: &EditorRequest) -> std::result::Result<Vec<u8>, String> {
    let suffix = std::path::Path::new(&req.label)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    let mut tmp = tempfile::Builder::new()
        .prefix("dotsync-edit-")
        .suffix(&suffix)
        .tempfile()
        .map_err(|e| format!("无法创建临时文件: {e}"))?;
    tmp.write_all(&req.content)
        .map_err(|e| format!("无法写入临时文件: {e}"))?;
    tmp.flush().map_err(|e| format!("刷新临时文件失败: {e}"))?;
    let path = tmp.path().to_path_buf();
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_string());
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("exec {editor} \"$1\""))
        .arg("dotsync-editor")
        .arg(&path)
        .status()
        .map_err(|e| format!("无法启动编辑器 {editor}: {e}"))?;
    if !status.success() {
        return Err(format!("编辑器退出码: {status}"));
    }
    std::fs::read(&path).map_err(|e| format!("无法读取编辑结果: {e}"))
}

#[cfg(test)]
mod scroll_tests {
    use super::adjust_scroll;

    #[test]
    fn scroll_waits_for_cursor_to_leave_viewport() {
        // 高度 5：光标 0..4 时视口不动
        assert_eq!(adjust_scroll(4, 0, 10, 5), 0);
        // 到达底部继续向下才滚动
        assert_eq!(adjust_scroll(5, 0, 10, 5), 1);
        // 从底部往回走：视口保持，光标在视口内向上移动
        assert_eq!(adjust_scroll(4, 1, 10, 5), 1);
        assert_eq!(adjust_scroll(2, 1, 10, 5), 1);
        // 越过视口上沿后视口才跟随
        assert_eq!(adjust_scroll(0, 1, 10, 5), 0);
        // 视口下移后四周边界
        assert_eq!(adjust_scroll(9, 1, 10, 5), 5);
        assert_eq!(adjust_scroll(9, 5, 10, 5), 5);
        assert_eq!(adjust_scroll(0, 0, 0, 5), 0);
        assert_eq!(adjust_scroll(0, 3, 10, 0), 0);
    }
}
