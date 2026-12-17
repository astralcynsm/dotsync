use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

fn dotsync_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dotsync"))
}

fn git(repo: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("run git")
}

fn setup() -> (TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("dotfiles");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(repo.join(".config/foo")).unwrap();
    fs::write(repo.join(".dotsync.toml"), "roots = [\".config/foo\"]\n").unwrap();
    assert!(git(&repo, &["init", "-q"]).status.success());
    assert!(
        git(&repo, &["config", "user.email", "test@example.com"])
            .status
            .success()
    );
    assert!(
        git(&repo, &["config", "user.name", "Test"])
            .status
            .success()
    );
    assert!(
        git(&repo, &["config", "commit.gpgsign", "false"])
            .status
            .success()
    );
    assert!(git(&repo, &["add", ".dotsync.toml"]).status.success());
    let install = Command::new(dotsync_bin())
        .args(["--repo", repo.to_str().unwrap(), "hook", "install"])
        .output()
        .unwrap();
    assert!(
        install.status.success(),
        "hook install failed: {}",
        String::from_utf8_lossy(&install.stderr)
    );
    let initial = git(&repo, &["commit", "-q", "-m", "initial"]);
    assert!(
        initial.status.success(),
        "initial commit failed: {}",
        String::from_utf8_lossy(&initial.stderr)
    );
    (tmp, home, repo)
}

fn commit(repo: &Path, message: &str) -> Output {
    git(repo, &["commit", "-q", "-m", message])
}

fn output_text(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn hook_blocks_and_allows_json_syntax() {
    let (_tmp, _home, repo) = setup();
    let file = repo.join(".config/foo/config.json");
    fs::write(&file, "{bad json\n").unwrap();
    assert!(
        git(&repo, &["add", ".config/foo/config.json"])
            .status
            .success()
    );
    let out = commit(&repo, "bad json");
    assert!(!out.status.success(), "hook should reject invalid JSON");
    let text = output_text(&out);
    assert!(
        text.contains("JSON") || text.contains("语法"),
        "unexpected output: {text}"
    );

    fs::write(&file, "{\"ok\": true}\n").unwrap();
    assert!(
        git(&repo, &["add", ".config/foo/config.json"])
            .status
            .success()
    );
    let out = commit(&repo, "good json");
    assert!(
        out.status.success(),
        "valid JSON should pass: {}",
        output_text(&out)
    );
}

#[test]
fn hook_blocks_conflict_markers_and_secrets() {
    let (_tmp, _home, repo) = setup();

    let conflict = repo.join(".config/foo/conflict.txt");
    fs::write(
        &conflict,
        "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> branch\n",
    )
    .unwrap();
    assert!(
        git(&repo, &["add", ".config/foo/conflict.txt"])
            .status
            .success()
    );
    let out = commit(&repo, "conflict");
    assert!(!out.status.success(), "hook should reject conflict markers");
    assert!(output_text(&out).contains("冲突标记"));

    fs::remove_file(&conflict).unwrap();
    assert!(
        git(&repo, &["add", "-A", ".config/foo/conflict.txt"])
            .status
            .success()
    );

    let secret = repo.join(".config/foo/secret.txt");
    fs::write(
        &secret,
        "github_token = ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij\n",
    )
    .unwrap();
    assert!(
        git(&repo, &["add", ".config/foo/secret.txt"])
            .status
            .success()
    );
    let out = commit(&repo, "secret");
    assert!(!out.status.success(), "hook should reject secrets");
    assert!(output_text(&out).contains("敏感信息"));
}

#[test]
fn hook_ignores_outside_roots_and_metadata() {
    let (_tmp, _home, repo) = setup();
    // README 不在 roots 内，即使包含类似 token 的示例也不应被阻止提交。
    fs::write(
        repo.join("README.md"),
        "example: ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij\n",
    )
    .unwrap();
    assert!(git(&repo, &["add", "README.md"]).status.success());
    let out = commit(&repo, "readme");
    assert!(
        out.status.success(),
        "README should be ignored by hooked check: {}",
        output_text(&out)
    );

    // 目录内正常文本通过
    fs::write(repo.join(".config/foo/notes.txt"), "hello\n").unwrap();
    assert!(
        git(&repo, &["add", ".config/foo/notes.txt"])
            .status
            .success()
    );
    let out = commit(&repo, "notes");
    assert!(out.status.success(), "{}", output_text(&out));
}

#[test]
fn check_staged_cli_reports_issues() {
    let (_tmp, _home, repo) = setup();
    fs::write(repo.join(".config/foo/bad.toml"), "a = [\n").unwrap();
    assert!(
        git(&repo, &["add", ".config/foo/bad.toml"])
            .status
            .success()
    );
    let out = Command::new(dotsync_bin())
        .args(["--repo", repo.to_str().unwrap(), "check", "--staged"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(output_text(&out).contains("bad.toml"));

    // 工作区改好但暂存区仍是坏的，检查仍应看到旧 blob
    fs::write(repo.join(".config/foo/bad.toml"), "a = 1\n").unwrap();
    let out = Command::new(dotsync_bin())
        .args(["--repo", repo.to_str().unwrap(), "check", "--staged"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "check must read the staged blob, not worktree"
    );

    assert!(
        git(&repo, &["add", ".config/foo/bad.toml"])
            .status
            .success()
    );
    let out = Command::new(dotsync_bin())
        .args(["--repo", repo.to_str().unwrap(), "check", "--staged"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", output_text(&out));
}
