use anyhow::{Context, Result, bail};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// 校验并规范化一个相对路径（相对于 `$HOME` / 仓库根）。
///
/// 只允许普通组件：不允许绝对路径、`..`、`.`、空路径，也不允许 `.git` 组件。
/// 返回用 `/` 连接的规范化字符串。
pub fn normalize_rel(input: &str) -> Result<String> {
    if input.is_empty() {
        bail!("路径不能为空");
    }
    let path = Path::new(input);
    if path.is_absolute() {
        bail!("路径必须是相对路径: {input}");
    }
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => {
                let part = part
                    .to_str()
                    .with_context(|| format!("路径不是有效 UTF-8: {input}"))?;
                if part.is_empty() {
                    bail!("路径包含空组件: {input}");
                }
                if part == ".git" {
                    bail!("路径不能包含 .git 组件: {input}");
                }
                parts.push(part.to_string());
            }
            Component::CurDir => bail!("路径不能包含 '.': {input}"),
            Component::ParentDir => bail!("路径不能包含 '..': {input}"),
            Component::RootDir | Component::Prefix(_) => {
                bail!("路径必须是相对路径: {input}")
            }
        }
    }
    if parts.is_empty() {
        bail!("路径不能为空: {input}");
    }
    Ok(parts.join("/"))
}

/// 把已校验的相对路径组件拆出来。
pub fn rel_components(rel: &str) -> Result<Vec<String>> {
    let normalized = normalize_rel(rel)?;
    Ok(normalized.split('/').map(str::to_string).collect())
}

/// 保证从 `base` 到 `rel` 的父目录都不是符号链接（不跟随、不逃逸）。
/// 不存在的父目录视为安全（之后由写入方逐级创建）。
pub fn ensure_safe_parents(base: &Path, rel: &str) -> Result<()> {
    let comps = rel_components(rel)?;
    let mut cur = base.to_path_buf();
    for comp in comps.iter().take(comps.len().saturating_sub(1)) {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(md) => {
                if md.file_type().is_symlink() {
                    bail!("父目录是符号链接，拒绝穿越: {}", cur.display());
                }
                if !md.file_type().is_dir() {
                    bail!("父路径不是目录: {}", cur.display());
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("无法检查 {}", cur.display())),
        }
    }
    Ok(())
}

/// 把相对路径安全地拼到 `base` 下。最后一级允许是符号链接（读/删它本身，不跟随）。
pub fn safe_join(base: &Path, rel: &str) -> Result<PathBuf> {
    let normalized = normalize_rel(rel)?;
    ensure_safe_parents(base, &normalized)?;
    Ok(base.join(normalized))
}

/// 逐级创建 `base/rel` 的父目录；遇到已存在的符号链接或非目录立即拒绝。
pub fn create_safe_parents(base: &Path, rel: &str) -> Result<()> {
    let comps = rel_components(rel)?;
    let mut cur = base.to_path_buf();
    for comp in comps.iter().take(comps.len().saturating_sub(1)) {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(md) => {
                if md.file_type().is_symlink() {
                    bail!("父目录是符号链接，拒绝穿越: {}", cur.display());
                }
                if !md.file_type().is_dir() {
                    bail!("父路径不是目录: {}", cur.display());
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                fs::create_dir(&cur).with_context(|| format!("无法创建目录 {}", cur.display()))?;
            }
            Err(e) => return Err(e).with_context(|| format!("无法检查 {}", cur.display())),
        }
    }
    Ok(())
}

/// 不改动文件系统、按词法消除 `.` 和 `..` 的路径规范化（用于判断链接目标是否逃逸）。
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 判断一个符号链接目标（相对 home 的链接按链接所在目录解析）是否指向 `home` 之外。
/// 只做词法判断，不访问文件系统。
pub fn symlink_escapes_home(home: &Path, rel: &str, target: &Path) -> bool {
    let resolved = if target.is_absolute() {
        target.to_path_buf()
    } else {
        let parent = Path::new(rel).parent().unwrap_or_else(|| Path::new(""));
        home.join(parent).join(target)
    };
    let resolved = lexical_normalize(&resolved);
    !resolved.starts_with(home)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_paths() {
        assert!(normalize_rel("").is_err());
        assert!(normalize_rel("/etc/passwd").is_err());
        assert!(normalize_rel("../x").is_err());
        assert!(normalize_rel("a/../b").is_err());
        assert!(normalize_rel("./a").is_err());
        assert!(normalize_rel(".git/config").is_err());
        assert!(normalize_rel("a/.git/config").is_err());
        assert_eq!(normalize_rel("a/b/c").unwrap(), "a/b/c");
        assert_eq!(normalize_rel(".zshrc").unwrap(), ".zshrc");
    }

    #[test]
    fn detects_escape_targets() {
        let home = Path::new("/home/u");
        assert!(!symlink_escapes_home(
            home,
            ".config/a/link",
            Path::new("../b")
        ));
        assert!(symlink_escapes_home(
            home,
            ".config/a/link",
            Path::new("../../../../etc/passwd")
        ));
        assert!(symlink_escapes_home(
            home,
            ".config/a/link",
            Path::new("/etc/passwd")
        ));
        assert!(!symlink_escapes_home(
            home,
            ".config/a/link",
            Path::new("/home/u/x")
        ));
    }
}
