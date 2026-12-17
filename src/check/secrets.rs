use regex::Regex;
use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretFinding {
    /// 0 表示按文件名命中的整文件规则。
    pub line: usize,
    pub start: usize,
    pub end: usize,
    pub rule: &'static str,
    pub description: &'static str,
}

struct RegexRule {
    id: &'static str,
    description: &'static str,
    regex: Regex,
    capture_group: usize,
    require_high_entropy: bool,
}

fn regex_rules() -> &'static Vec<RegexRule> {
    static RULES: OnceLock<Vec<RegexRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let mut rules = Vec::new();
        let mut add = |id: &'static str, description: &'static str, pattern: &str, group: usize| {
            let regex = Regex::new(pattern).expect("内置密钥正则必须有效");
            rules.push(RegexRule {
                id,
                description,
                regex,
                capture_group: group,
                require_high_entropy: false,
            });
        };
        add(
            "private-key",
            "私钥文件头",
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
            0,
        );
        add(
            "github-fine-grained-token",
            "GitHub fine-grained token",
            r"github_pat_[A-Za-z0-9_]{20,}",
            0,
        );
        add(
            "github-token",
            "GitHub token",
            r"gh[pousr]_[A-Za-z0-9]{20,}",
            0,
        );
        add(
            "gitlab-token",
            "GitLab token",
            r"glpat-[A-Za-z0-9_-]{20,}",
            0,
        );
        add("aws-access-key", "AWS access key", r"(?:AKIA|ASIA)[0-9A-Z]{16}", 0);
        add(
            "slack-token",
            "Slack token",
            r"xox[baprs]-[A-Za-z0-9-]{10,}",
            0,
        );
        add(
            "stripe-key",
            "Stripe key",
            r"(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}",
            0,
        );
        add(
            "anthropic-key",
            "Anthropic API key",
            r"sk-ant-[A-Za-z0-9_-]{20,}",
            0,
        );
        add(
            "openai-key",
            "OpenAI API key",
            r"sk-(?:proj-)?[A-Za-z0-9_-]{32,}",
            0,
        );
        add(
            "url-credentials",
            "URL 中内嵌的密码",
            r"https?://[^/\s:@]+:([^/\s@]+)@",
            1,
        );

        let mut rule = RegexRule {
            id: "generic-secret-assignment",
            description: "疑似密钥/令牌赋值",
            regex: Regex::new(
                r#"(?i)(?:token|secret|password|passwd|api[_-]?key|access[_-]?key|auth[_-]?token)\s*[:=]\s*['"]?([A-Za-z0-9_\-./+=]{20,})['"]?"#,
            )
            .expect("内置密钥正则必须有效"),
            capture_group: 1,
            require_high_entropy: true,
        };
        rule.require_high_entropy = true;
        rules.push(rule);
        rules
    })
}

fn is_placeholder_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".example")
        || lower.contains(".example.")
        || lower.ends_with(".sample")
        || lower.contains(".sample.")
        || lower.ends_with(".template")
        || lower.contains(".template.")
}

fn filename_rules(rel: &str) -> Vec<(&'static str, &'static str)> {
    let name = Path::new(rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(rel);
    if is_placeholder_name(name) {
        return Vec::new();
    }
    let lower = name.to_ascii_lowercase();
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let mut out = Vec::new();

    if lower == ".git-credentials"
        || (lower.starts_with(".git-credentials.") && !is_placeholder_name(&lower))
    {
        out.push(("filename-git-credentials", "Git credentials 文件"));
    }
    if lower == ".env" || (lower.starts_with(".env.") && !is_placeholder_name(&lower)) {
        out.push(("filename-env", ".env 文件"));
    }
    if lower == ".netrc" || lower == ".pypirc" {
        out.push(("filename-credentials", "凭据配置文件"));
    }
    if lower.starts_with("id_") && !lower.ends_with(".pub") && !lower.ends_with(".example") {
        out.push(("filename-private-key", "私钥文件名"));
    }
    if lower.contains("credential") {
        out.push(("filename-credentials", "凭据文件名"));
    }
    if matches!(
        ext.as_str(),
        "pem" | "key" | "p12" | "pfx" | "jks" | "keystore" | "kdbx"
    ) {
        out.push(("filename-key-material", "密钥/证书文件"));
    }
    out
}

pub fn filename_findings(rel: &str) -> Vec<SecretFinding> {
    filename_rules(rel)
        .into_iter()
        .map(|(rule, description)| SecretFinding {
            line: 0,
            start: 0,
            end: 0,
            rule,
            description,
        })
        .collect()
}

fn shannon_entropy(s: &str) -> f64 {
    if s.is_empty() {
        return 0.0;
    }
    let mut counts = [0u32; 256];
    for b in s.bytes() {
        counts[b as usize] += 1;
    }
    let len = s.len() as f64;
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / len;
            -p * p.log2()
        })
        .sum()
}

