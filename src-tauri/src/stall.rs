//! Tells an ffmpeg that is stuck from one that is slow.

use std::time::{Duration, Instant};

/// The most one look can add to the idle time. A longer gap means the machine
/// was asleep, which Windows counts and ffmpeg could not work through.
const LONGEST_TICK: Duration = Duration::from_secs(1);

/// How long an encode has shown no progress.
pub struct Stall {
    limit: Duration,
    idle: Duration,
    looked: Instant,
    /// What the process had done halfway through the idle limit.
    then: Option<Work>,
}

impl Stall {
    pub fn new(limit: Duration, now: Instant) -> Self {
        Stall {
            limit,
            idle: Duration::ZERO,
            looked: now,
            then: None,
        }
    }

    /// Progress was made, or the time since the last look does not count.
    pub fn reset(&mut self, now: Instant) {
        *self = Stall::new(self.limit, now);
    }

    /// Call often while nothing has moved. True once the process is stuck:
    /// idle for the limit, using next to no CPU and writing next to nothing.
    /// An encoder can spend far longer than the limit computing before it
    /// writes anything, and rewriting a large MP4 for fast start may not show
    /// in the file's size or time on every filesystem.
    pub fn is_stuck(&mut self, now: Instant, work: impl Fn() -> Option<Work>) -> bool {
        self.idle += now.duration_since(self.looked).min(LONGEST_TICK);
        self.looked = now;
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
            self.reset(now);
        }
        !working
    }
}

/// What a process has done so far.
#[derive(Clone, Copy, Default)]
pub struct Work {
    /// CPU time over all its threads.
    pub cpu: Duration,
    /// Bytes written; zero where that cannot be read.
    pub written: u64,
}

/// More than a stuck ffmpeg's progress lines add up to.
const WRITING: u64 = 1024 * 1024;

#[cfg(target_os = "linux")]
pub fn work(child: &tokio::process::Child) -> Option<Work> {
    let proc = format!("/proc/{}", child.id()?);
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
pub fn work(child: &tokio::process::Child) -> Option<Work> {
    let out = std::process::Command::new("ps")
        .args(["-o", "time=", "-p", &child.id()?.to_string()])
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
pub fn work(child: &tokio::process::Child) -> Option<Work> {
    use std::os::windows::io::RawHandle;
    extern "system" {
        fn GetProcessTimes(
            process: RawHandle,
            creation: *mut u64,
            exit: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
        /// Fills an IO_COUNTERS: operations then bytes, each as read, write
        /// and other.
        fn GetProcessIoCounters(process: RawHandle, counters: *mut [u64; 6]) -> i32;
    }
    let handle = child.raw_handle()?;
    let (mut creation, mut exit, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
    let mut io = [0u64; 6];
    // SAFETY: the handle is open while `child` is borrowed, and each pointer is
    // to a live value of the size written to it.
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

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(10);

    fn idle_until_stuck(cpu_per_tick: Duration, written_per_tick: u64) -> Option<u32> {
        let start = Instant::now();
        let mut stall = Stall::new(LIMIT, start);
        let used = std::cell::Cell::new(Work::default());
        (1..=100).find(|&tick| {
            used.set(Work {
                cpu: cpu_per_tick * tick,
                written: written_per_tick * u64::from(tick),
            });
            stall.is_stuck(start + Duration::from_secs(1) * tick, || Some(used.get()))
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
        let start = Instant::now();
        let mut stall = Stall::new(LIMIT, start);
        let woken = start + Duration::from_secs(8 * 3600);
        assert!(!stall.is_stuck(woken, || None));
    }
}
