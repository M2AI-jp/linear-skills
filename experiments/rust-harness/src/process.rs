//! Each invocation runs in its own Unix session. The detached cache worker can
//! receive SIGTERM from a newer generation while it is draining either pipe.
use std::env;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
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
    // Only after try_wait has reaped the direct child. Restrict this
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

pub const MAX_BYTES: usize = 8 * 1024 * 1024;
static HOOK_DEADLINE: OnceLock<Instant> = OnceLock::new();

pub fn begin_hook() {
    let limit = env::var("HARNESS_HOOK_TIMEOUT")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(285)
        .min(285)
        .min(crate::timeout().saturating_add(45));
    HOOK_DEADLINE.get_or_init(|| Instant::now() + Duration::from_secs(limit));
}

pub fn hook_remaining() -> Option<Duration> {
    HOOK_DEADLINE
        .get()
        .map(|d| d.saturating_duration_since(Instant::now()))
}

pub fn deadline(limit: Duration) -> Instant {
    let now = Instant::now();
    let end = now.checked_add(limit).unwrap_or(now);
    HOOK_DEADLINE.get().copied().unwrap_or(end).min(end)
}

fn inherit(command: &mut Command, keys: &[&str]) {
    for key in keys {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
}

pub fn clean_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    inherit(
        &mut command,
        &["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TZ"],
    );
    command
}

pub fn acceptance_process(program: impl AsRef<OsStr>) -> Command {
    let mut command = clean_command(program);
    inherit(
        &mut command,
        &[
            "HARNESS_TIMEOUT",
            "CODEX_SANDBOX",
            "CODEX_SANDBOX_NETWORK_DISABLED",
        ],
    );
    command
}

fn descriptor(pipe: &impl AsRawFd, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd: pipe.as_raw_fd(),
        events,
        revents: 0,
    }
}

// Pipe readiness and process state share one deadline. A descendant may keep
// a pipe open after its parent exits, so do not call wait_with_output here.
fn poll(pipes: &mut [libc::pollfd], end: Instant) -> io::Result<()> {
    let left = end.saturating_duration_since(Instant::now());
    if left.is_zero() || terminated() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let max = if pipes.iter().all(|p| p.fd < 0) {
        1
    } else {
        20
    };
    let millis = left.as_millis().clamp(1, max) as i32;
    // The slice remains valid and writable throughout the syscall.
    if unsafe { libc::poll(pipes.as_mut_ptr(), pipes.len() as _, millis) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
        for pipe in pipes {
            pipe.revents = 0;
        }
    }
    Ok(())
}

fn drain(fd: &mut libc::pollfd, reader: &mut impl Read, out: &mut Vec<u8>) -> io::Result<()> {
    if fd.revents == 0 {
        return Ok(());
    }
    let mut buf = [0; 16384];
    match reader.read(&mut buf) {
        Ok(0) => fd.fd = -1,
        Ok(n) if out.len() + n > MAX_BYTES => return Err(io::ErrorKind::FileTooLarge.into()),
        Ok(n) => out.extend_from_slice(&buf[..n]),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
        Err(e) => return Err(e),
    }
    Ok(())
}

// Only unbuffered reads are used after poll; a buffered reader might otherwise
// leave bytes hidden from the next poll while its writer remains open.
pub fn read_hook() -> io::Result<Vec<u8>> {
    let mut stdin = io::stdin().lock();
    let mut out = vec![];
    let mut pipe = [descriptor(&stdin, libc::POLLIN)];
    let end = deadline(Duration::from_secs(285));
    while pipe[0].fd >= 0 {
        poll(&mut pipe, end)?;
        drain(&mut pipe[0], &mut stdin, &mut out)?;
    }
    Ok(out)
}

pub fn wait_for_start(pipe: &mut std::process::ChildStdout, end: Instant) -> io::Result<()> {
    let mut fd = [descriptor(pipe, libc::POLLIN)];
    let mut bytes = vec![];
    while bytes.len() < 8 && fd[0].fd >= 0 {
        poll(&mut fd, end)?;
        drain(&mut fd[0], pipe, &mut bytes)?;
    }
    if bytes != b"started\n" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn communicate(child: &mut Child, mut input: &[u8], end: Instant) -> io::Result<Output> {
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut fds = [
        descriptor(stdin.as_ref().unwrap(), libc::POLLOUT),
        descriptor(&stdout, libc::POLLIN),
        descriptor(&stderr, libc::POLLIN),
    ];
    let mut out = vec![];
    let mut err = vec![];
    loop {
        if input.is_empty() {
            stdin.take();
            fds[0].fd = -1;
        }
        if fds[1].fd < 0 && fds[2].fd < 0 {
            if let Some(status) = child.try_wait()? {
                return Ok(Output {
                    status,
                    stdout: out,
                    stderr: err,
                });
            }
        }
        poll(&mut fds, end)?;
        drain(&mut fds[1], &mut stdout, &mut out)?;
        drain(&mut fds[2], &mut stderr, &mut err)?;
        if fds[0].revents != 0 {
            // POSIX guarantees at least 512 bytes may be written atomically.
            match stdin
                .as_mut()
                .unwrap()
                .write(&input[..input.len().min(512)])
            {
                Ok(n) => input = &input[n..],
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => input = &[],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) => return Err(e),
            }
        }
    }
}

