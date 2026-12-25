//! Tells a child process that is stuck from one that is slow.

use std::ffi::OsStr;
use std::time::{Duration, Instant, SystemTime};

/// How often a running child is looked at.
pub const TICK: Duration = Duration::from_millis(200);

/// The most one look adds to the idle time. A longer gap between two looks is
/// time the computer slept: on Windows `Instant` counts it.
const MAX_STEP: Duration = Duration::from_secs(1);

/// `HISTV_STALL_SECS` replaces every limit, for tests.
fn or_override(secs: u64) -> Duration {
    let set = std::env::var("HISTV_STALL_SECS")
        .ok()
        .and_then(|v| v.parse().ok());
    Duration::from_secs(set.unwrap_or(secs))
}

/// How long an encode may show no progress.
pub fn encode_limit() -> Duration {
    or_override(10 * 60)
}

/// How long any other tool may show no progress. Some say nothing until they
/// finish, so this has to cover a whole step over a large file.
pub fn helper_limit() -> Duration {
    or_override(60 * 60)
}

/// More than a stuck ffmpeg's progress lines add up to.
const WRITING: u64 = 1024 * 1024;

/// What a process has done so far.
#[derive(Clone, Copy, Default)]
pub struct Work {
    /// CPU time over all its threads.
    pub cpu: Duration,
    /// Bytes written; zero where that cannot be read.
    pub written: u64,
}

/// A running child to ask for its `Work`. Ask only while the child is held.
#[derive(Clone, Copy)]
pub struct Process(#[cfg(unix)] u32, #[cfg(windows)] isize);

impl Process {
    pub fn of(child: &tokio::process::Child) -> Option<Self> {
        #[cfg(unix)]
        return child.id().map(Process);
        #[cfg(windows)]
        return child.raw_handle().map(|h| Process(h as isize));
    }

    #[cfg(target_os = "linux")]
    fn work(self) -> Option<Work> {
        let proc = format!("/proc/{}", self.0);
        let stat = std::fs::read_to_string(format!("{proc}/stat")).ok()?;
        // The name, in brackets, can hold spaces: count from after it.
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
        let user: u64 = fields.next()?.parse().ok()?;
        let system: u64 = fields.next()?.parse().ok()?;
        let written = std::fs::read_to_string(format!("{proc}/io"))
            .ok()
            .and_then(|io| {
                io.lines()
                    .find_map(|l| l.strip_prefix("wchar: ")?.parse().ok())
            });
        Some(Work {
            // Linux reports these in hundredths of a second.
            cpu: Duration::from_millis((user + system) * 10),
            written: written.unwrap_or(0),
        })
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn work(self) -> Option<Work> {
        let out = std::process::Command::new("ps")
            .args(["-o", "time=", "-p", &self.0.to_string()])
            .output()
            .ok()?;
        // "[[hours:]minutes:]seconds.hundredths".
        let secs = String::from_utf8_lossy(&out.stdout)
            .trim()
            .split(':')
            .try_fold(0.0, |total, part| {
                Some(total * 60.0 + part.parse::<f64>().ok()?)
            })?;
        Some(Work {
            cpu: Duration::try_from_secs_f64(secs).ok()?,
            written: 0,
        })
    }

    #[cfg(windows)]
    fn work(self) -> Option<Work> {
        use std::os::windows::io::RawHandle;
        extern "system" {
            fn GetProcessTimes(
                process: RawHandle,
                creation: *mut u64,
                exit: *mut u64,
                kernel: *mut u64,
                user: *mut u64,
            ) -> i32;
            /// Fills an IO_COUNTERS: operations then bytes, each as read,
            /// write and other.
            fn GetProcessIoCounters(process: RawHandle, counters: *mut [u64; 6]) -> i32;
        }
        let handle = self.0 as RawHandle;
        let (mut creation, mut exit, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
        let mut io = [0u64; 6];
        // SAFETY: the handle is open while the child is held, and each pointer
        // is to a live value of the size written to it.
        let (timed, counted) = unsafe {
            (
                GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user),
                GetProcessIoCounters(handle, &mut io),
            )
        };
        (timed != 0).then(|| Work {
            // In units of 100 ns.
            cpu: Duration::from_nanos((kernel + user) * 100),
            written: if counted != 0 { io[4] } else { 0 },
        })
    }
}

/// The idle time of one child.
pub struct Watch {
    limit: Duration,
    idle: Duration,
    last: Instant,
    /// What the process had done halfway through the idle limit.
    then: Option<Work>,
}

impl Watch {
    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            idle: Duration::ZERO,
            last: Instant::now(),
            then: None,
        }
    }

    pub fn limit(&self) -> Duration {
        self.limit
    }

    /// Call every `TICK` or so, saying whether anything moved since the last
    /// call. True once `process` is stuck: idle for the limit, using next to
    /// no CPU and writing next to nothing. An encoder can spend far longer
    /// than the limit computing before it writes anything, and rewriting a
    /// large MP4 for fast start may not show in the file's size or time on
    /// every filesystem.
    pub fn stuck(&mut self, moved: bool, process: Option<Process>) -> bool {
        self.stuck_at(Instant::now(), moved, || process.and_then(Process::work))
    }

    fn stuck_at(&mut self, now: Instant, moved: bool, work: impl Fn() -> Option<Work>) -> bool {
        let step = now.saturating_duration_since(self.last).min(MAX_STEP);
        self.last = now;
        if moved {
            self.idle = Duration::ZERO;
            self.then = None;
            return false;
        }
        self.idle += step;
        if self.then.is_none() && self.idle >= self.limit / 2 {
            self.then = work();
        }
        if self.idle < self.limit {
            return false;
        }
        // Over the second half, a twentieth of one core or a megabyte.
        let working = self.then.zip(work()).is_some_and(|(then, now)| {
            now.cpu.saturating_sub(then.cpu) >= self.limit / 40
                || now.written.saturating_sub(then.written) >= WRITING
        });
        if working {
            self.idle = Duration::ZERO;
            self.then = None;
        }
        !working
    }

    /// Forget the time so far, as after a pause.
    pub fn restart(&mut self) {
        self.idle = Duration::ZERO;
        self.last = Instant::now();
        self.then = None;
    }
}

