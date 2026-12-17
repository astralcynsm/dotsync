mod apply;
mod check;
mod config;
mod diff;
mod git;
mod hook;
mod paths;
mod placeholder;
mod scan;
mod tui;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(
    name = "dotsync",
    version,
    about = "把本机配置选择性收进 dotfiles 仓库的 TUI 工具"
)]
struct Cli {
    /// dotfiles 仓库根目录（默认从当前目录的 git 仓库发现）
    #[arg(long, global = true)]
    repo: Option<PathBuf>,
    /// home 目录（默认 $HOME）
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// 打开交互式 TUI（默认命令）
    Tui,
    /// 检查暂存区内容；不弹 TUI
    Check {
        /// 检查暂存区（git index）里的内容
        #[arg(long)]
        staged: bool,
    },
    /// 管理 git 钩子
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
}

#[derive(Subcommand, Debug)]
enum HookAction {
    /// 安装/更新 pre-commit 钩子
    Install {
        /// 覆盖已存在的非 dotsync 钩子
        #[arg(long)]
        force: bool,
    },
}

fn resolve_repo(cli: &Cli) -> Result<PathBuf> {
    if let Some(repo) = &cli.repo {
        std::fs::canonicalize(repo).with_context(|| format!("无法解析仓库路径 {}", repo.display()))
    } else {
        let cwd = std::env::current_dir().context("无法获取当前目录")?;
        git::discover_repo(&cwd)
    }
}

fn resolve_home(cli: &Cli) -> Result<PathBuf> {
    if let Some(home) = &cli.home {
        return Ok(home.clone());
    }
    match std::env::var_os("HOME") {
        Some(h) => Ok(PathBuf::from(h)),
        None => bail!("未设置 HOME；请用 --home 指定 home 目录"),
    }
}

fn run(mut cli: Cli) -> Result<ExitCode> {
    match cli.command.take().unwrap_or(Command::Tui) {
        Command::Tui => {
            let repo = resolve_repo(&cli)?;
            let home = resolve_home(&cli)?;
            tui::run(repo, home)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Check { staged } => {
            if !staged {
                bail!("目前只支持 `dotsync check --staged`（检查暂存区）");
            }
            let repo = resolve_repo(&cli)?;
            let config = config::Config::load(&repo)?;
            let issues = hook::check_staged(&repo, &config)?;
            if issues.is_empty() {
                return Ok(ExitCode::SUCCESS);
            }
            eprintln!("dotsync: 暂存区检查发现 {} 个问题：", issues.len());
            for issue in &issues {
                eprintln!("  {}: {}", issue.rel, issue.message);
            }
            eprintln!("修复后再提交；紧急情况下可显式使用 git commit --no-verify 跳过。");
            Ok(ExitCode::from(1))
        }
        Command::Hook { action } => {
            let repo = resolve_repo(&cli)?;
            match action {
                HookAction::Install { force } => {
                    let exe = std::env::current_exe().context("无法定位 dotsync 可执行文件")?;
                    let hook = hook::install_hook(&repo, &exe, force)?;
                    println!("已安装 pre-commit 钩子: {}", hook.display());
                    println!("钩子将调用: {}", exe.display());
                    Ok(ExitCode::SUCCESS)
                }
            }
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("dotsync: {e:#}");
            ExitCode::from(1)
        }
    }
}
