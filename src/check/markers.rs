#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictMarker {
    pub line: usize,
    pub message: String,
}

fn marker_kind(line: &str) -> Option<&'static str> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line == "<<<<<<<" || line.starts_with("<<<<<<< ") {
        Some("<<<<<<<")
    } else if line == ">>>>>>>" || line.starts_with(">>>>>>> ") {
        Some(">>>>>>>")
    } else if line == "=======" {
        Some("=======")
    } else {
        None
    }
}

/// 检测 Git 冲突块。单独的 `=======` 不报错（避免误伤 Markdown 等）。
pub fn find_conflict_markers(text: &str) -> Vec<ConflictMarker> {
    let mut issues = Vec::new();
    let mut open: Option<usize> = None;
    let mut saw_separator = false;

    for (idx, line) in text.split_inclusive('\n').enumerate() {
        let line_no = idx + 1;
        match marker_kind(line) {
            Some("<<<<<<<") => {
                issues.push(ConflictMarker {
                    line: line_no,
                    message: "文件包含冲突标记 <<<<<<<".to_string(),
                });
                if let Some(start) = open {
                    issues.push(ConflictMarker {
                        line: line_no,
                        message: format!("新冲突块开始，但第 {start} 行的冲突块没有闭合"),
                    });
                }
                open = Some(line_no);
                saw_separator = false;
            }
            Some("=======") => {
                if open.is_none() {
                    // 单独的 ======= 不是冲突标记。
                    continue;
                }
                if saw_separator {
                    issues.push(ConflictMarker {
                        line: line_no,
                        message: "冲突块中出现重复的 =======".to_string(),
                    });
                }
                saw_separator = true;
            }
            Some(">>>>>>>") => {
                match open.take() {
                    Some(start) => {
                        if !saw_separator {
                            issues.push(ConflictMarker {
                                line: line_no,
                                message: format!("第 {start} 行开始的冲突块缺少 ======="),
                            });
                        }
                    }
                    None => issues.push(ConflictMarker {
                        line: line_no,
                        message: "出现没有对应 <<<<<<< 的 >>>>>>>".to_string(),
                    }),
                }
                saw_separator = false;
            }
            _ => {}
        }
    }
    if let Some(start) = open {
        issues.push(ConflictMarker {
            line: start,
            message: "冲突块到文件末尾仍未闭合".to_string(),
        });
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_conflict_blocks() {
        let text = "a\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> branch\nb\n";
        let issues = find_conflict_markers(text);
        assert!(!issues.is_empty(), "conflict block must be reported");
        assert_eq!(issues[0].line, 2);

        let ok = "a\n=======\nb\n";
        assert!(find_conflict_markers(ok).is_empty());
        assert!(!find_conflict_markers("<<<<<<< HEAD\nx\n").is_empty());
        assert!(!find_conflict_markers(">>>>>>> x\n").is_empty());
        assert!(!find_conflict_markers("<<<<<<< a\nx\n=======\ny\n").is_empty());
        assert!(
            !find_conflict_markers("<<<<<<< a\nx\n=======\ny\n=======\nz\n>>>>>>> b\n").is_empty()
        );
    }
}