fn stop_group(mut signal: impl FnMut(libc::c_int) -> io::Result<()>, cascade: bool) {
    // Nested harnesses have their own process groups and need time to cancel
    // running tests. External Linear commands have no extra time budget.
    if !terminated() || cascade {
        let _ = signal(libc::SIGTERM);
    }
    if cascade {
        let grace = deadline(Duration::from_secs(2));
        while Instant::now() < grace {
            match signal(0) {
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return,
                Err(_) => break,
                Ok(()) => thread::sleep(Duration::from_millis(20)),
            }
        }
    }
    let _ = signal(libc::SIGKILL);
}

fn run(
    command: &mut Command,
    input: &[u8],
    end: Instant,
    cascade: bool,
    mut signal: impl FnMut(libc::pid_t, libc::c_int) -> io::Result<()>,
) -> io::Result<Output> {
    if Instant::now() >= end {
        return Err(io::ErrorKind::TimedOut.into());
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
    let result = communicate(&mut child, input, end);
    if result.is_err() {
        stop_group(
            |sig| {
                if sig == 0 {
                    let _ = child.try_wait();
                }
                signal(group, sig)
            },
            cascade,
        );
        let _ = child.kill();
        let _ = child.wait();
    } else if unsafe { libc::killpg(group, 0) } == 0 {
        let _ = signal(group, libc::SIGKILL);
    }
    #[cfg(target_os = "linux")]
    reap_group(group, libc::WNOHANG);
    if terminated() {
        std::panic::resume_unwind(Box::new(Terminated));
    }
    result
}

pub fn capture(command: &mut Command) -> io::Result<Output> {
    run(
        command,
        &[],
        deadline(Duration::from_secs(60)),
        false,
        signal_group,
    )
}

pub fn linear_command(
    cmd: &str,
    cwd: Option<&Path>,
    payload: &str,
    end: Instant,
) -> io::Result<Output> {
    let mut shell = clean_command("/bin/sh");
    if let Some(root) = cwd {
        shell.current_dir(root);
    }
    run(
        shell.arg("-c").arg(cmd),
        payload.as_bytes(),
        end,
        false,
        signal_group,
    )
}

fn decoded(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

pub fn sh(
    cmd: &str,
    cwd: &Path,
    timeout: u64,
    cascade: bool,
) -> io::Result<(Option<i32>, String, String)> {
    sh_with(cmd, cwd, timeout, cascade, signal_group)
}

fn sh_with(
    cmd: &str,
    cwd: &Path,
    timeout: u64,
    cascade: bool,
    signal: impl FnMut(libc::pid_t, libc::c_int) -> io::Result<()>,
) -> io::Result<(Option<i32>, String, String)> {
    let mut command = if cascade {
        let mut shell = acceptance_process("/bin/sh");
        shell.arg("-c").arg(cmd);
        shell
    } else {
        acceptance_process(cmd)
    };
    let result = run(
        command.current_dir(cwd),
        &[],
        deadline(Duration::from_secs(timeout)),
        cascade,
        signal,
    );
    if matches!(&result, Err(e) if e.kind() == io::ErrorKind::TimedOut) {
        return Ok((None, String::new(), format!("{timeout} 秒で終わらなかった")));
    }
    let out = result?;
    let code = out
        .status
        .code()
        .or_else(|| out.status.signal().map(|sig| -sig));
    Ok((code, decoded(&out.stdout), String::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_survives_permission_denied_and_already_gone() {
        for errno in [libc::EPERM, libc::ESRCH] {
            let mut sent = Vec::new();
            let refuse = |sig| {
                sent.push(sig);
                Err(io::Error::from_raw_os_error(errno))
            };
            stop_group(refuse, false);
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
                sh_with(cmd, tmp.path(), 1, false, |_, sig| {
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
