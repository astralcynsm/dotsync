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

pub fn install_hook(repo: &Path, exe: &Path, force: bool) -> Result<PathBuf> {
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
    fn quotes_exe_path() {
        let script = hook_script(Path::new("/home/me/it's here/dotsync"));
        assert!(script.contains("'\\''"));
        assert!(script.contains(HOOK_MARKER));
    }
}
