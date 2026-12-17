pub mod markers;
pub mod secrets;
pub mod syntax;

pub use markers::{ConflictMarker, find_conflict_markers};
pub use secrets::{SecretFinding, scan_secrets};
pub use syntax::{SyntaxOutcome, validate_content};

#[derive(Clone, Debug, Default)]
pub struct CheckReport {
    pub markers: Vec<ConflictMarker>,
    pub syntax: Option<SyntaxOutcome>,
    pub secrets: Vec<SecretFinding>,
}

impl CheckReport {
    /// TUI 应用前的硬错误：冲突标记残留或语法校验失败。
    #[cfg(test)]
    pub fn has_hard_errors(&self) -> bool {
        !self.markers.is_empty() || self.syntax.as_ref().is_some_and(|s| s.is_failed())
    }
}

pub fn check_content(rel: &str, content: &[u8], is_symlink: bool) -> CheckReport {
    let mut report = CheckReport::default();

    if !is_symlink {
        if let Ok(text) = std::str::from_utf8(content) {
            report.markers = find_conflict_markers(text);
        }
        report.syntax = Some(validate_content(rel, content, false));
    }
    report.secrets = scan_secrets(rel, content);
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combines_checks() {
        let report = check_content("a.json", b"{bad", false);
        assert!(report.has_hard_errors());
        let report = check_content("a.txt", b"<<<<<<< a\nx\n=======\ny\n>>>>>>> b\n", false);
        assert!(report.has_hard_errors());
        let report = check_content(
            "a.txt",
            b"token = ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij\n",
            false,
        );
        assert!(!report.has_hard_errors());
        assert!(!report.secrets.is_empty());
    }

    #[test]
    fn symlinks_only_get_filename_scan() {
        let report = check_content(".ssh/id_rsa", b"ignored", true);
        assert!(report.syntax.is_none());
        assert!(!report.secrets.is_empty());
    }
}
