use crate::check::{SyntaxOutcome, check_content};
use crate::config::Config;
use crate::git;
use crate::paths::{create_safe_parents, safe_join};
use crate::scan::{ChangeKind, EntryData, Fingerprint, read_entry};
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

#[derive(Clone, Debug)]
pub enum TargetData {
    Regular { content: Vec<u8>, executable: bool },
    Symlink { target: PathBuf },
}

#[derive(Clone, Debug)]
pub enum FileAction {
    Write(TargetData),
    Delete,
}

#[derive(Clone, Debug)]
pub struct PlannedChange {
    pub rel: String,
    pub kind: ChangeKind,
    pub expected_home: Option<Fingerprint>,
    pub expected_repo: Option<Fingerprint>,
    pub action: FileAction,
    /// 用户已经明确确认要纳入疑似密钥。
    pub allow_secrets: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ApplySummary {
    pub changed: Vec<String>,
}

fn current_entry(base: &Path, rel: &str, max: u64) -> Result<Option<EntryData>> {
    let path = safe_join(base, rel)?;
    match fs::symlink_metadata(&path) {
        Ok(_) => read_entry(base, rel, max).map(Some),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("无法检查 {}", path.display())),
    }
}

fn verify_side(
    side: &str,
    base: &Path,
    rel: &str,
    expected: &Option<Fingerprint>,
    max: u64,
) -> Result<()> {
    let actual = current_entry(base, rel, max)?;
    match (expected, actual) {
        (None, None) => Ok(()),
        (Some(exp), Some(act)) if exp == &act.fingerprint => Ok(()),
        (Some(_), None) => bail!("{side} 中的 {rel} 在扫描后消失了，请重新扫描"),
        (None, Some(_)) => bail!("{side} 中的 {rel} 在扫描后出现了，请重新扫描"),
        (Some(_), Some(_)) => bail!("{side} 中的 {rel} 在扫描后发生了变化，请重新扫描"),
    }
}

fn verify_plan(repo: &Path, home: &Path, plan: &PlannedChange, max: u64) -> Result<()> {
    verify_side("home", home, &plan.rel, &plan.expected_home, max)?;
    verify_side("repo", repo, &plan.rel, &plan.expected_repo, max)?;
    match plan.kind {
        ChangeKind::Added => {
            if plan.expected_repo.is_some() {
                bail!("内部错误：新增候选 {} 不应有仓库指纹", plan.rel);
            }
        }
        ChangeKind::Modified => {
            if plan.expected_home.is_none() || plan.expected_repo.is_none() {
                bail!("内部错误：修改候选 {} 缺少指纹", plan.rel);
            }
        }
        ChangeKind::Deleted => {
            if plan.expected_home.is_some() {
                bail!("内部错误：删除候选 {} 不应有 home 指纹", plan.rel);
            }
        }
    }
    Ok(())
}

fn validate_write(plan: &PlannedChange) -> Result<()> {
    let FileAction::Write(target) = &plan.action else {
        return Ok(());
    };
    let (content, is_symlink): (Vec<u8>, bool) = match target {
        TargetData::Regular { content, .. } => (content.clone(), false),
        TargetData::Symlink { target } => {
            use std::os::unix::ffi::OsStrExt;
            (target.as_os_str().as_bytes().to_vec(), true)
        }
    };
    let report = check_content(&plan.rel, &content, is_symlink);
    if !report.markers.is_empty() {
        bail!(
            "{} 仍包含冲突标记（第 {} 行）",
            plan.rel,
            report.markers[0].line
        );
    }
    if let Some(SyntaxOutcome::Failed(msg)) = &report.syntax {
        bail!("{} 语法校验失败: {msg}", plan.rel);
    }
    if !report.secrets.is_empty() && !plan.allow_secrets {
        bail!("{} 疑似包含敏感信息，未确认纳入", plan.rel);
    }
    Ok(())
}

