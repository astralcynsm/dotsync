use crate::paths::normalize_rel;
use anyhow::{Context, Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Deserialize;
use std::fs;
use std::io::Write;
use std::path::Path;
use tempfile::NamedTempFile;

pub const CONFIG_FILE: &str = ".dotsync.toml";
const DEFAULT_MAX_FILE_SIZE_KB: u64 = 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    roots: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default = "default_max_file_size_kb")]
    max_file_size_kb: u64,
}

fn default_max_file_size_kb() -> u64 {
    DEFAULT_MAX_FILE_SIZE_KB
}

#[derive(Debug, Clone)]
pub struct Config {
    /// 已规范化的 home 相对路径，保持配置中的顺序、去重。
    pub roots: Vec<String>,
    pub exclude: GlobSet,
    /// 原始 exclude 模式，写回配置时保留。
    pub exclude_patterns: Vec<String>,
    pub max_file_size: u64,
    pub max_file_size_kb: u64,
}

impl Config {
    pub fn load(repo: &Path) -> Result<Self> {
        let path = repo.join(CONFIG_FILE);
        let text = fs::read_to_string(&path).with_context(|| {
            format!(
                "无法读取 {}（可运行 `dotsync config` 交互创建，或手写 roots = [\".zshrc\", \".config/nvim\"]）",
                path.display()
            )
        })?;
        Self::parse(&text).with_context(|| format!("解析 {} 失败", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawConfig = toml::from_str(text).context("配置不是合法的 TOML")?;
        if raw.roots.is_empty() {
            bail!("roots 不能为空；请显式列出要同步的 home 相对路径");
        }
        if raw.max_file_size_kb == 0 {
            bail!("max_file_size_kb 必须大于 0");
        }
        let max_file_size = raw
            .max_file_size_kb
            .checked_mul(1024)
            .context("max_file_size_kb 过大")?;

        let mut roots = Vec::new();
        for root in &raw.roots {
            let normalized = normalize_rel(root).with_context(|| format!("无效的 root: {root}"))?;
            if normalized == CONFIG_FILE {
                bail!("{CONFIG_FILE} 不能作为同步 root");
            }
            if !roots.contains(&normalized) {
                roots.push(normalized);
            }
        }

        let mut builder = GlobSetBuilder::new();
        for pattern in &raw.exclude {
            let glob =
                Glob::new(pattern).with_context(|| format!("无效的 exclude glob: {pattern}"))?;
            builder.add(glob);
        }
        let exclude = builder.build().context("构建 exclude globset 失败")?;

        Ok(Self {
            roots,
            exclude,
            exclude_patterns: raw.exclude,
            max_file_size,
            max_file_size_kb: raw.max_file_size_kb,
        })
    }

    pub fn is_excluded(&self, rel: &str) -> bool {
        self.exclude.is_match(rel)
    }

    /// 用交互选择的 roots 重写仓库根的 `.dotsync.toml`；沿用 `template` 的
    /// exclude / max_file_size_kb（新建配置时使用默认值）。
    ///
    /// 返回重新解析后的配置。
    pub fn save_roots(repo: &Path, roots: &[String], template: Option<&Config>) -> Result<Self> {
        if roots.is_empty() {
            bail!("至少选择一个要同步的文件或目录");
        }
        let mut normalized_roots = Vec::new();
        for root in roots {
            let normalized = normalize_rel(root).with_context(|| format!("无效的 root: {root}"))?;
            if normalized == CONFIG_FILE {
                bail!("{CONFIG_FILE} 不能作为同步 root");
            }
            if !normalized_roots.contains(&normalized) {
                normalized_roots.push(normalized);
            }
        }
        let exclude_patterns = template
            .map(|c| c.exclude_patterns.clone())
            .unwrap_or_default();
        let max_kb = template
            .map(|c| c.max_file_size_kb)
            .unwrap_or(DEFAULT_MAX_FILE_SIZE_KB);

        let mut out = String::from(
            "# dotsync 配置（由 dotsync 交互选择生成；可手改，也可再运行 `dotsync config`）\n\n",
        );
        out.push_str("roots = [\n");
        for root in &normalized_roots {
            out.push_str("  ");
            out.push_str(&quote_toml_string(root));
            out.push_str(",\n");
        }
        out.push_str("]\n");
        if !exclude_patterns.is_empty() {
            out.push_str("\nexclude = [\n");
            for pattern in &exclude_patterns {
                out.push_str("  ");
                out.push_str(&quote_toml_string(pattern));
                out.push_str(",\n");
            }
            out.push_str("]\n");
        }
        out.push_str(&format!("\nmax_file_size_kb = {max_kb}\n"));

        let config_path = repo.join(CONFIG_FILE);
        let mut tmp = NamedTempFile::new_in(repo)
            .with_context(|| format!("无法在 {} 创建临时文件", repo.display()))?;
        tmp.write_all(out.as_bytes())
            .with_context(|| format!("无法写入 {}", config_path.display()))?;
        tmp.flush().context("刷新临时配置文件失败")?;
        tmp.persist(&config_path)
            .map_err(|e| e.error)
            .with_context(|| format!("无法写入 {}", config_path.display()))?;

        Self::parse(&out)
    }
}

fn quote_toml_string(value: &str) -> String {
    // TOML 基本字符串与 JSON 字符串的转义规则在这里需要的部分一致。
    serde_json::to_string(value).expect("字符串序列化不会失败")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_validates_roots() {
        let cfg = Config::parse(
            r#"
roots = [".zshrc", ".config/nvim", ".config/nvim"]
exclude = ["**/*.log"]
"#,
        )
        .unwrap();
        assert_eq!(cfg.roots, vec![".zshrc", ".config/nvim"]);
        assert!(cfg.is_excluded("a/b.log"));
        assert_eq!(cfg.max_file_size, 1024 * 1024);
    }

    #[test]
    fn rejects_bad_configs() {
        assert!(Config::parse("roots = []").is_err());
        assert!(Config::parse("roots = [\"../etc\"]").is_err());
        assert!(Config::parse("roots = [\"/etc\"]").is_err());
        assert!(Config::parse("roots = [\".\"]").is_err());
        assert!(Config::parse("roots = [\".git/config\"]").is_err());
        assert!(Config::parse("roots = [\".dotsync.toml\"]").is_err());
        assert!(Config::parse("roots = [\"x\"]\nunknown = 1").is_err());
        assert!(Config::parse("roots = [\"x\"]\nmax_file_size_kb = 0").is_err());
        assert!(Config::parse("roots = [\"x\"]\nexclude = [\"[\"]").is_err());
    }

    #[test]
    fn saves_roots_and_preserves_other_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let cfg = Config::save_roots(
            repo,
            &[
                ".config/nvim".to_string(),
                ".zshrc".to_string(),
                ".config/nvim".to_string(),
            ],
            None,
        )
        .unwrap();
        assert_eq!(cfg.roots, vec![".config/nvim", ".zshrc"]);
        assert_eq!(cfg.exclude_patterns, Vec::<String>::new());
        assert_eq!(cfg.max_file_size, 1024 * 1024);

        let old = Config::parse(
            "roots = [\".zshrc\"]\nexclude = [\"**/*.bak\"]\nmax_file_size_kb = 256\n",
        )
        .unwrap();
        let cfg = Config::save_roots(repo, &[".config/foot".to_string()], Some(&old)).unwrap();
        assert_eq!(cfg.roots, vec![".config/foot"]);
        assert_eq!(cfg.exclude_patterns, vec!["**/*.bak"]);
        assert_eq!(cfg.max_file_size, 256 * 1024);
        assert!(cfg.is_excluded("a/b.bak"));
        let text = fs::read_to_string(repo.join(CONFIG_FILE)).unwrap();
        let reparsed = Config::parse(&text).unwrap();
        assert_eq!(reparsed.roots, vec![".config/foot"]);
        assert_eq!(reparsed.max_file_size_kb, 256);

        assert!(Config::save_roots(repo, &[], None).is_err());
        assert!(Config::save_roots(repo, &["../evil".to_string()], None).is_err());
    }
}
