//! Pause: the child process is suspended where it is, and continued later.

use std::time::Duration;

use crate::events::BatchControl;

/// Keep the process suspended for as long as the batch is paused. Returns at
/// once if it is not, and also on a cancel, so that the process can be stopped.
pub async fn while_paused(pid: Option<u32>, control: &dyn BatchControl) {
    let cancelled = || control.should_cancel_current() || control.should_cancel_all();
    if !control.is_paused() || cancelled() {
        return;
    }
    let _suspended = pid.map(Suspended::new);
    while control.is_paused() && !cancelled() {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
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

/// Suspended for as long as this lives. Declare it after the child, so that a
/// dropped task continues the process before killing it.
struct Suspended(u32);

impl Suspended {
    fn new(pid: u32) -> Self {
        set(pid, true);
        Self(pid)
    }
}

impl Drop for Suspended {
    fn drop(&mut self) {
        set(self.0, false);
    }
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
