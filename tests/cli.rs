use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

fn dotsync_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dotsync"))
}

fn git(repo: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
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
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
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

fn git_env(home: &Path, repo: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("run git")
}

fn dotsync_env(home: &Path, args: &[&str]) -> Output {
    Command::new(dotsync_bin())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .expect("run dotsync")
}

fn init_repo_env(home: &Path, repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    assert!(git_env(home, repo, &["init", "-q"]).status.success());
    assert!(
        git_env(home, repo, &["config", "user.email", "test@example.com"])
            .status
            .success()
    );
    assert!(
        git_env(home, repo, &["config", "user.name", "Test"])
            .status
            .success()
    );
    assert!(
        git_env(home, repo, &["config", "commit.gpgsign", "false"])
            .status
            .success()
    );
}

#[test]
fn global_hook_applies_only_to_repos_with_dotsync_config() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let dotrepo = tmp.path().join("dotfiles");
    let plain = tmp.path().join("plain");
    fs::create_dir_all(dotrepo.join(".config/foo")).unwrap();
    fs::write(dotrepo.join(".dotsync.toml"), "roots = [\".config/foo\"]\n").unwrap();
    init_repo_env(&home, &dotrepo);
    init_repo_env(&home, &plain);

    // 全局安装不需要在某个 git 仓库里运行
    let out = dotsync_env(&home, &["hook", "install", "--global"]);
    assert!(out.status.success(), "{}", output_text(&out));

    let hooks_path = git_env(
        &home,
        &plain,
        &["config", "--global", "--get", "core.hooksPath"],
    );
    assert!(hooks_path.status.success());
    let hooks_value = String::from_utf8_lossy(&hooks_path.stdout)
        .trim()
        .to_string();
    assert!(
        hooks_value.ends_with(".config/git/hooks"),
        "unexpected core.hooksPath: {hooks_value}"
    );
    let hook_file = home.join(".config/git/hooks/pre-commit");
    assert!(hook_file.exists());
    let hook_text = fs::read_to_string(&hook_file).unwrap();
    assert!(hook_text.contains("dotsync-managed-hook"));
    assert!(hook_text.contains(".dotsync.toml"));

    // 普通 git 仓库：即使有无效 JSON / 密钥也不受 dotsync 影响
    fs::write(plain.join("bad.json"), "{bad\n").unwrap();
    fs::write(
        plain.join("secret.txt"),
        "token = ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij\n",
    )
    .unwrap();
    assert!(
        git_env(&home, &plain, &["add", "bad.json", "secret.txt"])
            .status
            .success()
    );
    let out = git_env(&home, &plain, &["commit", "-q", "-m", "plain"]);
    assert!(
        out.status.success(),
        "plain repo must not be affected: {}",
        output_text(&out)
    );

    // 仓库自己的普通 pre-commit 仍会被转发执行
    let local_hook = plain.join(".git/hooks/pre-commit");
    fs::write(&local_hook, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&local_hook, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(plain.join("again.txt"), "x\n").unwrap();
    assert!(
        git_env(&home, &plain, &["add", "again.txt"])
            .status
            .success()
    );
    let out = git_env(&home, &plain, &["commit", "-q", "-m", "local hook"]);
    assert!(!out.status.success(), "repo-local hook should still run");
    fs::remove_file(&local_hook).unwrap();
    let out = git_env(&home, &plain, &["commit", "-q", "-m", "local hook removed"]);
    assert!(out.status.success(), "{}", output_text(&out));

    // 带 .dotsync.toml 的 dotfiles 仓库：提交配置本身通过，非法 JSON 被拒
    assert!(
        git_env(&home, &dotrepo, &["add", ".dotsync.toml"])
            .status
            .success()
    );
    let out = git_env(&home, &dotrepo, &["commit", "-q", "-m", "config"]);
    assert!(out.status.success(), "{}", output_text(&out));

    fs::write(dotrepo.join(".config/foo/bad.json"), "{bad\n").unwrap();
    assert!(
        git_env(&home, &dotrepo, &["add", ".config/foo/bad.json"])
            .status
            .success()
    );
    let out = git_env(&home, &dotrepo, &["commit", "-q", "-m", "bad"]);
    assert!(
        !out.status.success(),
        "dotfiles repo with invalid JSON must be blocked"
    );
    let text = output_text(&out);
    assert!(text.contains("JSON") || text.contains("bad.json"), "{text}");

    fs::write(dotrepo.join(".config/foo/bad.json"), "{\"ok\": true}\n").unwrap();
    assert!(
        git_env(&home, &dotrepo, &["add", ".config/foo/bad.json"])
            .status
            .success()
    );
    let out = git_env(&home, &dotrepo, &["commit", "-q", "-m", "fixed"]);
    assert!(out.status.success(), "{}", output_text(&out));
}

#[test]
fn global_hook_refuses_to_overwrite_foreign_hook_unless_forced() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let hooks = home.join(".config/git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("pre-commit");
    fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let out = dotsync_env(&home, &["hook", "install", "--global"]);
    assert!(!out.status.success());
    assert!(output_text(&out).contains("--force"));
    assert!(
        !fs::read_to_string(&hook)
            .unwrap()
            .contains("dotsync-managed-hook")
    );

    let out = dotsync_env(&home, &["hook", "install", "--global", "--force"]);
    assert!(out.status.success(), "{}", output_text(&out));
    assert!(
        fs::read_to_string(&hook)
            .unwrap()
            .contains("dotsync-managed-hook")
    );
}
