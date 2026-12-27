//! Acceptance runs are shared by commit. A locked .run inode follows one run
//! even after the worker unlinks its name and a fresh run reuses that name.
use super::*;
use repo::git;
use std::{
    fs::{File, TryLockError},
    io::{Seek, Write},
    os::unix::{fs::MetadataExt, io::AsFd, process::CommandExt},
    process::{Child, Stdio},
    thread::sleep,
    time::Instant,
};

fn parse_lines(out: &str) -> Value {
    let pattern = Regex::new(&format!(r"(?i)^(緑|赤|green|red)\s+({ID})[\s:：-]*(.*)$")).unwrap();
    let mut results = json!({});
    for line in out.lines() {
        if let Some(m) = pattern.captures(line) {
            let ok = &m[1] == "緑" || m[1].eq_ignore_ascii_case("green");
            let row = &mut results[&m[2]];
            if row.is_null() {
                *row = json!({"ok":true, "text":""});
            }
            row["ok"] = json!(ok && row["ok"] == true);
            if s(&row["text"]).is_empty() {
                row["text"] = json!(m[3].trim());
            }
        }
    }
    results
}

pub(crate) fn acceptance_command(repo: &Repo, sha: &str) -> Result<String, String> {
    const FAILED: &str = "Git の差分を確認できない。受入は未確認";
    let (rc, names) = repo.git(&[
        "ls-tree",
        "--name-only",
        sha,
        "--",
        "AGENTS.md",
        "CLAUDE.md",
    ]);
    if rc != 0 {
        return Err(FAILED.into());
    }
    for name in names.lines() {
        let (rc, text) = repo.git(&["show", &format!("{sha}:{name}")]);
        if rc != 0 {
            return Err(FAILED.into());
        }
        if let Some(entry) = parse_entry(&text) {
            let raw = s(&entry["受入"]);
            return Ok(quoted(raw).filter(|c| !c.is_empty()).unwrap_or_else(|| {
                raw.split(['（', '('])
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_owned()
            }));
        }
    }
    Ok(String::new())
}

fn prepare(repo: &Repo, sha: &str, tree: &Path) -> bool {
    if tree.is_symlink() || tree.join(".git").is_symlink() || tree.is_file() {
        return false;
    }
    let clone_fresh = || {
        if tree.is_dir() && fs::remove_dir_all(tree).is_err() {
            return false;
        }
        repo.git(&[
            "clone",
            "-q",
            "--shared",
            "--no-checkout",
            "--",
            &repo.root.to_string_lossy(),
            &tree.to_string_lossy(),
        ])
        .0 == 0
    };
    let checkout_clean = || {
        git(tree, &["checkout", "-q", "--force", "--detach", sha]).0 == 0
            && git(tree, &["clean", "-ffdx"]).0 == 0
    };
    if tree.join(".git").is_dir() && checkout_clean() {
        return true;
    }
    clone_fresh() && checkout_clean()
}

fn failed(_: io::Error) -> Value {
    json!({"error": "受入の実行に失敗した"})
}

fn outcome(output: io::Result<(Option<i32>, String, String)>) -> Value {
    let (rc, out, err) = match output {
        Ok(result) => result,
        Err(e) => return failed(e),
    };
    let Some(rc) = rc else {
        return json!({"error":format!("受入が {err}")});
    };
    let results = parse_lines(&out);
    let red = results
        .as_object()
        .unwrap()
        .values()
        .any(|v| v["ok"] == false);
    if rc != 0 && !(rc == 1 && red) {
        return json!({"error":format!("受入コマンドが失敗した（終了コード {rc}）")});
    }
    json!({"results":results})
}

