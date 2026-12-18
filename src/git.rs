use anyhow::{Context, Result, bail};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn git_cmd(repo: &Path, args: &[&OsStr]) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo);
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd
}

fn git_output(repo: &Path, args: &[&OsStr]) -> Result<Output> {
    git_cmd(repo, args)
        .output()
        .context("无法执行 git，请确认它在 PATH 中")
}

fn git_text(repo: &Path, args: &[&str]) -> Result<Output> {
    let args: Vec<&OsStr> = args.iter().map(|s| OsStr::new(*s)).collect();
    git_output(repo, &args)
}

pub fn discover_repo(cwd: &Path) -> Result<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("无法执行 git，请确认它在 PATH 中")?;
    if !out.status.success() {
        bail!(
            "当前目录不是 git 仓库: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let text = String::from_utf8(out.stdout).context("git 输出了非 UTF-8 的仓库路径")?;
    let path = PathBuf::from(text.trim());
    std::fs::canonicalize(&path).with_context(|| format!("无法解析仓库路径 {}", path.display()))
}

/// 仓库自己的 hooks 目录（`<git-common-dir>/hooks`），不受 core.hooksPath 影响。
pub fn hooks_dir(repo: &Path) -> Result<PathBuf> {
    let out = git_text(repo, &["rev-parse", "--git-common-dir"])?;
    if !out.status.success() {
        bail!(
            "无法定位 git 公共目录: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let raw = String::from_utf8(out.stdout).context("git 输出了非 UTF-8 的 git 目录路径")?;
    let p = PathBuf::from(raw.trim());
    let p = if p.is_absolute() { p } else { repo.join(p) };
    Ok(p.join("hooks"))
}

/// 读取 git 配置项（含 local / global / system）；不存在时返回 None。
pub fn config_get(repo: &Path, key: &str) -> Result<Option<String>> {
    let out = git_text(repo, &["config", "--get", key])?;
    match out.status.code() {
        Some(0) => {
            let mut value = String::from_utf8(out.stdout).context("git 配置输出不是有效 UTF-8")?;
            while value.ends_with(['\n', '\r']) {
                value.pop();
            }
            Ok(Some(value))
        }
        Some(1) => Ok(None),
        _ => bail!(
            "git config --get {key} 失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

pub fn has_head(repo: &Path) -> Result<bool> {
    let out = git_text(repo, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
    Ok(out.status.success())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadKind {
    Regular { executable: bool },
    Symlink,
}

#[derive(Debug, Clone)]
pub struct HeadEntry {
    pub content: Vec<u8>,
    pub kind: HeadKind,
}

/// 读取 HEAD 中某个仓库相对路径的 blob。路径不存在（或仓库还没有提交）时返回 None。
pub fn head_entry(repo: &Path, rel: &str) -> Result<Option<HeadEntry>> {
    if !has_head(repo)? {
        return Ok(None);
    }
    let out = git_output(
        repo,
        &[
            OsStr::new("ls-tree"),
            OsStr::new("-z"),
            OsStr::new("HEAD"),
            OsStr::new("--"),
            OsStr::new(rel),
        ],
    )?;
    if !out.status.success() {
        bail!(
            "git ls-tree 失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let record = out
        .stdout
        .split(|b| *b == 0)
        .find(|chunk| !chunk.is_empty());
    let Some(record) = record else {
        return Ok(None);
    };
    let Some(tab) = record.iter().position(|b| *b == b'\t') else {
        bail!("无法解析 git ls-tree 输出");
    };
    let meta = std::str::from_utf8(&record[..tab]).context("git ls-tree 元数据不是 UTF-8")?;
    let mut fields = meta.split_whitespace();
    let mode = fields.next().unwrap_or("");
    let obj_type = fields.next().unwrap_or("");
    let sha = fields.next().unwrap_or("");
    if obj_type != "blob" {
        return Ok(None);
    }
    let kind = match mode {
        "100644" => HeadKind::Regular { executable: false },
        "100755" => HeadKind::Regular { executable: true },
        "120000" => HeadKind::Symlink,
        _ => return Ok(None),
    };
    let content = cat_file_blob(repo, sha)?;
    Ok(Some(HeadEntry { content, kind }))
}

fn cat_file_blob(repo: &Path, sha: &str) -> Result<Vec<u8>> {
    let out = git_text(repo, &["cat-file", "blob", sha])?;
    if !out.status.success() {
        bail!(
            "git cat-file blob 失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// 暂存区里路径的列表（包括删除）。
pub fn staged_paths(repo: &Path) -> Result<Vec<String>> {
    let out = git_text(
        repo,
        &[
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--no-renames",
            "--diff-filter=ACMRD",
        ],
    )?;
    if !out.status.success() {
        bail!(
            "git diff --cached 失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut paths = Vec::new();
    for chunk in out.stdout.split(|b| *b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let s = String::from_utf8(chunk.to_vec()).context("暂存区包含非 UTF-8 路径")?;
        paths.push(s);
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

#[derive(Debug, Clone)]
pub enum StagedKind {
    Regular,
    Symlink,
}

#[derive(Debug, Clone)]
pub struct StagedFile {
    pub content: Vec<u8>,
    pub kind: StagedKind,
}

/// 从暂存区（不是工作区）读取文件内容。路径不在暂存区时返回 None。
pub fn staged_file(repo: &Path, rel: &str) -> Result<Option<StagedFile>> {
    let out = git_output(
        repo,
        &[
            OsStr::new("ls-files"),
            OsStr::new("--stage"),
            OsStr::new("-z"),
            OsStr::new("--"),
            OsStr::new(rel),
        ],
    )?;
    if !out.status.success() {
        bail!(
            "git ls-files 失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let record = out.stdout.split(|b| *b == 0).find(|c| !c.is_empty());
    let Some(record) = record else {
        return Ok(None);
    };
    let Some(tab) = record.iter().position(|b| *b == b'\t') else {
        bail!("无法解析 git ls-files 输出");
    };
    let meta = std::str::from_utf8(&record[..tab]).context("git ls-files 元数据不是 UTF-8")?;
    let mut fields = meta.split_whitespace();
    let mode = fields.next().unwrap_or("");
    let sha = fields.next().unwrap_or("");
    let stage = fields.next().unwrap_or("0");
    if stage != "0" {
        bail!("暂存区存在未解决的冲突（stage {stage}）: {rel}");
    }
    let kind = match mode {
        "100644" | "100755" => StagedKind::Regular,
        "120000" => StagedKind::Symlink,
        other => bail!("不支持的 Git 文件模式 {other}: {rel}"),
    };
    let content = cat_file_blob(repo, sha)?;
    Ok(Some(StagedFile { content, kind }))
}

/// 仅暂存指定路径（含删除）。不碰其他已暂存/未暂存内容。
///
/// 删除仓库里未被 git 跟踪的文件时不需要（也无法）暂存，直接跳过。
pub fn stage_paths(repo: &Path, rels: &[String]) -> Result<()> {
    if rels.is_empty() {
        return Ok(());
    }
    let mut effective: Vec<String> = Vec::new();
    for rel in rels {
        let path = repo.join(rel);
        if std::fs::symlink_metadata(&path).is_ok() {
            effective.push(rel.clone());
            continue;
        }
        let out = git_output(
            repo,
            &[
                OsStr::new("ls-files"),
                OsStr::new("-z"),
                OsStr::new("--"),
                OsStr::new(rel.as_str()),
            ],
        )?;
        if out.status.success() && !out.stdout.is_empty() {
            effective.push(rel.clone());
        }
    }
    for chunk in effective.chunks(256) {
        let mut args: Vec<&OsStr> = vec![OsStr::new("add"), OsStr::new("-A"), OsStr::new("--")];
        args.extend(chunk.iter().map(|s| OsStr::new(s.as_str())));
        let out = git_output(repo, &args)?;
        if !out.status.success() {
            bail!(
                "git add 失败: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }
    Ok(())
}

fn git_global_output(args: &[&str]) -> Result<Output> {
    Command::new("git")
        .args(args)
        .output()
        .context("无法执行 git --global，请确认它在 PATH 中")
}

/// 读取 git 全局配置。键不存在时返回 Ok(None)。
pub fn global_config_get(key: &str) -> Result<Option<String>> {
    let out = git_global_output(&["config", "--global", "--get", key])?;
    match out.status.code() {
        Some(0) => {
            let mut value =
                String::from_utf8(out.stdout).context("git 全局配置输出不是有效 UTF-8")?;
            while value.ends_with(['\n', '\r']) {
                value.pop();
            }
            Ok(Some(value))
        }
        Some(1) => Ok(None),
        _ => bail!(
            "git config --global --get {key} 失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// 写入 git 全局配置（例如 core.hooksPath）。
pub fn global_config_set(key: &str, value: &OsStr) -> Result<()> {
    let mut args: Vec<&OsStr> = vec![
        OsStr::new("config"),
        OsStr::new("--global"),
        OsStr::new(key),
    ];
    args.push(value);
    let out = git_output_raw(&args)?;
    if !out.status.success() {
        bail!(
            "git config --global {key} 失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn git_output_raw(args: &[&OsStr]) -> Result<Output> {
    Command::new("git")
        .args(args)
        .output()
        .context("无法执行 git，请确认它在 PATH 中")
}
