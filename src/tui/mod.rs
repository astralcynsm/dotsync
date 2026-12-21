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
