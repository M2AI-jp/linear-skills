//! Each invocation runs in its own Unix session. The detached cache worker can
//! receive SIGTERM from a newer generation while it is draining either pipe.
use std::io::{self, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);

/// SIGTERM を受けたときの巻き戻し。Python 版の SystemExit と同じく、
/// 一時フォルダなどは片づけ、以後の出力も状態の書き込みもしない。
pub struct Terminated;

pub fn terminated() -> bool {
    STOP.load(Ordering::Relaxed)
}

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

// The CLI runs one shell at a time. Restore the previous disposition before
// returning to code which has no running group to clean up.
struct HandleTerm(libc::sigaction);

impl HandleTerm {
    fn install() -> io::Result<Self> {
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            let mut old = std::mem::zeroed();
            action.sa_sigaction = stop as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = libc::SA_RESTART;
            if libc::sigaction(libc::SIGTERM, &action, &mut old) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(old))
        }
    }
}

impl Drop for HandleTerm {
    fn drop(&mut self) {
        unsafe { libc::sigaction(libc::SIGTERM, &self.0, std::ptr::null_mut()) };
    }
}

#[cfg(target_os = "linux")]
fn reap_group(group: libc::pid_t, flags: libc::c_int) {
    // Only after wait_with_output has reaped the direct child. Restrict this
    // wait to our session, never an unrelated background acceptance worker.
    loop {
        let pid = unsafe { libc::waitpid(-group, std::ptr::null_mut(), flags) };
        if pid == 0 || (pid < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted)
        {
            break;
        }
    }
}

fn signal_group(group: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // Zombies would keep the group alive for the whole grace period.
    #[cfg(target_os = "linux")]
    if signal == 0 {
        reap_group(group, libc::WNOHANG);
    }
    // The last member can already have exited (including EPERM on macOS).
    if unsafe { libc::killpg(group, signal) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

// Monitor separately so neither a full pipe nor a quiet child can prevent
// cancellation. The sender drops when both input and output are complete.
fn timed_out(
    mut signal: impl FnMut(libc::c_int) -> io::Result<()>,
    timeout: Duration,
    cascade: bool,
    done: mpsc::Receiver<()>,
) -> bool {
    let start = Instant::now();
    let tick = Duration::from_millis(20);
    while !STOP.load(Ordering::Relaxed) && start.elapsed() < timeout {
        let remaining = timeout.saturating_sub(start.elapsed());
        if let Err(RecvTimeoutError::Disconnected) = done.recv_timeout(tick.min(remaining)) {
            return false;
        }
    }

    // Give a nested "harness accept" time to kill its own process group
    // before escalating. A cancelled individual test has no further grace.
    if cascade || !STOP.load(Ordering::Relaxed) {
        let _ = signal(libc::SIGTERM);
        let grace = Instant::now();
        while grace.elapsed() < Duration::from_secs(2) {
            if !cascade && STOP.load(Ordering::Relaxed) {
                break;
            }
            if let Err(RecvTimeoutError::Disconnected) = done.recv_timeout(tick) {
                if !cascade {
                    break;
                }
                if let Err(error) = signal(0) {
                    if error.raw_os_error() == Some(libc::ESRCH) {
                        // The group no longer exists. Do not signal a recycled ID.
                        return true;
                    }
                    break;
                }
                thread::sleep(tick);
            }
        }
    }
    // The shell may have exited and left descendants with closed pipes.
    let _ = signal(libc::SIGKILL);
    true
}

fn decoded(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

pub fn sh(
    cmd: &str,
    cwd: Option<&Path>,
    timeout: u64,
    input: Option<&str>,
    acceptance: bool,
    cascade: bool,
) -> io::Result<(Option<i32>, String, String)> {
    sh_with(cmd, cwd, timeout, input, acceptance, cascade, signal_group)
}

fn sh_with(
    cmd: &str,
    cwd: Option<&Path>,
    timeout: u64,
    input: Option<&str>,
    acceptance: bool,
    cascade: bool,
    mut signal: impl FnMut(libc::pid_t, libc::c_int) -> io::Result<()> + Send,
) -> io::Result<(Option<i32>, String, String)> {
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    if acceptance {
        command
            .env_remove("LINEAR_API_KEY")
            .env_remove("HARNESS_ROOT");
    }

    let _term = HandleTerm::install()?;
    // In containers PID 1 may never reap orphaned grandchildren.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
    // setsid is async-signal-safe between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let group = child.id() as libc::pid_t;
    let (output, expired) = {
        let signal_ref = &mut signal;
        thread::scope(|scope| {
            let (sender, done) = mpsc::channel();
            let timer = scope.spawn(move || {
                timed_out(
                    |sig| signal_ref(group, sig),
                    Duration::from_secs(timeout),
                    cascade,
                    done,
                )
            });
            let writer = input.map(|text| {
                let mut pipe = child.stdin.take().unwrap();
                scope.spawn(move || {
                    // As with communicate(), the command can exit before consuming all input.
                    let _ = pipe.write_all(text.as_bytes());
                })
            });
            let output = child.wait_with_output();
            if let Some(writer) = writer {
                writer.join().unwrap();
            }
            drop(sender);
            (output, timer.join().unwrap())
        })
    };
    #[cfg(target_os = "linux")]
    if expired {
        reap_group(group, 0);
    }
    if terminated() {
        std::panic::resume_unwind(Box::new(Terminated));
    }
    if expired {
        return Ok((None, String::new(), format!("{timeout} 秒で終わらなかった")));
    }
    let out = output?;
    if unsafe { libc::killpg(group, 0) } == 0 {
        let _ = signal(group, libc::SIGKILL);
        #[cfg(target_os = "linux")]
        reap_group(group, libc::WNOHANG);
    }
    let code = out
        .status
        .code()
        .or_else(|| out.status.signal().map(|sig| -sig));
    Ok((code, decoded(&out.stdout), decoded(&out.stderr)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_survives_permission_denied_and_already_gone() {
        for errno in [libc::EPERM, libc::ESRCH] {
            let (sender, done) = mpsc::channel();
            drop(sender);
            let mut sent = Vec::new();
            let refuse = |sig| {
                sent.push(sig);
                Err(io::Error::from_raw_os_error(errno))
            };
            assert!(timed_out(refuse, Duration::ZERO, false, done));
            assert_eq!(sent, [libc::SIGTERM, libc::SIGKILL]);
        }
    }

    #[test]
    fn denied_signal_keeps_running_the_remaining_acceptances() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("accept");
        fs::create_dir(&dir).unwrap();
        for (name, script) in [
            ("DEMO-1_check", "# 終わらない受入\nsleep 2"),
            ("DEMO-2_check", "# 次の受入\nexit 0"),
        ] {
            let path = dir.join(name);
            fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut signals = Vec::new();
        let mut printed = Vec::new();
        let rc = crate::commands::run_accept(
            &dir,
            |cmd| {
                sh_with(cmd, Some(tmp.path()), 1, None, true, false, |_, sig| {
                    signals.push(sig);
                    Err(io::Error::from_raw_os_error(libc::EPERM))
                })
            },
            |line| printed.push(line),
        );
        assert_eq!(rc, 1);
        assert_eq!(signals, [libc::SIGTERM, libc::SIGKILL]);
        assert_eq!(
            printed,
            [
                "赤 DEMO-1 終わらない受入",
                "    1 秒で終わらなかった",
                "緑 DEMO-2 次の受入",
            ]
        );
    }
}
