//! Pause: the child process is suspended where it is, and continued later.

use std::future::Future;
use std::sync::atomic::{AtomicU8, Ordering::SeqCst};
use std::sync::Arc;

use crate::events::BatchControl;
use crate::stall::{self, TICK};

tokio::task_local! {
    /// Set by `scope`: what the helper tools it covers are to do.
    static ORDER: Arc<AtomicU8>;
}

const RUN: u8 = 0;
const HOLD: u8 = 1;
const STOP: u8 = 2;

fn order(control: &dyn BatchControl) -> u8 {
    if control.should_cancel_current() || control.should_cancel_all() {
        STOP
    } else if control.is_paused() {
        HOLD
    } else {
        RUN
    }
}

/// Run `work`, keeping each tool it runs through `helper_output` suspended
/// while the batch is paused, and stopping it on a cancel. For steps that are
/// not handed the control.
pub async fn scope<T>(control: &dyn BatchControl, work: impl Future<Output = T>) -> T {
    let ordered = Arc::new(AtomicU8::new(order(control)));
    let watch = async {
        loop {
            tokio::time::sleep(TICK).await;
            ordered.store(order(control), SeqCst);
        }
    };
    tokio::select! {
        output = ORDER.scope(ordered.clone(), work) => output,
        _ = watch => unreachable!("the watch never ends"),
    }
}

fn stuck_error(limit: std::time::Duration) -> std::io::Error {
    std::io::Error::other(format!(
        "it made no progress for {} seconds and was stopped",
        limit.as_secs()
    ))
}

fn cancelled_error() -> std::io::Error {
    std::io::Error::other("cancelled")
}

/// Run a helper tool to its end, suspended or stopped as the enclosing `scope`
/// says. Its stdout and stderr are as `cmd` sets them. A tool that changes none
/// of the files it was given for `stall::helper_limit` is killed.
pub async fn helper_output(
    cmd: &mut tokio::process::Command,
) -> std::io::Result<std::process::Output> {
    let ordered = ORDER.try_with(Arc::clone).ok();
    let now = move || ordered.as_ref().map_or(RUN, |o| o.load(SeqCst));
    if now() == STOP {
        return Err(cancelled_error());
    }
    let moved = stall::files(cmd.as_std().get_args());
    let child = cmd
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    output_as_ordered(child, now, moved)
        .await
        .unwrap_or_else(|| Err(cancelled_error()))
}

/// `child`'s output once it exits, the child suspended while the batch is
/// paused. A cancel kills it, and `None` is returned. It is also killed, with
/// an error, when `moved` has said nothing changed for `stall::helper_limit`.
pub async fn output_unless_cancelled(
    child: tokio::process::Child,
    control: &dyn BatchControl,
    moved: impl FnMut() -> bool,
) -> Option<std::io::Result<std::process::Output>> {
    output_as_ordered(child, || order(control), moved).await
}

async fn output_as_ordered(
    mut child: tokio::process::Child,
    now: impl Fn() -> u8,
    mut moved: impl FnMut() -> bool,
) -> Option<std::io::Result<std::process::Output>> {
    let pid = child.id();
    let process = stall::Process::of(&child);
    // Both pipes are read while waiting, so that neither can fill up.
    let stdout = read_to_end(child.stdout.take());
    let stderr = read_to_end(child.stderr.take());
    let done = async {
        let (status, stdout, stderr) = tokio::join!(child.wait(), stdout, stderr);
        status.map(|status| std::process::Output {
            status,
            stdout,
            stderr,
        })
    };
    let output = {
        tokio::pin!(done);
        let mut suspended = None;
        let mut watch = stall::Watch::new(stall::helper_limit());
        loop {
            let order = now();
            if order == STOP {
                break None;
            }
            let wanted = order == HOLD;
            if wanted != suspended.is_some() {
                suspended = pid.filter(|_| wanted).map(Suspended::new);
                watch.restart();
            }
            tokio::select! {
                output = &mut done => break Some(output),
                _ = tokio::time::sleep(TICK) => {}
            }
            if suspended.is_none() && watch.stuck(moved(), process) {
                break Some(Err(stuck_error(watch.limit())));
            }
        }
    };
    if !matches!(output, Some(Ok(_))) {
        // Wait for it to be gone, so that its output can be removed.
        let _ = child.kill().await;
    }
    output
}

/// Keep the process suspended for as long as the batch is paused. Returns at
/// once if it is not, and also on a cancel, so that the process can be stopped.
/// True if it was suspended.
pub async fn while_paused(pid: Option<u32>, control: &dyn BatchControl) -> bool {
    let cancelled = || control.should_cancel_current() || control.should_cancel_all();
    if !control.is_paused() || cancelled() {
        return false;
    }
    let _suspended = pid.map(Suspended::new);
    while control.is_paused() && !cancelled() {
        tokio::time::sleep(TICK).await;
    }
    true
}

async fn read_to_end(pipe: Option<impl tokio::io::AsyncRead + Unpin>) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_end(&mut bytes).await;
    }
    bytes
}

/// Suspended for as long as this lives. Declare it after the child, so that a
/// dropped task continues the process before killing it.
struct Suspended {
    pid: u32,
    /// Kills the process if the app dies while it is suspended.
    #[cfg(unix)]
    guard: Option<std::process::Child>,
}

