//! CLI implementation of `BatchControl` — signal-handler-safe state with
//! TTY prompts for interactive decisions.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use histv_lib::events::BatchControl;

use crate::cli::{FallbackPolicy, OverwritePolicy};

/// CLI batch control state, using atomics for signal-handler safety.
pub struct CliBatchControl {
    cancel_current: AtomicBool,
    cancel_all: AtomicBool,
    overwrite_all: AtomicBool,
    fallback_offered: AtomicBool,
    is_tty: bool,
    overwrite_policy: OverwritePolicy,
    fallback_policy: FallbackPolicy,
    /// Folders named as inputs.
    input_folders: Vec<std::path::PathBuf>,
}

impl CliBatchControl {
    pub fn new(
        overwrite_policy: OverwritePolicy,
        fallback_policy: FallbackPolicy,
        input_folders: Vec<std::path::PathBuf>,
    ) -> Arc<Self> {
        let is_tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
        let state = Arc::new(Self {
            cancel_current: AtomicBool::new(false),
            cancel_all: AtomicBool::new(false),
            overwrite_all: AtomicBool::new(false),
            fallback_offered: AtomicBool::new(false),
            is_tty,
            overwrite_policy,
            fallback_policy,
            input_folders,
        });

        // Register Ctrl+C handler
        let handler_state = Arc::clone(&state);
        let last_sigint = Arc::new(AtomicU64::new(0));
        ctrlc_register(handler_state, last_sigint);

        state
    }
}

/// Register Ctrl+C / SIGINT handler.
///
/// First press: sets `cancel_current`.
/// Second press within 2 seconds: sets `cancel_all`.
fn ctrlc_register(state: Arc<CliBatchControl>, last_sigint: Arc<AtomicU64>) {
    on_ctrl_c(move || {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let prev = last_sigint.swap(now_ms, Ordering::SeqCst);

        if now_ms.saturating_sub(prev) < 2000 {
            // Double Ctrl+C within 2 seconds — cancel entire batch
            state.cancel_all.store(true, Ordering::SeqCst);
            eprintln!("\nCancelling batch...");
        } else if state.cancel_current.load(Ordering::SeqCst) {
            // Already cancelling current file, escalate to cancel all
            state.cancel_all.store(true, Ordering::SeqCst);
            eprintln!("\nCancelling batch...");
        } else {
            // First press — cancel current file
            state.cancel_current.store(true, Ordering::SeqCst);
            eprintln!("\nCancelling current file (press Ctrl+C again to cancel batch)...");
        }
    });
}

/// Call `pressed` for each Ctrl+C (and Ctrl+Break on Windows), from a thread
/// of its own so that a busy encode or a waiting prompt cannot hold it up.
/// Presses are being caught when this returns. If they cannot be, Ctrl+C ends
/// the program as usual. Only the first call in a process has an effect.
fn on_ctrl_c(mut pressed: impl FnMut() + Send + 'static) {
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| {
        let Ok(mut presses) = ctrl_c::catch() else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("ctrl-c".into())
            .spawn(move || {
                // One byte for each press, so none is lost while `pressed` runs.
                while presses.read_exact(&mut [0]).is_ok() {
                    pressed();
                }
            });
    });
}

#[cfg(unix)]
mod ctrl_c {
    use std::io::{pipe, Error, PipeReader, Result};
    use std::os::fd::IntoRawFd;
    use std::sync::atomic::{AtomicI32, Ordering::SeqCst};

    static WRITER: AtomicI32 = AtomicI32::new(-1);
    static OWNER: AtomicI32 = AtomicI32::new(0);

    /// Only calls that are safe in a signal handler: getpid and write.
    extern "C" fn handler(_: libc::c_int) {
        // SAFETY: writes one byte from a static to a pipe that is never closed.
        unsafe {
            // Not in a child that has yet to start its program.
            if libc::getpid() == OWNER.load(SeqCst) {
                libc::write(WRITER.load(SeqCst), b"!".as_ptr().cast(), 1);
            }
        }
    }

    pub fn catch() -> Result<PipeReader> {
        let (reader, writer) = pipe()?;
        WRITER.store(writer.into_raw_fd(), SeqCst);
        // SAFETY: `action` is plain data, filled in before use, and `handler`
        // has the signature that goes with these flags.
        unsafe {
            OWNER.store(libc::getpid(), SeqCst);
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut()) != 0 {
                return Err(Error::last_os_error());
            }
        }
        Ok(reader)
    }
}

#[cfg(windows)]
mod ctrl_c {
    use std::io::{pipe, Error, PipeReader, PipeWriter, Result, Write};
    use std::sync::OnceLock;

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;

