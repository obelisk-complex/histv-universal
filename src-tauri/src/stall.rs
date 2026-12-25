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
    /// The process's CPU time halfway through the idle limit.
    cpu_then: Option<Duration>,
}

impl Stall {
    pub fn new(limit: Duration, now: Instant) -> Self {
        Stall {
            limit,
            idle: Duration::ZERO,
            looked: now,
            cpu_then: None,
        }
    }

    /// Progress was made, or the time since the last look does not count.
    pub fn reset(&mut self, now: Instant) {
        *self = Stall::new(self.limit, now);
    }

    /// Call often while nothing has moved. True once the process is stuck:
    /// idle for the limit and using next to no CPU. An encoder can spend far
    /// longer than the limit computing before it writes anything.
    pub fn is_stuck(&mut self, now: Instant, cpu: impl Fn() -> Option<Duration>) -> bool {
        self.idle += now.duration_since(self.looked).min(LONGEST_TICK);
        self.looked = now;
        if self.cpu_then.is_none() && self.idle >= self.limit / 2 {
            self.cpu_then = cpu();
        }
        if self.idle < self.limit {
            return false;
        }
        // A twentieth of one core over the second half.
        let working = self
            .cpu_then
            .zip(cpu())
            .is_some_and(|(then, now)| now.saturating_sub(then) >= self.limit / 40);
        if working {
            self.reset(now);
        }
        !working
    }
}

/// The CPU time `child` has used, over all its threads.
#[cfg(target_os = "linux")]
pub fn cpu_time(child: &tokio::process::Child) -> Option<Duration> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id()?)).ok()?;
    // The name, in brackets, can hold spaces: count from after it.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let user: u64 = fields.next()?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    // Linux reports these in hundredths of a second.
    Some(Duration::from_millis((user + system) * 10))
}

#[cfg(all(unix, not(target_os = "linux")))]
pub fn cpu_time(child: &tokio::process::Child) -> Option<Duration> {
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
    Duration::try_from_secs_f64(secs).ok()
}

#[cfg(windows)]
pub fn cpu_time(child: &tokio::process::Child) -> Option<Duration> {
    extern "system" {
        fn GetProcessTimes(
            process: std::os::windows::io::RawHandle,
            creation: *mut u64,
            exit: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
    }
    let handle = child.raw_handle()?;
    let (mut creation, mut exit, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: the handle is open while `child` is borrowed, and each pointer is
    // to a live u64, the size of the FILETIME written to it.
    let ok = unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    // In units of 100 ns.
    (ok != 0).then(|| Duration::from_nanos((kernel + user) * 100))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(10);

    fn idle_until_stuck(cpu_per_tick: Duration) -> Option<u32> {
        let start = Instant::now();
        let mut stall = Stall::new(LIMIT, start);
        let used = std::cell::Cell::new(Duration::ZERO);
        (1..=100).find(|&tick| {
            used.set(cpu_per_tick * tick);
            stall.is_stuck(start + Duration::from_secs(1) * tick, || Some(used.get()))
        })
    }

    #[test]
    fn an_idle_process_is_stuck_at_the_limit_and_a_computing_one_is_not() {
        assert_eq!(idle_until_stuck(Duration::ZERO), Some(10));
        assert_eq!(idle_until_stuck(Duration::from_millis(1)), Some(10));
        assert_eq!(idle_until_stuck(Duration::from_millis(500)), None);
    }

    #[test]
    fn time_asleep_does_not_count_as_idle() {
        let start = Instant::now();
        let mut stall = Stall::new(LIMIT, start);
        let woken = start + Duration::from_secs(8 * 3600);
        assert!(!stall.is_stuck(woken, || None));
    }
}