impl Suspended {
    fn new(pid: u32) -> Self {
        #[cfg(unix)]
        let guard = guard(pid);
        set(pid, true);
        Self {
            pid,
            #[cfg(unix)]
            guard,
        }
    }
}

impl Drop for Suspended {
    fn drop(&mut self) {
        // The guard goes first, so that it cannot act on a running process.
        #[cfg(unix)]
        if let Some(mut guard) = self.guard.take() {
            let _ = guard.kill();
            let _ = guard.wait();
        }
        set(self.pid, false);
    }
}

/// A shell that waits on a pipe from this process, which closes however the
/// app ends, and then kills `pid`. Nothing else continues a suspended child.
#[cfg(unix)]
fn guard(pid: u32) -> Option<std::process::Child> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    if pid == 0 {
        return None;
    }
    std::process::Command::new("sh")
        .args(["-c", "read _; kill -9 \"$0\"", &pid.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Its own group: a signal to the app's group must not take it too.
        .process_group(0)
        .spawn()
        .ok()
}

#[cfg(unix)]
fn set(pid: u32, suspend: bool) {
    // SIGSTOP and SIGCONT are numbered differently on Linux and macOS.
    let (stop, cont) = if cfg!(target_os = "linux") {
        (19, 18)
    } else {
        (17, 19)
    };
    extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    // Zero and negative numbers would signal whole process groups.
    if let Ok(pid @ 1..) = i32::try_from(pid) {
        unsafe { kill(pid, if suspend { stop } else { cont }) };
    }
}

#[cfg(windows)]
fn set(pid: u32, suspend: bool) {
    use std::ffi::c_void;
    const PROCESS_SUSPEND_RESUME: u32 = 0x0800;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    #[link(name = "ntdll")]
    extern "system" {
        fn NtSuspendProcess(process: *mut c_void) -> i32;
        fn NtResumeProcess(process: *mut c_void) -> i32;
    }
    unsafe {
        let process = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
        if process.is_null() {
            return;
        }
        if suspend {
            NtSuspendProcess(process);
        } else {
            NtResumeProcess(process);
        }
        CloseHandle(process);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::test_helpers::CancellableBatchControl;
    use std::time::Duration;

    /// The letter the kernel gives the process's state: `T` is suspended.
    fn state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit(") ").next()?.chars().next()
    }

    async fn wait_for(what: &str, is: impl Fn() -> bool) {
        for _ in 0..500 {
            if is() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{what}");
    }

    #[tokio::test]
    async fn a_suspended_process_dies_with_the_app() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let mut suspended = Suspended::new(pid);
        wait_for("not suspended", || state(pid) == Some('T')).await;
        // What the kernel does to the pipe when the app is killed.
        drop(suspended.guard.as_mut().unwrap().stdin.take());
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("the suspended process was left behind")
            .unwrap();
        assert!(!status.success());
    }

    #[tokio::test]
    async fn a_resumed_process_is_left_running() {
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let suspended = Suspended::new(pid);
        wait_for("not suspended", || state(pid) == Some('T')).await;
        drop(suspended);
        wait_for("not continued", || state(pid) == Some('S')).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(state(pid), Some('S'));
    }

    #[tokio::test]
    async fn a_cancel_stops_a_helper_tool_and_starts_no_more() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let control = CancellableBatchControl::new();
        let tool = |file: &std::path::Path| {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args(["-c", "echo $$ > \"$0\"; exec sleep 30"])
                .arg(file);
            cmd
        };
        let second = dir.path().join("second");
        let work = scope(&control, async {
            let first = helper_output(&mut tool(&pid_file)).await;
            (first, helper_output(&mut tool(&second)).await)
        });
        let cancel = async {
            let pid = || {
                std::fs::read_to_string(&pid_file)
                    .ok()?
                    .trim()
                    .parse::<u32>()
                    .ok()
            };
            wait_for("the tool did not start", || pid().is_some()).await;
            control.cancel_current.store(true, SeqCst);
            pid().unwrap()
        };
        let ((first, next), pid) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(work, cancel)
        })
        .await
        .expect("the cancel did not reach the tool");
        assert!(first.is_err() && next.is_err());
        assert_eq!(state(pid), None, "the tool was left running");
        assert!(!second.exists(), "a tool was started after the cancel");
    }

    #[tokio::test]
    async fn a_helper_tool_is_suspended_while_the_batch_is_paused() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let control = CancellableBatchControl::new();
        control.paused.store(true, SeqCst);
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "echo $$ > \"$0\"; sleep 0.1; exit 7"])
            .arg(&pid_file);
        let work = scope(&control, helper_output(&mut cmd));
        let watch = async {
            let pid = || std::fs::read_to_string(&pid_file).ok()?.trim().parse().ok();
            // The shell may be stopped before it has written its number.
            tokio::time::sleep(Duration::from_millis(600)).await;
            let early: Option<u32> = pid();
            assert!(
                early.is_none_or(|p| state(p) == Some('T')),
                "the tool ran while paused"
            );
            control.paused.store(false, SeqCst);
            wait_for("resume did not continue the tool", || pid().is_some()).await;
        };
        let (output, ()) = tokio::join!(work, watch);
        assert_eq!(output.unwrap().status.code(), Some(7));
    }
}