    static WRITER: OnceLock<PipeWriter> = OnceLock::new();

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }

    /// Windows runs this on a thread of its own. 1 means dealt with; 0 leaves
    /// the event, such as the window closing, to end the program.
    unsafe extern "system" fn handler(event: u32) -> i32 {
        let press = matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT);
        i32::from(press && WRITER.get().is_some_and(|mut w| w.write_all(b"!").is_ok()))
    }

    pub fn catch() -> Result<PipeReader> {
        let (reader, writer) = pipe()?;
        let _ = WRITER.set(writer);
        // SAFETY: `handler` has the signature Windows expects and lives as
        // long as the program.
        if unsafe { SetConsoleCtrlHandler(Some(handler), 1) } == 0 {
            return Err(Error::last_os_error());
        }
        Ok(reader)
    }
}

impl BatchControl for CliBatchControl {
    fn should_cancel_current(&self) -> bool {
        self.cancel_current.load(Ordering::SeqCst)
    }

    fn should_cancel_all(&self) -> bool {
        self.cancel_all.load(Ordering::SeqCst)
    }

    fn is_paused(&self) -> bool {
        // Pause not supported in CLI v1
        false
    }

    fn clear_cancel_current(&self) {
        self.cancel_current.store(false, Ordering::SeqCst);
    }

    fn overwrite_always(&self) -> bool {
        self.overwrite_all.load(Ordering::SeqCst)
    }

    fn set_overwrite_always(&self) {
        self.overwrite_all.store(true, Ordering::SeqCst);
    }

    fn keeps(&self, path: &std::path::Path) -> bool {
        histv_lib::output_install::in_input_folder(path, &self.input_folders)
    }

    fn overwrite_prompt(&self, path: &str) -> String {
        // Check policy first
        match self.overwrite_policy {
            OverwritePolicy::Yes => return "yes".to_string(),
            OverwritePolicy::Skip => return "no".to_string(),
            OverwritePolicy::Ask => {}
        }

        // Not a TTY — safe default is skip
        if !self.is_tty {
            return "no".to_string();
        }

        // Interactive TTY prompt
        eprintln!("  Output file already exists: {}", path);
        eprint!("  [o]verwrite / [s]kip / [a]lways / [c]ancel batch: ");
        let _ = std::io::stderr().flush();

        let response = read_tty_line();
        match response.trim().to_lowercase().as_str() {
            "o" | "overwrite" | "yes" | "y" => "yes".to_string(),
            "a" | "always" => "always".to_string(),
            "c" | "cancel" => "cancel".to_string(),
            _ => "no".to_string(), // skip is the default
        }
    }

    fn hw_fallback_offered(&self) -> bool {
        self.fallback_offered.load(Ordering::SeqCst)
    }

    fn set_hw_fallback_offered(&self) {
        self.fallback_offered.store(true, Ordering::SeqCst);
    }

    fn software_refused(&self) -> bool {
        matches!(self.fallback_policy, FallbackPolicy::No)
    }

    fn fallback_prompt(&self, filename: &str) -> String {
        // Check policy first
        match self.fallback_policy {
            FallbackPolicy::Yes => return "yes".to_string(),
            FallbackPolicy::No => return "no".to_string(),
            FallbackPolicy::Ask => {}
        }

        // Not a TTY — default to yes (auto-fallback)
        if !self.is_tty {
            return "yes".to_string();
        }

        // Interactive TTY prompt
        eprintln!("  Hardware encoder failed for: {}", filename);
        eprint!("  Retry with software encoder? [y/n]: ");
        let _ = std::io::stderr().flush();

        let response = read_tty_line();
        match response.trim().to_lowercase().as_str() {
            "y" | "yes" => "yes".to_string(),
            _ => "no".to_string(),
        }
    }
}

