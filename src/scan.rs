use crate::config::Config;
use crate::paths::{safe_join, symlink_escapes_home};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Regular,
    Symlink,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    pub kind: EntryKind,
    pub hash: [u8; 32],
    pub len: u64,
    pub executable: bool,
}

#[derive(Clone, Debug)]
pub struct EntryData {
    pub kind: EntryKind,
    /// 普通文件的原始字节；符号链接为空。
    pub content: Vec<u8>,
    /// 符号链接的原始目标（不解析）。
    pub link_target: Option<PathBuf>,
    pub executable: bool,
    pub fingerprint: Fingerprint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

impl ChangeKind {
    pub fn short(self) -> &'static str {
        match self {
            ChangeKind::Added => "A",
            ChangeKind::Modified => "M",
            ChangeKind::Deleted => "D",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub rel: String,
    pub kind: ChangeKind,
    pub home: Option<EntryData>,
    pub repo: Option<EntryData>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ScanResult {
    pub home: PathBuf,
    pub repo: PathBuf,
    pub candidates: Vec<Candidate>,
    /// 扫描过程中跳过或无法读取的条目说明。
    pub skipped: Vec<String>,
}

fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn hash_entry(
    kind: EntryKind,
    content: &[u8],
    link_target: Option<&Path>,
    executable: bool,
) -> Fingerprint {
    match kind {
        EntryKind::Regular => Fingerprint {
            kind,
            hash: hash_bytes(content),
            len: content.len() as u64,
            executable,
        },
        EntryKind::Symlink => {
            let target = link_target.map(|p| p.as_os_str().as_bytes()).unwrap_or(&[]);
            Fingerprint {
                kind,
                hash: hash_bytes(target),
                len: target.len() as u64,
                executable: false,
            }
        }
    }
}

/// 读取单个路径（不跟随最后一级符号链接），限制最大大小。
pub fn read_entry(base: &Path, rel: &str, max_file_size: u64) -> Result<EntryData> {
    let path = safe_join(base, rel)?;
    let md = fs::symlink_metadata(&path).with_context(|| format!("无法读取 {}", path.display()))?;
    let ft = md.file_type();
    if ft.is_symlink() {
        let target =
            fs::read_link(&path).with_context(|| format!("无法读取符号链接 {}", path.display()))?;
        let target_bytes = target.as_os_str().as_bytes();
        let fp = Fingerprint {
            kind: EntryKind::Symlink,
            hash: hash_bytes(target_bytes),
            len: target_bytes.len() as u64,
            executable: false,
        };
        Ok(EntryData {
            kind: EntryKind::Symlink,
            content: Vec::new(),
            link_target: Some(target),
            executable: false,
            fingerprint: fp,
        })
    } else if ft.is_file() {
        if md.len() > max_file_size {
            bail!("文件超过大小上限（{} 字节）: {rel}", max_file_size);
        }
        let content = fs::read(&path).with_context(|| format!("无法读取 {}", path.display()))?;
        if content.len() as u64 > max_file_size {
            bail!("文件超过大小上限（{} 字节）: {rel}", max_file_size);
        }
        let executable = md.permissions().mode() & 0o111 != 0;
        let fp = hash_entry(EntryKind::Regular, &content, None, executable);
        Ok(EntryData {
            kind: EntryKind::Regular,
            content,
            link_target: None,
            executable,
            fingerprint: fp,
        })
    } else {
        bail!("不是普通文件或符号链接: {rel}")
    }
}

struct SideEntries {
    entries: BTreeMap<String, EntryData>,
    skipped: Vec<String>,
}

fn collect_side(base: &Path, config: &Config, side: &str) -> Result<SideEntries> {
    let mut out = SideEntries {
        entries: BTreeMap::new(),
        skipped: Vec::new(),
    };

    for root in &config.roots {
        let path = safe_join(base, root).with_context(|| format!("root 路径不安全: {root}"))?;
        let md = match fs::symlink_metadata(&path) {
            Ok(md) => md,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("无法访问 {}", path.display())),
        };

        if md.file_type().is_dir() {
            let walker = WalkDir::new(&path)
                .follow_links(false)
                .sort_by_file_name()
                .into_iter()
                .filter_entry(|entry| {
                    if entry.depth() == 0 {
                        return true;
                    }
                    let name = entry.file_name();
                    if name == ".git" {
                        return false;
                    }
                    let Ok(stripped) = entry.path().strip_prefix(base) else {
                        return true;
                    };
                    let Some(rel) = stripped.to_str() else {
                        return true;
                    };
                    let rel = rel.replace('\\', "/");
                    !config.is_excluded(&rel)
                });
            for item in walker {
                let entry = match item {
                    Ok(e) => e,
                    Err(e) => {
                        out.skipped.push(format!("[{side}] 遍历时出错: {e}"));
                        continue;
                    }
                };
                if entry.depth() == 0 {
                    continue;
                }
                let ft = entry.file_type();
                if ft.is_dir() {
                    continue;
                }
                let Ok(stripped) = entry.path().strip_prefix(base) else {
                    continue;
                };
                let Some(rel_os) = stripped.to_str() else {
                    out.skipped.push(format!("[{side}] 跳过非 UTF-8 路径"));
                    continue;
                };
                let rel = rel_os.replace('\\', "/");
                if config.is_excluded(&rel) {
                    continue;
                }
                match read_entry(base, &rel, config.max_file_size) {
                    Ok(data) => {
                        out.entries.insert(rel, data);
                    }
                    Err(e) => out.skipped.push(format!("[{side}] 跳过 {rel}: {e}")),
                }
            }
        } else {
            if config.is_excluded(root) {
                continue;
            }
            match read_entry(base, root, config.max_file_size) {
                Ok(data) => {
                    out.entries.insert(root.clone(), data);
                }
                Err(e) => out.skipped.push(format!("[{side}] 跳过 {root}: {e}")),
            }
        }
    }

    // 重叠 root 可能导致重复；BTreeMap 已去重。扫描完后再统一检查排除。
    out.entries.retain(|rel, _| !config.is_excluded(rel));
    Ok(out)
}

pub fn scan(home: &Path, repo: &Path, config: &Config) -> Result<ScanResult> {
    let home =
        fs::canonicalize(home).with_context(|| format!("无法解析 home 路径 {}", home.display()))?;
    let repo =
        fs::canonicalize(repo).with_context(|| format!("无法解析仓库路径 {}", repo.display()))?;
    let home_side = collect_side(&home, config, "home")?;
    let repo_side = collect_side(&repo, config, "repo")?;

    let mut keys: Vec<&String> = home_side
        .entries
        .keys()
        .chain(repo_side.entries.keys())
        .collect();
    keys.sort();
    keys.dedup();

    let mut candidates = Vec::new();
    for rel in keys {
        let h = home_side.entries.get(rel).cloned();
        let r = repo_side.entries.get(rel).cloned();
        let kind = match (&h, &r) {
            (Some(h), Some(r)) => {
                if h.fingerprint == r.fingerprint {
                    continue;
                }
                ChangeKind::Modified
            }
            (Some(_), None) => ChangeKind::Added,
            (None, Some(_)) => ChangeKind::Deleted,
            (None, None) => continue,
        };
        let mut warnings = Vec::new();
        for side in [&h, &r].into_iter().flatten() {
            if let Some(target) = &side.link_target
                && symlink_escapes_home(&home, rel, target)
            {
                warnings.push(format!(
                    "符号链接指向 home 之外: {} -> {}",
                    rel,
                    target.display()
                ));
            }
        }
        candidates.push(Candidate {
            rel: rel.clone(),
            kind,
            home: h,
            repo: r,
            warnings,
        });
    }

    let mut skipped = home_side.skipped;
    skipped.extend(repo_side.skipped);
    skipped.sort();
    skipped.dedup();

    Ok(ScanResult {
        home,
        repo,
        candidates,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf, Config) {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let cfg = Config::parse("roots = [\".zshrc\", \".config/nvim\"]\nexclude = [\"**/*.log\"]")
            .unwrap();
        (tmp, home, repo, cfg)
    }

    #[test]
    fn classifies_add_modify_delete_and_ignores_equal() {
        let (_tmp, home, repo, cfg) = setup();
        fs::write(home.join(".zshrc"), "same\n").unwrap();
        fs::write(repo.join(".zshrc"), "same\n").unwrap();
        fs::create_dir_all(home.join(".config/nvim")).unwrap();
        fs::create_dir_all(repo.join(".config/nvim")).unwrap();
        fs::write(home.join(".config/nvim/new.lua"), "new\n").unwrap();
        fs::write(home.join(".config/nvim/init.lua"), "home\n").unwrap();
        fs::write(repo.join(".config/nvim/init.lua"), "repo\n").unwrap();
        fs::write(repo.join(".config/nvim/gone.lua"), "old\n").unwrap();
        fs::write(home.join(".config/nvim/debug.log"), "ignored\n").unwrap();

        let res = scan(&home, &repo, &cfg).unwrap();
        let map: BTreeMap<_, _> = res
            .candidates
            .iter()
            .map(|c| (c.rel.as_str(), c.kind))
            .collect();
        assert_eq!(map.get(".config/nvim/new.lua"), Some(&ChangeKind::Added));
        assert_eq!(
            map.get(".config/nvim/init.lua"),
            Some(&ChangeKind::Modified)
        );
        assert_eq!(map.get(".config/nvim/gone.lua"), Some(&ChangeKind::Deleted));
        assert!(!map.contains_key(".zshrc"));
        assert!(!map.contains_key(".config/nvim/debug.log"));
    }

    #[test]
    fn detects_mode_symlink_and_size_limits() {
        use std::os::unix::fs::symlink;
        let (_tmp, home, repo, mut cfg) = setup();
        fs::write(home.join(".zshrc"), "x\n").unwrap();
        let mut perm = fs::metadata(home.join(".zshrc")).unwrap().permissions();
        perm.set_mode(0o755);
        fs::set_permissions(home.join(".zshrc"), perm).unwrap();
        fs::write(repo.join(".zshrc"), "x\n").unwrap();

        fs::create_dir_all(home.join(".config/nvim")).unwrap();
        fs::create_dir_all(repo.join(".config/nvim")).unwrap();
        symlink("target-a", home.join(".config/nvim/link")).unwrap();
        symlink("target-b", repo.join(".config/nvim/link")).unwrap();
        fs::write(repo.join(".config/nvim/huge.json"), "x".repeat(2048)).unwrap();
        cfg.max_file_size = 1024;

        let res = scan(&home, &repo, &cfg).unwrap();
        let map: BTreeMap<_, _> = res
            .candidates
            .iter()
            .map(|c| (c.rel.as_str(), c.kind))
            .collect();
        assert_eq!(map.get(".zshrc"), Some(&ChangeKind::Modified));
        assert_eq!(map.get(".config/nvim/link"), Some(&ChangeKind::Modified));
        assert!(!map.contains_key(".config/nvim/huge.json"));
        assert!(res.skipped.iter().any(|s| s.contains("huge.json")));
    }

    #[test]
    fn warns_about_symlink_escaping_home() {
        use std::os::unix::fs::symlink;
        let (_tmp, home, repo, cfg) = setup();
        fs::create_dir_all(home.join(".config/nvim")).unwrap();
        fs::create_dir_all(repo.join(".config/nvim")).unwrap();
        symlink("/etc/passwd", home.join(".config/nvim/bad")).unwrap();
        let res = scan(&home, &repo, &cfg).unwrap();
        let c = res
            .candidates
            .iter()
            .find(|c| c.rel == ".config/nvim/bad")
            .unwrap();
        assert!(c.warnings.iter().any(|w| w.contains("home 之外")));
    }

    #[test]
    fn rejects_root_through_symlinked_parent() {
        use std::os::unix::fs::symlink;
        let (tmp, home, repo, cfg) = setup();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("init.lua"), "x").unwrap();
        symlink(&outside, home.join(".config")).unwrap();
        let err = scan(&home, &repo, &cfg).unwrap_err();
        assert!(format!("{err:#}").contains("符号链接"));
    }
}
