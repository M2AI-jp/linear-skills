//! Rust-only extensions and process cleanup. Shared behavior is covered by parity.py.
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

const HARNESS: &str = env!("CARGO_BIN_EXE_harness");
const SCAN: &str = "--check-test-tampering";

fn isolated(root: &Path, executable: &str) -> Command {
    let mut cmd = Command::new(executable);
    cmd.env_clear()
        .current_dir(root)
        .env("HOME", root)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    cmd
}

fn git(root: &Path, args: &[&str]) {
    let status = isolated(root, "git")
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn write(root: &Path, path: &str, code: &str) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, code).unwrap();
}

fn commit(root: &Path) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "test"]);
}

fn harness(root: &Path) -> Command {
    let mut cmd = isolated(root, HARNESS);
    cmd.env("HARNESS_TIMEOUT", "1");
    cmd
}

fn run(root: &Path, args: &[&str], expected: i32) -> String {
    let out = harness(root).args(args).output().unwrap();
    assert_eq!(out.status.code(), Some(expected), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn scan_acceptance_inline_and_untracked_tests_before_running_them() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-qb", "main"]);
    write(root, "accept/T-1_test", "assert x\nassert y\n");
    write(root, "src/lib.rs", "#[test]\nfn f() { assert!(ok); }\n");
    commit(root);
    git(root, &["switch", "-qc", "work"]);
    write(root, "accept/T-1_test", "assert x\n");
    write(
        root,
        "src/lib.rs",
        "#[test]\n#[ignore]\nfn f() { assert!(ok); }\n",
    );
    commit(root);
    write(root, "tests/未追跡 file.py", "pytest.skip('reason')\n");
    let findings = run(root, &["gate", "main", SCAN], 1);
    assert!(findings.contains("accept/T-1_test … アサーション削除"));
    assert!(findings.contains("src/lib.rs … #[ignore] の追加"));
    assert!(findings.contains("tests/未追跡 file.py … skip の追加"));
}

#[test]
fn scan_excludes_comments_literals_production_and_unchanged_skips() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-qb", "main"]);
    write(root, "tests/demo.py", "pytest.skip('unchanged')\n");
    write(root, "tests/example.rs", "assert_eq!(a, b);\n");
    commit(root);
    write(
        root,
        "tests/demo.py",
        "pytest.skip('unchanged')\n# skip\nprint('skip')\n",
    );
    write(root, "app/main.py", "skip()\n");
    write(root, "src/lib.rs", "fn production() { data.skip(3); }\n");
    write(
        root,
        "tests/example.rs",
        "// #[ignore]\nassert_eq!(a, b);\n",
    );
    assert_eq!(run(root, &[SCAN], 0), "");
    fs::remove_file(root.join("tests/example.rs")).unwrap();
    assert!(run(root, &[SCAN], 1).contains("tests/example.rs … アサーション削除"));
    assert!(run(root, &[SCAN, "no-such-ref"], 1).contains("検査ができなかった"));
}

// A nested acceptance can run in a separate checkout. Use the fixture's
// absolute path without asking the production process to forward test variables.
fn pid_file(root: &Path) -> String {
    root.join("pid").to_string_lossy().replace('\'', "'\\''")
}

// The shell exits on TERM, but its child ignores TERM and closes both pipes.
// Waiting on just the shell or stopping when pipes close would leak this child.
fn slow(root: &Path) {
    let name = "accept/T-1_test";
    write(
        root,
        name,
        &format!(
            r#"#!/bin/sh
sh -c 'trap "" TERM; echo $$ > "$1"; exec sleep 20' _ '{}' >/dev/null 2>&1 &
wait
"#,
            pid_file(root)
        ),
    );
    fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o755)).unwrap();
}