fn write_regular(repo: &Path, rel: &str, content: &[u8], executable: bool) -> Result<()> {
    create_safe_parents(repo, rel)?;
    let path = safe_join(repo, rel)?;
    if let Ok(md) = fs::symlink_metadata(&path) {
        if md.file_type().is_dir() {
            bail!("目标路径是目录，拒绝覆盖: {}", path.display());
        }
        if md.file_type().is_symlink() {
            // rename 会替换符号链接本身，不会跟随；显式确认即可。
        }
    }
    let parent = path.parent().context("目标路径缺少父目录")?;
    let mut tmp = NamedTempFile::new_in(parent)
        .with_context(|| format!("无法在 {} 创建临时文件", parent.display()))?;
    tmp.write_all(content).context("写入临时文件失败")?;
    tmp.flush().context("刷新临时文件失败")?;
    let mode = fs::symlink_metadata(&path)
        .ok()
        .filter(|md| md.file_type().is_file())
        .map(|md| md.permissions().mode() & 0o777)
        .unwrap_or(0o644);
    let mode = if executable {
        mode | 0o111
    } else {
        mode & !0o111
    };
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode))
        .context("设置临时文件权限失败")?;
    tmp.persist(&path)
        .map_err(|e| e.error)
        .with_context(|| format!("无法替换 {}", path.display()))?;
    Ok(())
}