pub(crate) fn accept_run(repo: &Repo, sha: &str, command: Option<&str>, tree: &Path) -> Value {
    let command = match command {
        Some(cmd) => cmd.to_owned(),
        None => match acceptance_command(repo, sha) {
            Ok(cmd) => cmd,
            Err(error) => return json!({"error":error}),
        },
    };
    if command.is_empty() {
        return json!({"absent":true,"error":format!("この版（{:.7}）の入口に受入コマンドが無い",sha)});
    }
    if !prepare(repo, sha, tree) {
        return json!({"error":"受入を走らせる場所を用意できなかった"});
    }
    outcome(sh(&command, tree, 3600, true))
}

fn reusable(result: &Value) -> bool {
    result["results"].is_object() && result.get("error").is_none()
}

fn cached(repo: &Repo, sha: &str) -> Option<Value> {
    repo.places()
        .into_iter()
        .map(|p| load(&p.join(format!("accept/{sha}.json"))))
        .find(reusable)
}

fn locked(file: &File) -> io::Result<bool> {
    match file.try_lock_shared() {
        Ok(()) => {
            file.unlock()?;
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

// Only a live worker holding the marker lock may be signalled. Never trust
// an unlocked PID left behind by an interrupted run or a reboot.
fn stop_old(path: &Path, mut send: impl FnMut(i32, i32) -> bool) -> io::Result<bool> {
    let file = match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        other => other?,
    };
    if locked(&file)? {
        let run = load(path);
        if run["isolated"] == true {
            return Ok(true);
        }
        let pid = run["pid"]
            .as_i64()
            .and_then(|id| i32::try_from(id).ok())
            .filter(|id| *id > 1);
        for sig in [libc::SIGTERM, libc::SIGKILL] {
            if !locked(&file)? {
                break;
            }
            if pid.is_some_and(|id| send(id, sig)) {
                for _ in 0..150 {
                    if !locked(&file)? || process::hook_remaining() == Some(Duration::ZERO) {
                        break;
                    }
                    sleep(Duration::from_millis(20));
                }
            }
        }
        if locked(&file)? {
            return Ok(false);
        }
    }
    let _ = fs::remove_file(path);
    Ok(true)
}

fn signal_worker(pid: i32, sig: i32) -> bool {
    // Our workers (and Python workers) are session and process-group leaders.
    unsafe {
        libc::getsid(pid) == pid && (libc::killpg(pid, sig) == 0 || libc::kill(pid, sig) == 0)
    }
}

fn cancel_older(
    dir: &Path,
    running: &Path,
    wait: Option<Duration>,
    mut send: impl FnMut(i32, i32) -> bool,
) -> io::Result<Option<Value>> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path != running
            && path.extension().is_some_and(|ext| ext == "run")
            && !stop_old(&path, &mut send)?
        {
            return Ok(Some(if wait.is_some() {
                json!({"pending":true})
            } else {
                json!({"error":"古い版の受入がまだ終了していない"})
            }));
        }
    }
    Ok(None)
}

const NO_RESULT: &str = "受入の実行が結果を残さずに終わった";

// Pass the locked file as stdin so the lock survives exec, and use stdout
// only to acknowledge that the PID was published before releasing the dir lock.
fn start(sha: &str, isolated: bool, mark: File) -> io::Result<Child> {
    let mut cmd = process::acceptance_process(env::current_exe()?);
    if let Some(store) = env::var_os("HARNESS_STORE") {
        cmd.env("HARNESS_STORE", store);
    }
    cmd.args([
        "__accept_worker",
        sha,
        if isolated { "isolated" } else { "main" },
    ])
    .stdin(mark)
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let end = process::deadline(Duration::from_secs(60));
    process::wait_for_start(&mut child.stdout.take().unwrap(), end)?;
    Ok(child)
}