/// Size and time of change of each of `paths` that is a file.
pub type Written = Vec<Option<(u64, Option<SystemTime>)>>;

/// Looks at the files a command names, its outputs among them, so that a tool
/// which only writes files can be seen to move.
pub fn files<'a>(paths: impl Iterator<Item = &'a OsStr>) -> Box<dyn FnMut() -> bool + Send> {
    let paths: Vec<std::path::PathBuf> = paths.map(Into::into).collect();
    let read = move || -> Written {
        paths
            .iter()
            .map(|p| {
                let m = std::fs::metadata(p).ok().filter(|m| m.is_file())?;
                Some((m.len(), m.modified().ok()))
            })
            .collect()
    };
    let mut before = read();
    // True when a file changed since the last call.
    Box::new(move || {
        let now = read();
        let changed = now != before;
        before = now;
        changed
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(10);

    fn idle_until_stuck(cpu_per_tick: Duration, written_per_tick: u64) -> Option<u32> {
        let mut watch = Watch::new(LIMIT);
        let start = watch.last;
        let used = std::cell::Cell::new(Work::default());
        (1..=100).find(|&tick| {
            used.set(Work {
                cpu: cpu_per_tick * tick,
                written: written_per_tick * u64::from(tick),
            });
            let now = start + Duration::from_secs(1) * tick;
            watch.stuck_at(now, false, || Some(used.get()))
        })
    }

    #[test]
    fn an_idle_process_is_stuck_at_the_limit_and_a_working_one_is_not() {
        let millis = Duration::from_millis;
        assert_eq!(idle_until_stuck(Duration::ZERO, 0), Some(10));
        // Progress lines alone are not work.
        assert_eq!(idle_until_stuck(millis(1), 300), Some(10));
        assert_eq!(idle_until_stuck(millis(500), 0), None);
        assert_eq!(idle_until_stuck(Duration::ZERO, 1 << 20), None);
    }

    #[test]
    fn time_asleep_does_not_count_as_idle() {
        let mut watch = Watch::new(LIMIT);
        let woken = watch.last + Duration::from_secs(8 * 3600);
        assert!(!watch.stuck_at(woken, false, || None));
        assert_eq!(watch.idle, MAX_STEP);
    }

    #[test]
    fn movement_clears_the_idle_time() {
        let mut watch = Watch::new(Duration::from_secs(3));
        let start = watch.last;
        let mut stuck =
            |secs, moved| watch.stuck_at(start + Duration::from_secs(secs), moved, || None);
        assert!(!stuck(1, false));
        assert!(!stuck(2, false));
        assert!(!stuck(3, true));
        assert!(!stuck(4, false));
        assert!(!stuck(5, false));
        assert!(stuck(6, false));
    }
}