fn write_symlink(repo: &Path, rel: &str, target: &Path) -> Result<()> {
    create_safe_parents(repo, rel)?;
    let path = safe_join(repo, rel)?;
    if let Ok(md) = fs::symlink_metadata(&path)
        && md.file_type().is_dir()
    {
        bail!("目标路径是目录，拒绝覆盖: {}", path.display());
    }
    let parent = path.parent().context("目标路径缺少父目录")?;
    let tmp_path = parent.join(format!(
        ".dotsync-link-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_file(&tmp_path);
    symlink(target, &tmp_path)
        .with_context(|| format!("无法创建临时符号链接 {}", tmp_path.display()))?;
    if let Err(e) = fs::rename(&tmp_path, &path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("无法替换 {}", path.display()));
    }
    Ok(())
}

fn delete_repo_file(repo: &Path, rel: &str) -> Result<()> {
    let path = safe_join(repo, rel)?;
    let md = fs::symlink_metadata(&path)
        .with_context(|| format!("无法检查待删除路径 {}", path.display()))?;
    if md.file_type().is_dir() {
        bail!("拒绝删除目录（只允许文件/符号链接）: {}", path.display());
    }
    fs::remove_file(&path).with_context(|| format!("无法删除 {}", path.display()))?;
    Ok(())
}

/// 校验所有前置条件，然后写入仓库并暂存涉及路径。前置条件不满足时不会写任何文件。
pub fn execute(
    repo: &Path,
    home: &Path,
    config: &Config,
    plans: &[PlannedChange],
) -> Result<ApplySummary> {
    if plans.is_empty() {
        return Ok(ApplySummary::default());
    }
    for plan in plans {
        verify_plan(repo, home, plan, config.max_file_size)?;
        validate_write(plan)?;
    }
    let mut touched = Vec::with_capacity(plans.len());
    for plan in plans {
        match &plan.action {
            FileAction::Write(TargetData::Regular {
                content,
                executable,
            }) => {
                write_regular(repo, &plan.rel, content, *executable)?;
            }
            FileAction::Write(TargetData::Symlink { target }) => {
                write_symlink(repo, &plan.rel, target)?;
            }
            FileAction::Delete => {
                delete_repo_file(repo, &plan.rel)?;
            }
        }
        touched.push(plan.rel.clone());
    }
    git::stage_paths(repo, &touched)?;
    Ok(ApplySummary { changed: touched })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::scan;
    use std::process::Command;
    use tempfile::tempdir;

    fn init_repo(path: &Path) {
        Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["init", "-q"])
            .status()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["config", "user.email", "test@example.com"])
            .status()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["config", "user.name", "Test"])
            .status()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["config", "core.hooksPath", ".git/no-hooks"])
            .status()
            .unwrap();
    }

    #[test]
    fn added_file_is_written_and_staged_only_when_selected() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        fs::write(home.join(".zshrc"), "alias a=b\n").unwrap();
        fs::write(repo.join(".zshrc"), "old\n").unwrap();
        let cfg = Config::parse("roots = [\".zshrc\"]").unwrap();
        let res = scan(&home, &repo, &cfg).unwrap();
        let c = res.candidates.iter().find(|c| c.rel == ".zshrc").unwrap();
        let plan = PlannedChange {
            rel: c.rel.clone(),
            kind: c.kind,
            expected_home: c.home.as_ref().map(|e| e.fingerprint.clone()),
            expected_repo: c.repo.as_ref().map(|e| e.fingerprint.clone()),
            action: FileAction::Write(TargetData::Regular {
                content: c.home.as_ref().unwrap().content.clone(),
                executable: false,
            }),
            allow_secrets: false,
        };
        let summary = execute(&repo, &home, &cfg, &[plan]).unwrap();
        assert_eq!(summary.changed, vec![".zshrc"]);
        assert_eq!(
            fs::read_to_string(repo.join(".zshrc")).unwrap(),
            "alias a=b\n"
        );
        let staged = git::staged_paths(&repo).unwrap();
        assert!(staged.contains(&".zshrc".to_string()));
        // home 未被修改
        assert_eq!(
            fs::read_to_string(home.join(".zshrc")).unwrap(),
            "alias a=b\n"
        );
    }

    #[test]
    fn aborts_if_file_changed_after_scan() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        fs::write(home.join(".zshrc"), "one\n").unwrap();
        let cfg = Config::parse("roots = [\".zshrc\"]").unwrap();
        let res = scan(&home, &repo, &cfg).unwrap();
        let c = res.candidates.iter().find(|c| c.rel == ".zshrc").unwrap();
        let plan = PlannedChange {
            rel: c.rel.clone(),
            kind: c.kind,
            expected_home: c.home.as_ref().map(|e| e.fingerprint.clone()),
            expected_repo: None,
            action: FileAction::Write(TargetData::Regular {
                content: c.home.as_ref().unwrap().content.clone(),
                executable: false,
            }),
            allow_secrets: false,
        };
        fs::write(home.join(".zshrc"), "two\n").unwrap();
        let err = execute(&repo, &home, &cfg, &[plan]).unwrap_err();
        assert!(format!("{err:#}").contains("重新扫描"));
        assert!(!repo.join(".zshrc").exists());
    }

    #[test]
    fn rejects_syntax_errors_and_unconfirmed_secrets() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        fs::write(
            home.join(".zshrc"),
            "has ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij\n",
        )
        .unwrap();
        let cfg = Config::parse("roots = [\".zshrc\"]").unwrap();
        let res = scan(&home, &repo, &cfg).unwrap();
        let c = res.candidates.iter().find(|c| c.rel == ".zshrc").unwrap();
        let mut plan = PlannedChange {
            rel: c.rel.clone(),
            kind: c.kind,
            expected_home: c.home.as_ref().map(|e| e.fingerprint.clone()),
            expected_repo: None,
            action: FileAction::Write(TargetData::Regular {
                content: c.home.as_ref().unwrap().content.clone(),
                executable: false,
            }),
            allow_secrets: false,
        };
        assert!(execute(&repo, &home, &cfg, std::slice::from_ref(&plan)).is_err());
        plan.allow_secrets = true;
        assert!(execute(&repo, &home, &cfg, &[plan]).is_ok());
    }

    #[test]
    fn deletes_repo_file_only() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        fs::write(repo.join(".zshrc"), "old\n").unwrap();
        let cfg = Config::parse("roots = [\".zshrc\"]").unwrap();
        let res = scan(&home, &repo, &cfg).unwrap();
        let c = res.candidates.iter().find(|c| c.rel == ".zshrc").unwrap();
        let plan = PlannedChange {
            rel: c.rel.clone(),
            kind: c.kind,
            expected_home: None,
            expected_repo: c.repo.as_ref().map(|e| e.fingerprint.clone()),
            action: FileAction::Delete,
            allow_secrets: false,
        };
        execute(&repo, &home, &cfg, &[plan]).unwrap();
        assert!(!repo.join(".zshrc").exists());
        assert!(!home.join(".zshrc").exists());
    }
}