pub(crate) fn worker(sha: &str, isolated: bool) -> io::Result<()> {
    let repo = Repo::find().ok_or_else(|| io::Error::other("no repository"))?;
    if repo.rev(sha) != sha || sha.is_empty() {
        return Err(io::Error::other("invalid revision"));
    }
    let home = repo.store().ok_or_else(|| io::Error::other("no store"))?;
    let dir = home.join("accept");
    let path = dir.join(format!("{sha}.run"));
    let mut mark = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let meta = mark.metadata()?;
    let expected = path.symlink_metadata()?;
    if !expected.is_file()
        || (meta.dev(), meta.ino()) != (expected.dev(), expected.ino())
        || !locked(&File::open(&path)?)?
    {
        return Err(io::Error::other("invalid marker"));
    }
    let run = json!({"pid":std::process::id(),"isolated":isolated});
    serde_json::to_writer(&mut mark, &run)?;
    let _ = writeln!(io::stdout(), "started");
    // SIGTERM で巻き戻るときも印を消す。mark より先に解放されるので、ロック中に消える。
    let _cleanup = RemoveIfTerminated(&path);
    let result = if isolated {
        match tempfile::tempdir_in(&dir) {
            Ok(tree) => accept_run(&repo, sha, None, tree.path()),
            Err(e) => failed(e),
        }
    } else {
        accept_run(&repo, sha, None, &home.join("tree"))
    };
    publish(&dir, sha, mark, run, result)
}

struct RemoveIfTerminated<'a>(&'a Path);

impl Drop for RemoveIfTerminated<'_> {
    fn drop(&mut self) {
        if crate::process::terminated() {
            let _ = fs::remove_file(self.0);
        }
    }
}

fn publish(dir: &Path, sha: &str, mut mark: File, mut run: Value, result: Value) -> io::Result<()> {
    let path = dir.join(format!("{sha}.run"));
    if reusable(&result) {
        let _ = save(&dir.join(format!("{sha}.json")), &result);
    }
    run["result"] = result;
    mark.rewind()?;
    mark.set_len(0)?;
    serde_json::to_writer(&mut mark, &run)?;
    fs::remove_file(path)
}

fn observe(
    mut observer: File,
    wait: Option<Duration>,
    mut child: Option<Child>,
) -> io::Result<Value> {
    let start = Instant::now();
    loop {
        if !locked(&observer)? {
            if let Some(child) = child.as_mut() {
                child.wait()?;
            }
            observer.rewind()?;
            let mut state: Value = serde_json::from_reader(observer).unwrap_or_default();
            return Ok(if state["result"].is_object() {
                state["result"].take()
            } else {
                json!({"error":NO_RESULT})
            });
        }
        if wait.is_some_and(|limit| start.elapsed() >= limit)
            || process::hook_remaining() == Some(Duration::ZERO)
        {
            return Ok(json!({"pending":true}));
        }
        sleep(Duration::from_millis(10));
    }
}