fn assert_child_gone(root: &Path) {
    let pid = fs::read_to_string(root.join("pid"))
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    assert!(pid > 1);
    for _ in 0..100 {
        if unsafe { libc::kill(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("descendant {pid} still exists");
}

#[test]
fn timeout_cleans_up_grandchildren_with_closed_pipes() {
    let dir = tempfile::tempdir().unwrap();
    slow(dir.path());
    assert!(run(dir.path(), &["accept"], 1).contains("1 秒で終わらなかった"));
    assert_child_gone(dir.path());
}

#[test]
fn advancing_main_cancels_nested_groups_even_with_closed_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-qb", "main"]);
    slow(root);
    write(root, "AGENTS.md", &format!(
        "## 進め方\n- Linearプロジェクト: https://linear.app/test/project/p-123\n- Linearの叩き方: `cat mock.json`\n- 受入: `HARNESS_TIMEOUT=60 \"{HARNESS}\" accept`\n"));
    write(
        root,
        "mock.json",
        r#"{"data":{
          "project":{"id":"p","name":"Demo","status":{"type":"started","name":"Started"},
            "projectMilestones":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}},
          "issues":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}
        }}"#,
    );
    commit(root);
    let mut hook = harness(root)
        .args(["status", "--hook"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"hook_event_name":"SessionStart","session_id":"s"}"#)
        .unwrap();
    let out = hook.wait_with_output().unwrap();
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("走らせ続けている"),
        "{out:?}"
    );
    assert!(root.join("pid").exists());
    write(root, "accept/T-1_test", "#!/bin/sh\nexit 0\n");
    commit(root);
    run(root, &["status"], 0);
    assert_child_gone(root);
}

#[test]
fn scan_catches_shell_accept_gutting_lifetimes_tautologies_and_non_repo() {
    let outside = tempfile::tempdir().unwrap();
    let non_repo = run(outside.path(), &[SCAN], 1);
    assert!(non_repo.contains("Gitリポジトリではない"), "{non_repo}");

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-qb", "main"]);
    write(
        root,
        "accept/DEMO-1_shell",
        "#!/bin/sh\ngrep -q ok app.txt\n",
    );
    write(
        root,
        "src/lib.rs",
        concat!(
            "#[cfg(test)]\n",
            "use std::fmt;\n",
            "mod tests {\n",
            "    #[tokio::test]\n",
            "    async fn lifetime_check<'a>() {\n",
            "        let s: &'a str = \"#[ignore]\";\n",
            "        let r = r#\"skip\"#;\n",
            "        assert_eq!(s.len() + r.len(), 13);\n",
            "    }\n",
            "}\n",
        ),
    );
    commit(root);
    git(root, &["switch", "-qc", "work"]);
    write(root, "accept/DEMO-1_shell", "#!/bin/sh\nexit 0\n");
    write(
        root,
        "src/lib.rs",
        concat!(
            "#[cfg(test)]\n",
            "use std::fmt;\n",
            "mod tests {\n",
            "    #[tokio::test]\n",
            "    async fn lifetime_check<'a>() {\n",
            "        let s: &'a str = \"#[ignore]\";\n",
            "        let r = r#\"skip\"#;\n",
            "        assert_eq!(s.len(), s.len());\n",
            "    }\n",
            "}\n",
        ),
    );
    commit(root);
    let findings = run(root, &[SCAN, "0000000000000000000000000000000000000000"], 1);
    assert!(
        findings.contains("accept/DEMO-1_shell … 受入スクリプトの改変"),
        "{findings}"
    );
    assert!(
        findings.contains("src/lib.rs … アサーション削除"),
        "{findings}"
    );
}

#[test]
fn normal_test_exit_kills_background_daemon_with_closed_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let name = "accept/T-1_daemon";
    write(
        root,
        name,
        &format!(
            r#"#!/bin/sh
# 背景プロセスを残して即終了する受入
sh -c 'echo $$ > "$1"; exec sleep 20' _ '{}' >/dev/null 2>&1 &
sleep 0.1
exit 0
"#,
            pid_file(root)
        ),
    );
    fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    let out = run(root, &["accept"], 0);
    assert!(out.contains("緑 T-1"), "{out}");
    assert_child_gone(root);
}

