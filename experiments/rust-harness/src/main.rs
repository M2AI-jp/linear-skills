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

fn last_line(text: &str) -> String {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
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
    let Some(repo) = Repo::find() else { return 0 };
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
        println!("まだ整っていない\n  入口が無い（AGENTS.md に「## 進め方」と「- 正本: <ProjectのURL>」）");
        return 1;
    }
    let hook = if flag("--hook") {
        serde_json::from_reader::<_, Value>(io::stdin().lock()).unwrap_or_default()
    } else {
        Value::Null
    };
    let Some(entry) = entry else {
        if sub == "status" && hook["hook_event_name"] == "SessionStart" {
            if let Some(path) = session_file(&repo, &hook).filter(|p| !p.exists()) {
                let _ = save(
                    &path,
                    &json!({"keys": [], "blocks": {}, "started": now(), "head": repo.head,
                                          "reviews_done": [], "building": true}),
                );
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