fn schedule(repo: &Repo, sha: &str, fresh: bool, wait: Option<Duration>) -> io::Result<Value> {
    let start_time = Instant::now();
    let remaining = || wait.map(|w| w.saturating_sub(start_time.elapsed()));
    let isolated = sha != repo.sha;
    if isolated && wait == Some(Duration::ZERO) {
        return Ok(cached(repo, sha).unwrap_or_else(|| json!({"pending":true})));
    }
    let Some(home) = repo.store() else {
        return Ok(cached(repo, sha).unwrap_or_else(
            || json!({"error":"受入を走らせる場所が無い（.git にも、その外にも書けない）"}),
        ));
    };
    let dir = home.join("accept");
    fs::create_dir_all(&dir)?;
    let guard = File::open(&dir)?;
    loop {
        match guard.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {
                if remaining() == Some(Duration::ZERO)
                    || process::hook_remaining() == Some(Duration::ZERO)
                {
                    return Ok(json!({"pending":true}));
                }
                sleep(Duration::from_millis(10));
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    let running = dir.join(format!("{sha}.run"));
    if !isolated {
        if let Some(blocked) = cancel_older(&dir, &running, wait, signal_worker)? {
            return Ok(blocked);
        }
    }
    if let Ok(observer) = File::open(&running) {
        if locked(&observer)? {
            drop(guard);
            return observe(observer, remaining(), None);
        }
        let _ = fs::remove_file(&running);
    }
    let cache = dir.join(format!("{sha}.json"));
    if !fresh || !cache.exists() {
        if let Some(hit) = cached(repo, sha) {
            return Ok(hit);
        }
    }
    let _ = fs::remove_file(&cache);
    let mark = File::options()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&running)?;
    mark.try_lock().map_err(io::Error::other)?;
    let observer = File::open(&running)?;
    let child = start(sha, isolated, mark)?;
    drop(guard);
    observe(observer, remaining(), Some(child))
}

pub(crate) fn accept_at(repo: &Repo, sha: &str, fresh: bool, wait: Option<Duration>) -> Value {
    schedule(repo, sha, fresh, wait).unwrap_or_else(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_reports_and_error_details_are_never_cached() {
        for (rc, text) in [
            (1, "緑 DEMO-1 test"),
            (2, "赤 DEMO-1 test"),
            (3, "RAW_BODY"),
        ] {
            let result = outcome(Ok((Some(rc), text.into(), "KEY_FRAGMENT".into())));
            assert_eq!(
                result,
                json!({"error": format!("受入コマンドが失敗した（終了コード {rc}）")})
            );
            assert!(!reusable(&result));
        }
        let red = outcome(Ok((
            Some(1),
            "赤 DEMO-1 test\n    RAW_BODY".into(),
            "KEY_FRAGMENT".into(),
        )));
        assert_eq!(
            red,
            json!({"results":{"DEMO-1":{"ok":false, "text":"test"}}})
        );
        assert!(!reusable(&json!({"absent":true, "error":"RAW_BODY"})));
    }

    #[test]
    fn denied_cancellation_does_not_start_a_second_generation() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.run");
        let new = dir.path().join("new.run");
        let mut mark = File::create(&old).unwrap();
        mark.lock().unwrap();
        serde_json::to_writer(&mut mark, &json!({"pid":12345})).unwrap();
        for wait in [Some(Duration::from_secs(1)), None] {
            let mut signals = vec![];
            let blocked = cancel_older(dir.path(), &new, wait, |pid, signal| {
                signals.push((pid, signal));
                false
            })
            .unwrap()
            .unwrap();
            assert_eq!(signals, [(12345, libc::SIGTERM), (12345, libc::SIGKILL)]);
            if wait.is_some() {
                assert_eq!(blocked, json!({"pending": true}));
            } else {
                assert_eq!(blocked, json!({"error":"古い版の受入がまだ終了していない"}));
            }
            assert!(old.exists() && !new.exists());
        }
        drop(mark);
        assert!(stop_old(&old, |_, _| panic!("stale PID must never be signalled")).unwrap());
        assert!(!old.exists());
    }

    #[test]
    fn transient_worker_failures_block_and_allow_retry() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("rev.run");
        let cache = dir.path().join("rev.json");
        let attempt = |result: Option<Value>| {
            let mark = File::create(&run).unwrap();
            mark.lock().unwrap();
            let observer = File::open(&run).unwrap();
            if let Some(result) = result {
                publish(dir.path(), "rev", mark, json!({}), result).unwrap();
            } else {
                drop(mark); // worker exited without a result
            }
            observe(observer, None, None).unwrap()
        };
        for error in [
            Some(outcome(Ok((
                None,
                String::new(),
                "上限の時間で終わらなかった".into(),
            )))),
            Some(outcome(Err(io::Error::other("実行途中の故障")))),
            None,
        ] {
            let failed = attempt(error);
            assert!(failed["error"].is_string() && failed["absent"] != true);
            assert!(!cache.exists());
            let passed = attempt(Some(outcome(Ok((
                Some(0),
                "緑 DEMO-1 成功".into(),
                String::new(),
            )))));
            assert_eq!(passed["results"]["DEMO-1"]["ok"], true);
            assert_eq!(load(&cache), passed);
            fs::remove_file(&cache).unwrap();
        }
    }
}