/// 扫描文件名与内容中的疑似密钥。`line` 从 1 开始；整文件规则为 0。
pub fn scan_secrets(rel: &str, content: &[u8]) -> Vec<SecretFinding> {
    let mut findings = filename_findings(rel);
    let Ok(text) = std::str::from_utf8(content) else {
        return findings;
    };
    let mut seen: HashSet<(usize, usize, usize)> =
        findings.iter().map(|f| (f.line, f.start, f.end)).collect();

    for (line_idx, line) in text.split_inclusive('\n').enumerate() {
        let line_no = line_idx + 1;
        let line = line.trim_end_matches('\n');
        for rule in regex_rules() {
            if rule.require_high_entropy {
                for caps in rule.regex.captures_iter(line) {
                    let Some(m) = caps.get(rule.capture_group) else {
                        continue;
                    };
                    if m.as_str().len() < 20 || shannon_entropy(m.as_str()) < 4.2 {
                        continue;
                    }
                    let key = (line_no, m.start(), m.end());
                    if seen.insert(key) {
                        findings.push(SecretFinding {
                            line: line_no,
                            start: m.start(),
                            end: m.end(),
                            rule: rule.id,
                            description: rule.description,
                        });
                    }
                }
            } else {
                for caps in rule.regex.captures_iter(line) {
                    let Some(m) = caps.get(rule.capture_group) else {
                        continue;
                    };
                    if m.start() == m.end() {
                        continue;
                    }
                    let key = (line_no, m.start(), m.end());
                    if seen.insert(key) {
                        findings.push(SecretFinding {
                            line: line_no,
                            start: m.start(),
                            end: m.end(),
                            rule: rule.id,
                            description: rule.description,
                        });
                    }
                }
            }
        }
    }
    findings.sort_by(|a, b| (a.line, a.start, a.rule).cmp(&(b.line, b.start, b.rule)));
    findings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_known_tokens_and_ignores_plain_text() {
        let text = "token = ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij\nplain = hello world\n";
        let findings = scan_secrets(".zshrc", text.as_bytes());
        assert!(findings.iter().any(|f| f.rule == "github-token"));
        assert!(
            !scan_secrets("notes.txt", b"just some text\n")
                .iter()
                .any(|f| f.line > 0)
        );

        let key = "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n";
        assert!(
            scan_secrets(".ssh/id_ed25519", key.as_bytes())
                .iter()
                .any(|f| f.rule == "private-key")
        );
    }

    #[test]
    fn filename_rules_skip_examples() {
        assert!(
            scan_secrets(".env", b"FOO=bar\n")
                .iter()
                .any(|f| f.rule == "filename-env")
        );
        assert!(filename_findings(".env.example").is_empty());
        assert!(filename_findings("config.example.json").is_empty());
        assert!(
            filename_findings("id_rsa")
                .iter()
                .any(|f| f.rule == "filename-private-key")
        );
        assert!(filename_findings("id_rsa.pub").is_empty());
    }

    #[test]
    fn flags_generic_high_entropy_and_url_password() {
        let line = "api_key = \"aZ9xQ2mN7pL4wR8tY3uV6bC1dE5fG0hJ\"\n";
        assert!(
            scan_secrets("config.toml", line.as_bytes())
                .iter()
                .any(|f| f.rule == "generic-secret-assignment")
        );
        let url = "https://user:hunter2@example.com/path\n";
        let f = scan_secrets(".git-credentials", url.as_bytes());
        assert!(f.iter().any(|x| x.rule == "url-credentials"));
    }
}
