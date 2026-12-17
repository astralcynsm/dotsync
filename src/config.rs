use crate::paths::normalize_rel;
use anyhow::{Context, Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Deserialize;
use std::fs;
use std::path::Path;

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
    pub max_file_size: u64,
}

impl Config {
    pub fn load(repo: &Path) -> Result<Self> {
        let path = repo.join(CONFIG_FILE);
        let text = fs::read_to_string(&path).with_context(|| {
            format!(
                "无法读取 {}（请在仓库根创建此配置，例如 roots = [\".zshrc\", \".config/nvim\"]）",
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
            max_file_size,
        })
    }

    pub fn is_excluded(&self, rel: &str) -> bool {
        self.exclude.is_match(rel)
    }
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
}