#[test]
fn sigterm_during_a_linear_call_prints_nothing_like_python() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-qb", "main"]);
    write(root, "AGENTS.md", "## 進め方\n- Linearプロジェクト: https://linear.app/test/project/p-123\n- Linearの叩き方: `touch started; sleep 10`\n- 受入: `true`\n");
    commit(root);
    for args in [&["status"][..], &["check", "--hook"]] {
        let _ = fs::remove_file(root.join("started"));
        let mut child = harness(root)
            .env("HARNESS_TIMEOUT", "30")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"hook_event_name":"Stop","session_id":"s"}"#)
            .unwrap();
        for _ in 0..500 {
            if root.join("started").exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(100));
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(143), "{args:?} {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{args:?}");
    }
}

#[test]
fn unreadable_accept_directory_is_not_green() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("accept");
    fs::create_dir(&folder).unwrap();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o000)).unwrap();
    let out = harness(dir.path()).arg("accept").output().unwrap();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

#[test]
fn timeout_with_surrounding_spaces_is_read_like_python() {
    let dir = tempfile::tempdir().unwrap();
    let name = "accept/T-1_slow";
    write(dir.path(), name, "#!/bin/sh\nsleep 3\n");
    fs::set_permissions(dir.path().join(name), fs::Permissions::from_mode(0o755)).unwrap();
    let out = harness(dir.path())
        .env("HARNESS_TIMEOUT", " 1 ")
        .arg("accept")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

fn scan_after(path: &str, before: &str, change: impl FnOnce(&Path), expected: i32) -> String {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-qb", "main"]);
    write(root, path, before);
    commit(root);
    change(root);
    run(root, &[SCAN], expected)
}

#[test]
fn scan_handles_a_multibyte_character_before_a_short_extension() {
    let path = "tests/確認.c";
    let found = scan_after(path, "assert(ok);\n", |root| write(root, path, ""), 1);
    assert!(found.contains("tests/確認.c … アサーション削除"), "{found}");
}

#[test]
fn scan_sees_assertions_removed_after_a_shell_glob() {
    let found = scan_after(
        "tests/check.sh",
        "for f in out/*; do echo \"$f\"; done\nassert_eq 1 2\n",
        |root| {
            write(
                root,
                "tests/check.sh",
                "for f in out/*; do echo \"$f\"; done\n",
            )
        },
        1,
    );
    assert!(found.contains("アサーション削除"), "{found}");
}

#[test]
fn scan_survives_escaped_char_literals() {
    // 末尾に改行の無いエスケープ文字で、異常終了しない。
    scan_after(
        "src/lib.rs",
        "fn a() {}\n",
        |root| write(root, "src/lib.rs", "const C: char = '\\n'"),
        0,
    );
    // '\'' の直後の文字列で、同じ行の assert を見失わない。
    scan_after(
        "tests/q.rs",
        "assert!(x);\n",
        |root| write(root, "tests/q.rs", "let q=['\\'','\"']; assert!(x);\n"),
        0,
    );
}

#[test]
fn scan_does_not_treat_a_reversed_comparison_as_a_tautology() {
    scan_after(
        "tests/demo.py",
        "assert len(x) == 1\n",
        |root| write(root, "tests/demo.py", "assert 1 == len(x)\n"),
        0,
    );
}

#[test]
fn scan_flags_disabled_accept_script_without_trailing_newline() {
    let found = scan_after(
        "accept/T-1_check",
        "#!/bin/sh\nexit 1",
        |root| {
            let file = root.join("accept/T-1_check");
            fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
        },
        1,
    );
    assert!(found.contains("受入スクリプトの改変"), "{found}");
    // 中身も実行ビットも変えず、更新時刻だけが変わったファイルは指摘しない。
    scan_after(
        "accept/T-1_check",
        "#!/bin/sh\nexit 1",
        |root| write(root, "accept/T-1_check", "#!/bin/sh\nexit 1"),
        0,
    );
}
