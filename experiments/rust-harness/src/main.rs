#![deny(warnings)]

// A closed hook pipe means the caller has stopped listening.
macro_rules! println {
    ($($args:tt)*) => {{
        use std::io::Write as _;
        if let Err(e) = writeln!(std::io::stdout().lock(), $($args)*) {
            std::process::exit(i32::from(e.kind() != std::io::ErrorKind::BrokenPipe));
        }
    }};
}

mod acceptance;
mod commands;
mod engine;
mod linear;
mod process;
mod repo;
mod tamper;

use acceptance::{accept_at, accept_run, acceptance_command};
use commands::*;
use engine::*;
use linear::fetch;
use process::sh;
use regex::Regex;
use repo::Repo;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const ID: &str = r"[A-Z][A-Z0-9]*-[0-9]+";
const OPEN: [&str; 4] = ["triage", "backlog", "unstarted", "started"];

fn timeout() -> u64 {
    env::var("HARNESS_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(240)
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))[..16].to_owned()
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

// Hook consumers see the same bytes as json.dumps(..., ensure_ascii=False).
fn py_json(v: &Value) -> String {
    match v {
        Value::Object(obj) => {
            let items = obj
                .iter()
                .map(|(k, v)| format!("{}: {}", json!(k), py_json(v)));
            format!("{{{}}}", items.collect::<Vec<_>>().join(", "))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(py_json).collect::<Vec<_>>().join(", ")),
        _ => v.to_string(),
    }
}

fn load(path: &Path) -> Value {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

// Publish the entire document in one rename, including when two hooks overlap.
fn save(path: &Path, data: &Value) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut tmp, data)?;
    tmp.persist(path)?;
    Ok(())
}

fn guide(repo: &Repo) -> String {
    let exe = env::current_exe()
        .and_then(|p| p.canonicalize().or(Ok(p)))
        .unwrap_or_default();
    let here = exe.with_file_name("SKILL.md");
    let source = repo.root.join("skills/linear-workflow/SKILL.md");
    let here = if !here.is_file() && source.is_file() {
        source
    } else {
        here
    };
    here.strip_prefix(&repo.root)
        .unwrap_or(&here)
        .to_string_lossy()
        .into_owned()
}

fn session_file(repo: &Repo, hook: &Value) -> Option<PathBuf> {
    let id = match &hook["session_id"] {
        Value::String(s) => s.clone(),
        Value::Number(n) if n.as_i64() != Some(0) => n.to_string(),
        _ => return None,
    };
    if id.is_empty() {
        return None;
    }
    let sid = Regex::new(r"[^A-Za-z0-9_.-]")
        .unwrap()
        .replace_all(&id, "_");
    Some(repo.store()?.join("session").join(format!("{sid}.json")))
}

// 状態ファイルは保存時に置き換わるため、その親ディレクトリをロックする。
fn session_lock(path: &Path) -> io::Result<fs::File> {
    use fs::TryLockError;
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let lock = fs::File::open(dir)?;
    let end = process::deadline(Duration::from_secs(2));
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(TryLockError::Error(e)) => return Err(e),
            Err(TryLockError::WouldBlock) if std::time::Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(TryLockError::WouldBlock) => return Err(io::ErrorKind::TimedOut.into()),
        }
    }
}

const SESSION_FAILED: &str = "harness: セッションの記録を更新できないため未確認";

fn session_error() -> i32 {
    println!("{}", py_json(&json!({"systemMessage":SESSION_FAILED})));
    0
}

fn run(mut args: Vec<String>) -> i32 {
    if let [sub, sha, mode] = args.as_slice() {
        if sub == "__accept_worker" {
            return i32::from(acceptance::worker(sha, mode == "isolated").is_err());
        }
    }
    let tampering = "--check-test-tampering";
    let scan = args.iter().any(|a| a == tampering);
    args.retain(|a| a != tampering);
    let sub = args.first().map_or("", String::as_str);
    let flag = |name: &str| args.iter().any(|s| s == name);
    if flag("--hook") {
        process::begin_hook();
    }
    let base = args.get(1).map_or("", String::as_str);
    if scan {
        let Some(repo) = Repo::find() else {
            println!("テスト改ざんの検査ができなかった: Gitリポジトリではない");
            return 1;
        };
        let standalone = !matches!(sub, "gate" | "check" | "accept" | "status");
        let rc = tamper::check(
            &repo,
            if standalone {
                sub
            } else if sub == "gate" {
                base
            } else {
                ""
            },
        );
        if standalone || rc != 0 {
            return rc;
        }
    }
    match sub {
        "accept" => return cmd_accept(),
        "status" | "check" | "gate" | "setup" => (),
        _ => {
            println!("{}", HELP.trim());
            return if matches!(sub, "" | "-h" | "--help") {
                0
            } else {
                2
            };
        }
    }
    let Some(repo) = Repo::find() else {
        if sub == "gate" {
            println!("{COMPARISON_FAILED}");
            return 1;
        }
        if process::hook_remaining() == Some(Duration::ZERO) {
            println!("{}", py_json(&json!({"systemMessage":"harness: 制限時間内に確認できなかった（未確認）"})));
            return i32::from(flag("--wellformed"));
        }
        if sub == "check" && flag("--wellformed") {
            println!("まだ整っていない\n  Gitリポジトリではない");
            return 1;
        }
        return 0;
    };
    if sub == "gate" {
        return cmd_gate(&repo, base);
    }
    if sub == "setup" {
        return cmd_setup(&repo);
    }
    let entry = read_entry(&repo.root);
    if sub == "check" && flag("--wellformed") {
        if let Some(entry) = entry {
            return cmd_wellformed(&repo, &entry);
        }
        println!("まだ整っていない\n  入口が無い（AGENTS.md に「## 進め方」と「- Linearプロジェクト: <ProjectのURL>」）");
        return 1;
    }
    let hook = if flag("--hook") {
        let parsed = process::read_hook().ok().and_then(|input| {
            if input.is_empty() {
                Some(json!({}))
            } else {
                serde_json::from_slice::<Value>(&input)
                    .ok()
                    .filter(Value::is_object)
            }
        });
        let Some(hook) = parsed else {
            println!(
                "{}",
                py_json(&json!({"systemMessage":"harness: フックの入力を読めないため未確認"}))
            );
            return 0;
        };
        hook
    } else {
        Value::Null
    };
    let Some(entry) = entry else {
        if sub == "status" && hook["hook_event_name"] == "SessionStart" {
            if let Some(path) = session_file(&repo, &hook) {
                let Ok(_guard) = session_lock(&path) else {
                    return session_error();
                };
                let initial = json!({"keys": [], "blocks": {}, "started": now(), "head": repo.head,
                                     "reviews_done": [], "building": true});
                if !path.exists() && save(&path, &initial).is_err() {
                    return session_error();
                }
            }
        }
        return 0;
    };
    if sub == "status" {
        cmd_status(&repo, &entry, &hook, flag("--fresh"))
    } else {
        cmd_check(&repo, &entry, &hook)
    }
}

fn main() {
    let args = env::args().skip(1).collect();
    let code = std::panic::catch_unwind(|| run(args)).unwrap_or_else(|cause| {
        if cause.is::<process::Terminated>() {
            128 + libc::SIGTERM
        } else {
            std::panic::resume_unwind(cause)
        }
    });
    std::process::exit(code);
}
