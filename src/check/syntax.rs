use std::io::Write;
use std::path::Path;
use std::process::Command;
use tempfile::NamedTempFile;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyntaxOutcome {
    NotApplicable,
    Passed,
    Skipped(String),
    Failed(String),
}

impl SyntaxOutcome {
    #[cfg(test)]
    pub fn is_failed(&self) -> bool {
        matches!(self, SyntaxOutcome::Failed(_))
    }
}

fn temp_with_content(content: &[u8]) -> std::io::Result<NamedTempFile> {
    let mut file = NamedTempFile::new()?;
    file.write_all(content)?;
    file.flush()?;
    Ok(file)
}

fn run_checker(program: &str, args: &[&str], file: &Path) -> SyntaxOutcome {
    let output = match Command::new(program).args(args).arg(file).output() {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return SyntaxOutcome::Skipped(format!("未找到 {program}，跳过语法校验"));
        }
        Err(e) => return SyntaxOutcome::Failed(format!("无法运行 {program}: {e}")),
    };
    if output.status.success() {
        SyntaxOutcome::Passed
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let msg = if !stderr.is_empty() { stderr } else { stdout };
        SyntaxOutcome::Failed(format!("{program} 语法检查失败: {msg}"))
    }
}

fn shebang_interpreter(content: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(content).ok()?;
    let first = text.lines().next()?;
    let rest = first.strip_prefix("#!")?.trim();
    let mut parts = rest.split_whitespace();
    let prog = parts.next()?;
    let base = Path::new(prog).file_name()?.to_str()?;
    if base == "env" {
        let next = parts.next()?;
        let next_base = Path::new(next).file_name()?.to_str()?;
        Some(next_base)
    } else {
        Some(base)
    }
}

/// 按文件类型做语法校验。没有对应类型或解释器时返回 NotApplicable / Skipped。
pub fn validate_content(rel: &str, content: &[u8], is_symlink: bool) -> SyntaxOutcome {
    if is_symlink {
        return SyntaxOutcome::NotApplicable;
    }
    let name = Path::new(rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(rel);
    let lower = name.to_ascii_lowercase();
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    // JSON
    if ext == "json" {
        return match std::str::from_utf8(content) {
            Err(e) => SyntaxOutcome::Failed(format!("JSON 不是有效 UTF-8: {e}")),
            Ok(text) => match serde_json::from_str::<serde_json::Value>(text) {
                Ok(_) => SyntaxOutcome::Passed,
                Err(e) => SyntaxOutcome::Failed(format!(
                    "JSON 解析失败（第 {} 行第 {} 列）: {e}",
                    e.line(),
                    e.column()
                )),
            },
        };
    }

    // TOML
    if ext == "toml" {
        return match std::str::from_utf8(content) {
            Err(e) => SyntaxOutcome::Failed(format!("TOML 不是有效 UTF-8: {e}")),
            Ok(text) => match toml::from_str::<toml::Value>(text) {
                Ok(_) => SyntaxOutcome::Passed,
                Err(e) => SyntaxOutcome::Failed(format!("TOML 解析失败: {e}")),
            },
        };
    }

    // Git config
    let is_gitconfig = lower == ".gitconfig"
        || ext == "gitconfig"
        || rel == ".config/git/config"
        || (rel.starts_with(".config/git/") && (ext == "conf" || ext == "gitconfig"));
    if is_gitconfig {
        let Ok(temp) = temp_with_content(content) else {
            return SyntaxOutcome::Failed("无法创建临时文件".to_string());
        };
        let path_str = temp.path().to_string_lossy().to_string();
        let output = match Command::new("git")
            .args(["config", "--no-includes", "--file", &path_str, "--list"])
            .output()
        {
            Ok(out) => out,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return SyntaxOutcome::Skipped("未找到 git，跳过 gitconfig 校验".to_string());
            }
            Err(e) => return SyntaxOutcome::Failed(format!("无法运行 git: {e}")),
        };
        return if output.status.success() {
            SyntaxOutcome::Passed
        } else {
            SyntaxOutcome::Failed(format!(
                "gitconfig 解析失败: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        };
    }

    // Lua
    if ext == "lua" {
        let Ok(temp) = temp_with_content(content) else {
            return SyntaxOutcome::Failed("无法创建临时文件".to_string());
        };
        return run_checker("luac", &["-p"], temp.path());
    }

    // Shell
    let is_zsh = matches!(
        lower.as_str(),
        ".zshrc" | ".zshenv" | ".zprofile" | ".zlogin" | ".zlogout"
    ) || ext == "zsh";
    let is_bash = ext == "bash";
    let is_sh = ext == "sh";
    if is_zsh || is_bash || is_sh {
        let interpreter: &str = if is_zsh {
            "zsh"
        } else if is_bash {
            "bash"
        } else {
            match shebang_interpreter(content) {
                Some("bash") => "bash",
                Some("zsh") => "zsh",
                Some("sh") | Some("dash") | None => "sh",
                Some(_) => return SyntaxOutcome::NotApplicable,
            }
        };
        let Ok(temp) = temp_with_content(content) else {
            return SyntaxOutcome::Failed("无法创建临时文件".to_string());
        };
        return run_checker(interpreter, &["-n"], temp.path());
    }

    // 没有扩展名但带 shell shebang 的文件
    if ext.is_empty()
        && let Some(interp) = shebang_interpreter(content)
    {
        let interpreter = match interp {
            "zsh" => Some("zsh"),
            "bash" => Some("bash"),
            "sh" | "dash" => Some("sh"),
            _ => None,
        };
        if let Some(interpreter) = interpreter {
            let Ok(temp) = temp_with_content(content) else {
                return SyntaxOutcome::Failed("无法创建临时文件".to_string());
            };
            return run_checker(interpreter, &["-n"], temp.path());
        }
    }

    SyntaxOutcome::NotApplicable
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_and_toml_are_validated() {
        assert_eq!(
            validate_content("a.json", b"{\"a\": 1}", false),
            SyntaxOutcome::Passed
        );
        assert!(validate_content("a.json", b"{bad", false).is_failed());
        assert_eq!(
            validate_content("a.toml", b"a = 1\n", false),
            SyntaxOutcome::Passed
        );
        assert!(validate_content("a.toml", b"a = [", false).is_failed());
    }

    #[test]
    fn shell_validation_runs_or_skips() {
        let outcome = validate_content(".zshrc", b"alias x='y'\n", false);
        match outcome {
            SyntaxOutcome::Passed | SyntaxOutcome::Skipped(_) => {}
            other => panic!("unexpected: {other:?}"),
        }
        let outcome = validate_content(".zshrc", b"if then\n", false);
        if !matches!(outcome, SyntaxOutcome::Skipped(_)) {
            assert!(
                outcome.is_failed(),
                "invalid zsh should fail if zsh is present: {outcome:?}"
            );
        }
    }

    #[test]
    fn gitconfig_is_validated() {
        let outcome = validate_content(".gitconfig", b"[user]\n\tname = x\n", false);
        match outcome {
            SyntaxOutcome::Passed | SyntaxOutcome::Skipped(_) => {}
            other => panic!("unexpected: {other:?}"),
        }
        let outcome = validate_content(".gitconfig", b"[user\nname", false);
        if !matches!(outcome, SyntaxOutcome::Skipped(_)) {
            assert!(
                outcome.is_failed(),
                "invalid gitconfig should fail: {outcome:?}"
            );
        }
    }
}
