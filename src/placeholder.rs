use crate::check::secrets::SecretFinding;
use crate::scan::{EntryData, EntryKind};
use std::path::Path;

const REPLACEMENT: &str = "REPLACE_ME";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placeholder {
    pub rel: String,
    pub content: Vec<u8>,
    pub executable: bool,
}

/// 由原路径推导占位符路径：`.env` → `.env.example`，`config.json` → `config.example.json`。
pub fn example_rel(rel: &str) -> String {
    let (dir, name) = match rel.rsplit_once('/') {
        Some((dir, name)) => (Some(dir), name),
        None => (None, rel),
    };
    let path = Path::new(name);
    let new_name = match path.extension().and_then(|s| s.to_str()) {
        Some(ext) if !ext.is_empty() => {
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
            format!("{stem}.example.{ext}")
        }
        _ => format!("{name}.example"),
    };
    match dir {
        Some(dir) => format!("{dir}/{new_name}"),
        None => new_name,
    }
}

fn merge_ranges(mut ranges: Vec<(usize, usize)>, len: usize) -> Vec<(usize, usize)> {
    ranges.retain(|(s, e)| *s < *e && *e <= len);
    ranges.sort();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
            continue;
        }
        merged.push((s, e));
    }
    merged
}

fn apply_ranges(line: &str, ranges: Vec<(usize, usize)>) -> String {
    let merged = merge_ranges(ranges, line.len());
    if merged.is_empty() {
        return line.to_string();
    }
    let mut out = String::new();
    let mut pos = 0;
    for (s, e) in merged {
        out.push_str(&line[pos..s]);
        out.push_str(REPLACEMENT);
        pos = e;
    }
    out.push_str(&line[pos..]);
    out
}

fn filename_rule_present(findings: &[SecretFinding], prefix: &str) -> bool {
    findings.iter().any(|f| f.rule.starts_with(prefix))
}

fn is_comment_or_blank(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.starts_with('#') || t.starts_with(';')
}

fn redact_assignment_value(line: &str) -> Option<String> {
    let (body, ending) = match line.strip_suffix("\r\n") {
        Some(b) => (b, "\r\n"),
        None => match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        },
    };
    if is_comment_or_blank(body) {
        return None;
    }
    let idx = body.find('=').or_else(|| {
        // YAML/JSON 风格的 key: value；只处理单冒号且后面有空白的情况
        body.find(": ")
    })?;
    let prefix = &body[..=idx];
    Some(format!("{prefix}{REPLACEMENT}{ending}"))
}

fn redact_netrc_line(line: &str) -> String {
    let (body, ending) = match line.strip_suffix("\r\n") {
        Some(b) => (b, "\r\n"),
        None => match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        },
    };
    if is_comment_or_blank(body) {
        return line.to_string();
    }
    let tokens: Vec<&str> = body.split_whitespace().collect();
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        out.push(tokens[i].to_string());
        if matches!(
            tokens[i].to_ascii_lowercase().as_str(),
            "password" | "login"
        ) && i + 1 < tokens.len()
        {
            out.push(REPLACEMENT.to_string());
            i += 2;
        } else {
            i += 1;
        }
    }
    format!("{}{ending}", out.join(" "))
}

fn redact_json_strings(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(_) => *value = serde_json::Value::String(REPLACEMENT.to_string()),
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_strings(item);
            }
        }
        serde_json::Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                redact_json_strings(v);
            }
        }
        _ => {}
    }
}

