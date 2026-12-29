//! Pause: the child process is suspended where it is, and continued later.
//! Cancel: it is killed.

use std::future::Future;
use std::sync::atomic::{AtomicU8, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use crate::events::BatchControl;

/// What `scope` tells the helper tools it covers.
const RUN: u8 = 0;
const HOLD: u8 = 1;
const STOP: u8 = 2;

tokio::task_local! {
    static ORDER: Arc<AtomicU8>;
}

/// Run `work`, keeping each tool it runs through `helper_output` suspended
/// while the batch is paused and killing it on a cancel. For steps that are
/// not handed the control.
pub async fn scope<T>(control: &dyn BatchControl, work: impl Future<Output = T>) -> T {
    let now = || {
        if control.should_cancel_current() || control.should_cancel_all() {
            STOP
        } else if control.is_paused() {
            HOLD
        } else {
            RUN
        }
    };
    let order = Arc::new(AtomicU8::new(now()));
    let watch = async {
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            order.store(now(), SeqCst);
        }
    };
    tokio::select! {
        output = ORDER.scope(order.clone(), work) => output,
        _ = watch => unreachable!("the watch never ends"),
    }
}

/// Run a helper tool to its end, suspended or killed as the enclosing `scope`
/// says. Its stdout and stderr are as `cmd` sets them. An `Err` when a cancel
/// stopped it, or came before it could start.
pub async fn helper_output(
    cmd: &mut tokio::process::Command,
) -> std::io::Result<std::process::Output> {
    helper_output_at(cmd, false).await
}

/// `helper_output`, below normal priority if `low_priority`.
pub async fn helper_output_at(
    cmd: &mut tokio::process::Command,
    low_priority: bool,
) -> std::io::Result<std::process::Output> {
    let order = ORDER.try_with(Arc::clone).ok();
    let order = || order.as_ref().map_or(RUN, |o| o.load(SeqCst));
    let cancelled = || std::io::Error::other("cancelled");
    if order() == STOP {
        return Err(cancelled());
    }
    #[cfg(windows)]
    if low_priority {
        // BELOW_NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW
        cmd.creation_flags(0x0000_4000 | 0x0800_0000);
    }
    let child = cmd
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let pid = child.id();
    #[cfg(unix)]
    if let (true, Some(pid)) = (low_priority, pid) {
        let _ = std::process::Command::new("renice")
            .args(["-n", "10", "-p", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    output_under(child, || order() == STOP, || order() == HOLD, pid)
        .await
        .unwrap_or_else(|| Err(cancelled()))
}

/// `child`'s output once it exits, the child suspended while `held` and killed
/// once `stopped`. `None` if it was killed.
async fn output_under(
    mut child: tokio::process::Child,
    stopped: impl Fn() -> bool,
    held: impl Fn() -> bool,
    pid: Option<u32>,
) -> Option<std::io::Result<std::process::Output>> {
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
        // Declared after the child: see `Suspended`.
        let mut suspended = None;
        loop {
            if stopped() {
                break None;
            }
            let wanted = held();
            if wanted != suspended.is_some() {
                suspended = pid.filter(|_| wanted).map(Suspended::new);
            }
            tokio::select! {
                output = &mut done => break Some(output),
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    };
    if output.is_none() {
        // Wait for it to be gone, so that its files can be removed.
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
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    true
}

/// `child`'s output once it exits, the child suspended while the batch is
/// paused.
pub async fn wait_with_output(
    child: tokio::process::Child,
    control: &dyn BatchControl,
) -> std::io::Result<std::process::Output> {
    let pid = child.id();
    let done = child.wait_with_output();
    tokio::pin!(done);
    loop {
        while_paused(pid, control).await;
        tokio::select! {
            output = &mut done => return output,
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    }
}

/// `child`'s output once it exits, as `wait_with_output`, except that a cancel
/// kills it. `None` if it was cancelled.
pub async fn output_unless_cancelled(
    child: tokio::process::Child,
    control: &dyn BatchControl,
) -> Option<std::io::Result<std::process::Output>> {
    let pid = child.id();
    let stopped = || control.should_cancel_current() || control.should_cancel_all();
    output_under(child, stopped, || control.is_paused(), pid).await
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
    async fn a_helper_tool_is_suspended_while_the_batch_is_paused() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let control = CancellableBatchControl::new();
        control.paused.store(true, SeqCst);
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "echo $$ > \"$0\"; sleep 0.1; exit 7"])
            .arg(&pid_file)
            .kill_on_drop(true);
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
