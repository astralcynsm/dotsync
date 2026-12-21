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
use std::path::{Path, PathBuf};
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
    /// 交互选择要同步的文件/目录，并写入仓库根的 .dotsync.toml
    Config,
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
        /// 安装到机器级全局 git hooks（core.hooksPath），只对带 .dotsync.toml 的仓库生效
        #[arg(long)]
        global: bool,
    },
}

/// 从 cwd 向上找 dotfiles 根目录：
/// 1. 最近的含 `.dotsync.toml` 的目录（不要求是 git 仓库）
/// 2. 若先遇到 `.git`，则退回按 git 仓库根发现（之后缺少配置会给出明确错误）
/// 3. 都没有时返回 git 发现错误
fn find_dotsync_root(cwd: &Path) -> Result<PathBuf> {
    for ancestor in cwd.ancestors() {
        if ancestor.join(config::CONFIG_FILE).is_file() {
            return std::fs::canonicalize(ancestor)
                .with_context(|| format!("无法解析仓库路径 {}", ancestor.display()));
        }
        if ancestor.join(".git").exists() {
            break;
        }
    }
    git::discover_repo(cwd)
}

fn resolve_repo(cli: &Cli) -> Result<PathBuf> {
    if let Some(repo) = &cli.repo {
        std::fs::canonicalize(repo).with_context(|| format!("无法解析仓库路径 {}", repo.display()))
    } else {
        let cwd = std::env::current_dir().context("无法获取当前目录")?;
        find_dotsync_root(&cwd).with_context(|| {
            format!(
                "当前目录不在 git 仓库中，也没有找到含 {} 的目录；请用 --repo 指定",
                config::CONFIG_FILE
            )
        })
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
        Command::Config => {
            let repo = resolve_repo(&cli)?;
            let home = resolve_home(&cli)?;
            let config_path = repo.join(config::CONFIG_FILE);
            let existing = if config_path.exists() {
                Some(config::Config::load(&repo)?)
            } else {
                None
            };
            match tui::config_picker::run_config_picker(repo, home, existing)? {
                Some(_) => {
                    println!("已写入 {}", config_path.display());
                    Ok(ExitCode::SUCCESS)
                }
                None => {
                    println!("未修改配置");
                    Ok(ExitCode::SUCCESS)
                }
            }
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
        Command::Hook { action } => match action {
            HookAction::Install { force, global } => {
                let exe = std::env::current_exe().context("无法定位 dotsync 可执行文件")?;
                if global {
                    if cli.repo.is_some() {
                        bail!("--repo 不能与 `hook install --global` 一起使用");
                    }
                    let info = hook::install_global_hook(&exe, force)?;
                    println!("已安装全局 pre-commit 钩子: {}", info.hook_path.display());
                    if info.config_changed {
                        println!(
                            "已设置 git 全局 core.hooksPath = {}",
                            info.hooks_dir.display()
                        );
                    } else {
                        println!(
                            "沿用已有的 git 全局 core.hooksPath = {}",
                            info.hooks_dir.display()
                        );
                    }
                    println!("该钩子只对仓库根含 .dotsync.toml 的仓库生效；其他仓库直接放行。");
                    println!("钩子将调用: {}", exe.display());
                } else {
                    let repo = resolve_repo(&cli)?;
                    let hook = hook::install_hook(&repo, &exe, force)?;
                    println!("已安装 pre-commit 钩子: {}", hook.display());
                    println!("钩子将调用: {}", exe.display());
                    println!("要在本机所有仓库自动生效，可改用: dotsync hook install --global");
                }
                Ok(ExitCode::SUCCESS)
            }
        },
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn finds_nearest_dotsync_config_even_without_git() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("dotfiles");
        let nested = root.join("a/b");
        fs::create_dir_all(&nested).unwrap();
        fs::write(root.join(config::CONFIG_FILE), "roots = [\".zshrc\"]\n").unwrap();
        let found = find_dotsync_root(&nested).unwrap();
        assert_eq!(found, fs::canonicalize(&root).unwrap());
    }

    #[test]
    fn does_not_cross_git_boundary_to_outer_config() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let inner = outer.join("inner");
        fs::create_dir_all(inner.join(".git")).unwrap();
        fs::write(outer.join(config::CONFIG_FILE), "roots = [\".zshrc\"]\n").unwrap();
        assert!(find_dotsync_root(&inner).is_err());
    }
}