/// Read a line from the TTY (not stdin, which may be piped).
/// Falls back to stdin if /dev/tty is not available (Windows).
fn read_tty_line() -> String {
    // On Unix, read from /dev/tty to bypass stdin redirection
    #[cfg(unix)]
    {
        if let Ok(mut tty) = std::fs::File::open("/dev/tty") {
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(&mut tty);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() {
                return line;
            }
        }
    }

    // Fallback: read from stdin
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use histv_lib::events::BatchControl;

    // Helper: construct a CliBatchControl with given policies.
    fn make_ctrl(ow: OverwritePolicy, fb: FallbackPolicy) -> Arc<CliBatchControl> {
        CliBatchControl::new(ow, fb, Vec::new())
    }

    /// Presses that arrive while an earlier one is still being handled count
    /// too. Run in a process of its own, as the signal reaches all of one.
    #[cfg(unix)]
    #[test]
    fn every_ctrl_c_counts() {
        const CHILD: &str = "HISTV_TEST_CTRL_C";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "batch_control::tests::every_ctrl_c_counts"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            return;
        }
        let (seen, presses) = std::sync::mpsc::channel();
        on_ctrl_c(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            seen.send(()).unwrap();
        });
        for _ in 0..3 {
            // SAFETY: plain libc call; `on_ctrl_c` has set the handler.
            unsafe { libc::raise(libc::SIGINT) };
        }
        let wait = std::time::Duration::from_secs(2);
        for n in 1..=3 {
            assert!(presses.recv_timeout(wait).is_ok(), "press {n} was lost");
        }
        assert!(
            presses.recv_timeout(wait / 4).is_err(),
            "one press too many"
        );
    }

    // ── Initial state ──────────────────────────────────────────

    #[test]
    fn test_initial_state() {
        let ctrl = make_ctrl(OverwritePolicy::Ask, FallbackPolicy::Ask);
        assert!(!ctrl.should_cancel_current());
        assert!(!ctrl.should_cancel_all());
        assert!(!ctrl.is_paused());
        assert!(!ctrl.overwrite_always());
        assert!(!ctrl.hw_fallback_offered());
    }

    // ── Cancel state transitions ───────────────────────────────

    #[test]
    fn test_cancel_current_and_clear() {
        let ctrl = make_ctrl(OverwritePolicy::Ask, FallbackPolicy::Ask);
        ctrl.cancel_current.store(true, Ordering::SeqCst);
        assert!(ctrl.should_cancel_current());
        ctrl.clear_cancel_current();
        assert!(!ctrl.should_cancel_current());
    }

    #[test]
    fn test_cancel_all() {
        let ctrl = make_ctrl(OverwritePolicy::Ask, FallbackPolicy::Ask);
        ctrl.cancel_all.store(true, Ordering::SeqCst);
        assert!(ctrl.should_cancel_all());
    }

    // ── Overwrite policy dispatch ──────────────────────────────

    #[test]
    fn test_overwrite_policy_yes() {
        let ctrl = make_ctrl(OverwritePolicy::Yes, FallbackPolicy::Ask);
        assert_eq!(ctrl.overwrite_prompt("test.mkv"), "yes");
    }

    #[test]
    fn test_overwrite_policy_skip() {
        let ctrl = make_ctrl(OverwritePolicy::Skip, FallbackPolicy::Ask);
        assert_eq!(ctrl.overwrite_prompt("test.mkv"), "no");
    }

    #[test]
    fn test_overwrite_policy_ask_non_tty() {
        // In test environments, stderr is typically not a TTY
        let ctrl = make_ctrl(OverwritePolicy::Ask, FallbackPolicy::Ask);
        if !ctrl.is_tty {
            assert_eq!(ctrl.overwrite_prompt("test.mkv"), "no");
        }
    }

    // ── Fallback policy dispatch ───────────────────────────────

    #[test]
    fn test_fallback_policy_yes() {
        let ctrl = make_ctrl(OverwritePolicy::Ask, FallbackPolicy::Yes);
        assert_eq!(ctrl.fallback_prompt("test.mkv"), "yes");
    }

    #[test]
    fn test_fallback_policy_no() {
        let ctrl = make_ctrl(OverwritePolicy::Ask, FallbackPolicy::No);
        assert_eq!(ctrl.fallback_prompt("test.mkv"), "no");
    }

    #[test]
    fn test_fallback_policy_ask_non_tty() {
        let ctrl = make_ctrl(OverwritePolicy::Ask, FallbackPolicy::Ask);
        if !ctrl.is_tty {
            // Non-TTY default for fallback is "yes" (auto-fallback)
            assert_eq!(ctrl.fallback_prompt("test.mkv"), "yes");
        }
    }

    // ── Overwrite-always flag ──────────────────────────────────

    #[test]
    fn test_set_overwrite_always() {
        let ctrl = make_ctrl(OverwritePolicy::Ask, FallbackPolicy::Ask);
        assert!(!ctrl.overwrite_always());
        ctrl.set_overwrite_always();
        assert!(ctrl.overwrite_always());
    }

    #[test]
    fn only_the_no_policy_refuses_a_software_encoder() {
        let refused = |policy| make_ctrl(OverwritePolicy::Ask, policy).software_refused();
        assert!(refused(FallbackPolicy::No));
        assert!(!refused(FallbackPolicy::Yes));
        assert!(!refused(FallbackPolicy::Ask));
    }

    // ── HW fallback offered flag ───────────────────────────────

    #[test]
    fn test_set_hw_fallback_offered() {
        let ctrl = make_ctrl(OverwritePolicy::Ask, FallbackPolicy::Ask);
        assert!(!ctrl.hw_fallback_offered());
        ctrl.set_hw_fallback_offered();
        assert!(ctrl.hw_fallback_offered());
    }
}
