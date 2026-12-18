use crate::check::check_content;
use crate::config::{CONFIG_FILE, Config};
use crate::git;
use anyhow::{Context, Result, bail};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const HOOK_MARKER: &str = "# dotsync-managed-hook";

#[derive(Clone, Debug)]
pub struct StagedIssue {
    pub rel: String,
    pub message: String,
}

fn path_in_roots(rel: &str, roots: &[String]) -> bool {
    roots.iter().any(|root| {
        rel == root
            || rel
                .strip_prefix(root.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// 检查暂存区内容（不读工作区）。只检查落在 roots 内、未被 exclude 的路径。
pub fn check_staged(repo: &Path, config: &Config) -> Result<Vec<StagedIssue>> {
    let mut issues = Vec::new();
    for rel in git::staged_paths(repo)? {
        if rel == CONFIG_FILE || config.is_excluded(&rel) || !path_in_roots(&rel, &config.roots) {
            continue;
        }
        let Some(staged) = git::staged_file(repo, &rel)? else {
            continue; // 已删除的文件没有暂存 blob
        };
        let is_symlink = matches!(staged.kind, git::StagedKind::Symlink);
        let report = check_content(&rel, &staged.content, is_symlink);
        for marker in &report.markers {
            issues.push(StagedIssue {
                rel: rel.clone(),
                message: format!("第 {} 行: {}", marker.line, marker.message),
            });
        }
        if let Some(crate::check::SyntaxOutcome::Failed(msg)) = &report.syntax {
            issues.push(StagedIssue {
                rel: rel.clone(),
                message: msg.clone(),
            });
        }
        for finding in &report.secrets {
            let where_ = if finding.line == 0 {
                "文件名".to_string()
            } else {
                format!("第 {} 行", finding.line)
            };
            issues.push(StagedIssue {
                rel: rel.clone(),
                message: format!("疑似敏感信息（{}，{}）", finding.description, where_),
            });
        }
    }
    Ok(issues)
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn hook_script(exe: &Path) -> String {
    format!(
        "#!/bin/sh\n{HOOK_MARKER}\nexec {} check --staged\n",
        shell_quote(&exe.to_string_lossy())
    )
}

/// 全局钩子脚本：先转发仓库自己的非 dotsync pre-commit，再只对仓库根含
/// `.dotsync.toml` 的仓库执行 dotsync 检查；其他仓库直接放行。
pub fn global_hook_script(exe: &Path) -> String {
    format!(
        "#!/bin/sh\n{HOOK_MARKER}\n# 仅对仓库根含 .dotsync.toml 的仓库生效；其他仓库无操作。\n# 先执行该仓库自己的普通 pre-commit（如果有）。\nroot=\"$(git rev-parse --show-toplevel 2>/dev/null)\" || exit 0\ncommon=\"$(git rev-parse --git-common-dir 2>/dev/null)\" || common=\"\"\nif [ -n \"$common\" ]; then\n    case \"$common\" in\n        /*) ;;\n        *) common=\"$root/$common\" ;;\n    esac\n    local_hook=\"$common/hooks/pre-commit\"\n    if [ -x \"$local_hook\" ] && [ \"$local_hook\" != \"$0\" ]; then\n        if ! grep -q \"dotsync-managed-hook\" \"$local_hook\" 2>/dev/null; then\n            \"$local_hook\" \"$@\" || exit $?\n        fi\n    fi\nfi\n[ -f \"$root/.dotsync.toml\" ] || exit 0\nexec {} check --staged\n",
        shell_quote(&exe.to_string_lossy())
    )
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("未设置 HOME，无法定位全局 hooks 目录")
}

fn expand_tilde(raw: &str) -> Result<PathBuf> {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return Ok(home_dir()?.join(rest));
    }
    if raw.starts_with('~') {
        bail!("不支持 core.hooksPath 中的 ~user 写法: {raw}");
    }
    Ok(PathBuf::from(raw))
}

/// 返回 (hooks 目录, 是否来自已有的 core.hooksPath)。
fn global_hooks_dir() -> Result<(PathBuf, bool)> {
    if let Some(value) = git::global_config_get("core.hooksPath")? {
        if value.is_empty() {
            bail!("git 全局 core.hooksPath 为空；请先删除或改为有效目录");
        }
        let path = expand_tilde(&value)?;
        if !path.is_absolute() {
            bail!(
                "git 全局 core.hooksPath 是相对路径（{value}）；请先改为绝对路径或删除该项后再安装全局钩子"
            );
        }
        return Ok((path, true));
    }
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => home_dir()?.join(".config"),
    };
    Ok((base.join("git/hooks"), false))
}

#[derive(Clone, Debug)]
pub struct GlobalHookInstall {
    pub hook_path: PathBuf,
    pub hooks_dir: PathBuf,
    pub config_changed: bool,
}

/// 安装机器级 pre-commit 钩子，它只对带 `.dotsync.toml` 的仓库生效。
/// 如果用户已经配置了全局 `core.hooksPath`，会安装到那个目录并沿用，不覆盖该配置。
pub fn install_global_hook(exe: &Path, force: bool) -> Result<GlobalHookInstall> {
    let (raw_dir, reused_existing_config) = global_hooks_dir()?;
    fs::create_dir_all(&raw_dir)
        .with_context(|| format!("无法创建全局 hooks 目录 {}", raw_dir.display()))?;
    let dir = fs::canonicalize(&raw_dir)
        .with_context(|| format!("无法解析全局 hooks 目录 {}", raw_dir.display()))?;
    let hook = dir.join("pre-commit");
    if hook.exists() && !force {
        let existing = fs::read_to_string(&hook).unwrap_or_default();
        if !existing.contains(HOOK_MARKER) {
            bail!(
                "全局 pre-commit 钩子已存在且不是 dotsync 安装的: {}；使用 --force 覆盖",
                hook.display()
            );
        }
    }
    fs::write(&hook, global_hook_script(exe))
        .with_context(|| format!("无法写入 {}", hook.display()))?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("无法设置可执行权限 {}", hook.display()))?;

    let config_changed = if reused_existing_config {
        false
    } else {
        git::global_config_set("core.hooksPath", dir.as_os_str())?;
        true
    };

    Ok(GlobalHookInstall {
        hook_path: hook,
        hooks_dir: dir,
        config_changed,
    })
}

pub fn install_hook(repo: &Path, exe: &Path, force: bool) -> Result<PathBuf> {
    if let Some(value) = git::config_get(repo, "core.hooksPath")?
        && !value.is_empty()
    {
        bail!(
            "当前 git 配置启用了 core.hooksPath = {value}，它会覆盖仓库自己的 .git/hooks；请改用 `dotsync hook install --global` 安装机器级钩子，或先取消 core.hooksPath"
        );
    }
    let dir = git::hooks_dir(repo)?;
    fs::create_dir_all(&dir).with_context(|| format!("无法创建 hooks 目录 {}", dir.display()))?;
    let hook = dir.join("pre-commit");
    if hook.exists() && !force {
        let existing = fs::read_to_string(&hook).unwrap_or_default();
        if !existing.contains(HOOK_MARKER) {
            bail!(
                "{} 已存在且不是 dotsync 安装的钩子；使用 --force 覆盖",
                hook.display()
            );
        }
    }
    fs::write(&hook, hook_script(exe)).with_context(|| format!("无法写入 {}", hook.display()))?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("无法设置可执行权限 {}", hook.display()))?;
    Ok(hook)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_matching() {
        let roots = vec![".zshrc".to_string(), ".config/nvim".to_string()];
        assert!(path_in_roots(".zshrc", &roots));
        assert!(!path_in_roots(".zshrc.bak", &roots));
        assert!(path_in_roots(".config/nvim/init.lua", &roots));
        assert!(!path_in_roots(".config/nvim2/init.lua", &roots));
        assert!(!path_in_roots("README.md", &roots));
    }

    #[test]
    fn global_hook_script_gates_on_config_and_chains_local_hook() {
        let script = global_hook_script(Path::new("/opt/dotsync"));
        assert!(script.contains(HOOK_MARKER));
        assert!(script.contains("/opt/dotsync"));
        assert!(script.contains("check --staged"));
        assert!(script.contains("[ -f \"$root/.dotsync.toml\" ] || exit 0"));
        assert!(script.contains("$common/hooks/pre-commit"));
    }

    #[test]
    fn quotes_exe_path() {
        let script = hook_script(Path::new("/home/me/it's here/dotsync"));
        assert!(script.contains("'\\''"));
        assert!(script.contains(HOOK_MARKER));
    }
}