/// 根据命中的规则生成一个不含真实密钥的占位符文件内容。
/// 非 UTF-8 / 符号链接返回 None。
pub fn build_placeholder(
    rel: &str,
    data: &EntryData,
    findings: &[SecretFinding],
) -> Option<Placeholder> {
    if data.kind != EntryKind::Regular {
        return None;
    }
    let text = std::str::from_utf8(&data.content).ok()?;
    let name = Path::new(rel).file_name()?.to_str()?;
    let lower_name = name.to_ascii_lowercase();

    // 私钥/密钥材料：不放任何原内容，只留说明。
    if filename_rule_present(findings, "filename-private-key")
        || filename_rule_present(findings, "filename-key-material")
        || findings.iter().any(|f| f.rule == "private-key")
    {
        let content = format!(
            "# Placeholder for {name}\n# Put the real key at its original local path. Never commit the real key.\n"
        );
        return Some(Placeholder {
            rel: example_rel(rel),
            content: content.into_bytes(),
            executable: data.executable,
        });
    }

    // JSON 凭据文件：保留键结构，把所有字符串值替换成占位符。
    if lower_name.ends_with(".json")
        && filename_rule_present(findings, "filename-")
        && let Ok(mut value) = serde_json::from_str::<serde_json::Value>(text)
    {
        redact_json_strings(&mut value);
        if let Ok(mut pretty) = serde_json::to_string_pretty(&value) {
            pretty.push('\n');
            return Some(Placeholder {
                rel: example_rel(rel),
                content: pretty.into_bytes(),
                executable: data.executable,
            });
        }
    }

    let env_like = filename_rule_present(findings, "filename-env");
    let git_creds = filename_rule_present(findings, "filename-git-credentials");
    let cred_like = filename_rule_present(findings, "filename-credentials");
    let netrc_like = lower_name == ".netrc";

    let mut out = String::new();
    for (idx, line) in text.split_inclusive('\n').enumerate() {
        let line_no = idx + 1;
        let ranges: Vec<(usize, usize)> = findings
            .iter()
            .filter(|f| f.line == line_no)
            .map(|f| (f.start, f.end))
            .collect();
        let mut new_line = apply_ranges(line, ranges);

        if netrc_like {
            new_line = redact_netrc_line(&new_line);
        } else if env_like || git_creds || cred_like {
            if let Some(redacted) = redact_assignment_value(&new_line) {
                new_line = redacted;
            } else if git_creds && !is_comment_or_blank(&new_line) {
                // .git-credentials 每行是一条带账号密码的 URL
                let indent_len = new_line.len() - new_line.trim_start().len();
                let indent = &new_line[..indent_len];
                let ending = if new_line.ends_with("\r\n") {
                    "\r\n"
                } else if new_line.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                new_line = format!("{indent}{REPLACEMENT}{ending}");
            }
        }
        out.push_str(&new_line);
    }

    Some(Placeholder {
        rel: example_rel(rel),
        content: out.into_bytes(),
        executable: data.executable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::scan_secrets;
    use crate::scan::read_entry;
    use std::fs;
    use tempfile::tempdir;

    fn make_entry(content: &str, exec: bool) -> EntryData {
        let tmp = tempdir().unwrap();
        let p = tmp.path().join("f");
        fs::write(&p, content).unwrap();
        let mut e = read_entry(tmp.path(), "f", 1 << 20).unwrap();
        e.executable = exec;
        e
    }

    #[test]
    fn derives_example_paths() {
        assert_eq!(example_rel(".env"), ".env.example");
        assert_eq!(example_rel(".git-credentials"), ".git-credentials.example");
        assert_eq!(
            example_rel(".config/foo/config.json"),
            ".config/foo/config.example.json"
        );
        assert_eq!(example_rel("id_rsa"), "id_rsa.example");
    }

    #[test]
    fn redacts_env_and_tokens() {
        let text = "TOKEN=ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij\nHOST=example.com\n";
        let data = make_entry(text, false);
        let findings = scan_secrets(".env", text.as_bytes());
        assert!(!findings.is_empty());
        let ph = build_placeholder(".env", &data, &findings).unwrap();
        let s = String::from_utf8(ph.content.clone()).unwrap();
        assert!(!s.contains("ghp_"));
        assert!(s.contains("TOKEN=REPLACE_ME"));
        assert!(s.contains("HOST=REPLACE_ME"));
        assert!(scan_secrets(&ph.rel, &ph.content).is_empty());
    }

    #[test]
    fn redacts_json_but_keeps_keys() {
        let text = "{\n  \"token\": \"abcdefghijklmnopqrstuvwxyz123456\",\n  \"host\": \"example.com\"\n}\n";
        let data = make_entry(text, false);
        let findings = scan_secrets("credentials.json", text.as_bytes());
        let ph = build_placeholder("credentials.json", &data, &findings).unwrap();
        let s = String::from_utf8(ph.content).unwrap();
        assert!(s.contains("\"token\""));
        assert!(s.contains("REPLACE_ME"));
        assert!(!s.contains("abcdefghijklmnopqrstuvwxyz123456"));
    }

    #[test]
    fn private_key_placeholder_has_no_key_data() {
        let text =
            "-----BEGIN OPENSSH PRIVATE KEY-----\nsecretbody\n-----END OPENSSH PRIVATE KEY-----\n";
        let data = make_entry(text, false);
        let findings = scan_secrets("id_ed25519", text.as_bytes());
        let ph = build_placeholder("id_ed25519", &data, &findings).unwrap();
        let s = String::from_utf8(ph.content).unwrap();
        assert!(!s.contains("secretbody"));
        assert!(!s.contains("BEGIN"));
        assert_eq!(ph.rel, "id_ed25519.example");
    }
}
