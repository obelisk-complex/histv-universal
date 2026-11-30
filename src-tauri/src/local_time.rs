//! Local wall-clock time for log file names and log headers.
//!
//! Replaces `chrono::Local::now().format(..)`: HISTV needs only the six
//! calendar fields and two fixed layouts, so this reads the system zone
//! directly (`localtime_r` on Unix, `GetLocalTime` on Windows).
//!
//! `now()` never panics. When the platform cannot give a local time (Unix
//! `localtime_r` returns NULL) it uses the UTC fields of the same instant.

/// Calendar fields of one local instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Local {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

impl Local {
    /// `YYYYMMDD_HHMMSS`, for file names.
    pub fn compact(&self) -> String {
        format!(
            "{:04}{:02}{:02}_{:02}{:02}{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// `YYYY-MM-DD HH:MM:SS`, for log headers.
    pub fn log_stamp(&self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// Current local time.
pub fn now() -> Local {
    imp::now()
}

/// Calendar fields of a Unix timestamp in UTC (proleptic Gregorian calendar).
fn utc_fields(secs: i64) -> Local {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Days since 0000-03-01 (Hinnant's civil-from-days).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    Local {
        year: year as i32,
        month: month as u32,
        day: day as u32,
        hour: (rem / 3_600) as u32,
        minute: (rem % 3_600 / 60) as u32,
        second: (rem % 60) as u32,
    }
}

#[cfg(unix)]
mod imp {
    use super::{utc_fields, Local};

    extern "C" {
        // libc has no Unix binding for tzset.
        fn tzset();
    }

    pub fn now() -> Local {
        // SAFETY: `time` accepts NULL; `tzset` takes no arguments; `localtime_r`
        // writes only into the `tm` we own and reads the `time_t` we own. `tm`
        // is plain data, so an all-zero value is valid.
        unsafe {
            let t: libc::time_t = libc::time(std::ptr::null_mut());
            // localtime_r is not required to re-read TZ after first use.
            tzset();
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&t, &mut tm).is_null() {
                return utc_fields(t as i64);
            }
            Local {
                year: tm.tm_year.saturating_add(1900),
                month: tm.tm_mon.wrapping_add(1) as u32,
                day: tm.tm_mday as u32,
                hour: tm.tm_hour as u32,
                minute: tm.tm_min as u32,
                second: tm.tm_sec as u32,
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::Local;

    /// Win32 `SYSTEMTIME`.
    #[repr(C)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocalTime(lp_system_time: *mut SystemTime);
    }

    pub fn now() -> Local {
        let mut st = SystemTime {
            year: 0,
            month: 0,
            day_of_week: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            milliseconds: 0,
        };
        // SAFETY: `st` is a valid, writable SYSTEMTIME.
        unsafe { GetLocalTime(&mut st) };
        Local {
            year: i32::from(st.year),
            month: u32::from(st.month),
            day: u32::from(st.day),
            hour: u32::from(st.hour),
            minute: u32::from(st.minute),
            second: u32::from(st.second),
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::{utc_fields, Local};

    pub fn now() -> Local {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        utc_fields(secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, Timelike};
    use std::path::Path;
    use std::process::Command;

    const CHILD_TEST: &str = "local_time::tests::child";
    const MODE_VAR: &str = "HISTV_LOCAL_TIME_CHILD";

    fn fields(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> Local {
        Local {
            year,
            month,
            day,
            hour,
            minute,
            second,
        }
    }

    #[test]
    fn compact_pads_every_field() {
        assert_eq!(fields(2026, 1, 2, 3, 4, 5).compact(), "20260102_030405");
        assert_eq!(
            fields(2026, 11, 29, 23, 59, 58).compact(),
            "20261129_235958"
        );
        assert_eq!(fields(5, 1, 1, 0, 0, 0).compact(), "00050101_000000");
    }

    #[test]
    fn log_stamp_pads_every_field() {
        assert_eq!(
            fields(2026, 1, 2, 3, 4, 5).log_stamp(),
            "2026-01-02 03:04:05"
        );
        assert_eq!(
            fields(2026, 11, 29, 23, 59, 58).log_stamp(),
            "2026-11-29 23:59:58"
        );
        assert_eq!(fields(5, 1, 1, 0, 0, 0).log_stamp(), "0005-01-01 00:00:00");
    }

    #[test]
    fn utc_fields_known_instants() {
        assert_eq!(utc_fields(0), fields(1970, 1, 1, 0, 0, 0));
        assert_eq!(utc_fields(86_399), fields(1970, 1, 1, 23, 59, 59));
        // 2000-02-29 (leap day in a divisible-by-400 year)
        assert_eq!(utc_fields(951_782_400), fields(2000, 2, 29, 0, 0, 0));
        assert_eq!(utc_fields(951_868_800), fields(2000, 3, 1, 0, 0, 0));
        // 2100 is not a leap year
        assert_eq!(utc_fields(4_107_542_399), fields(2100, 2, 28, 23, 59, 59));
        assert_eq!(utc_fields(4_107_542_400), fields(2100, 3, 1, 0, 0, 0));
        assert_eq!(utc_fields(1_700_000_000), fields(2023, 11, 14, 22, 13, 20));
        // Before the epoch
        assert_eq!(utc_fields(-1), fields(1969, 12, 31, 23, 59, 59));
        assert_eq!(utc_fields(-86_400 * 365), fields(1969, 1, 1, 0, 0, 0));
    }

    // ---- Child-process tests -------------------------------------------
    //
    // `now()` reads TZ through the C library, so each TZ value runs in a
    // fresh process of this test binary. The parent sets TZ on the child;
    // no test calls set_var. `child` does nothing unless MODE_VAR is set.

    fn chrono_fields() -> Local {
        let c = chrono::Local::now();
        Local {
            year: c.year(),
            month: c.month(),
            day: c.day(),
            hour: c.hour(),
            minute: c.minute(),
            second: c.second(),
        }
    }

    #[cfg(unix)]
    fn libc_utc_fields() -> Local {
        // SAFETY: gmtime_r writes only into the tm we own; zeroed tm is valid.
        unsafe {
            let t = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            assert!(!libc::gmtime_r(&t, &mut tm).is_null());
            Local {
                year: tm.tm_year + 1900,
                month: (tm.tm_mon + 1) as u32,
                day: tm.tm_mday as u32,
                hour: tm.tm_hour as u32,
                minute: tm.tm_min as u32,
                second: tm.tm_sec as u32,
            }
        }
    }

    #[test]
    fn child() {
        let Ok(mode) = std::env::var(MODE_VAR) else {
            return;
        };
        // Two attempts: the clocks are read a few microseconds apart and may
        // straddle a second boundary.
        for attempt in 0..2 {
            let (ours, theirs) = match mode.as_str() {
                "parity" => {
                    let theirs = chrono_fields();
                    (now(), theirs)
                }
                #[cfg(unix)]
                "utc" => {
                    let theirs = libc_utc_fields();
                    (now(), theirs)
                }
                other => panic!("unknown mode {other}"),
            };
            eprintln!(
                "TZ={:?} mode={mode} ours={} reference={}",
                std::env::var("TZ").ok(),
                ours.log_stamp(),
                theirs.log_stamp()
            );
            if ours == theirs {
                return;
            }
            assert!(attempt == 0, "mismatch on both attempts");
        }
    }

    /// Re-run this binary on `child` with `TZ` set (or removed) and `mode`.
    fn run_child(mode: &str, tz: Option<&str>) {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", CHILD_TEST, "--nocapture", "--test-threads=1"])
            .env(MODE_VAR, mode);
        match tz {
            Some(v) => cmd.env("TZ", v),
            None => cmd.env_remove("TZ"),
        };
        let out = cmd.output().expect("spawn test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "child failed (mode={mode}, TZ={tz:?})\n{stdout}\n{stderr}"
        );
        // A filter that matches nothing also exits 0.
        assert!(
            stdout.contains("1 passed") && stderr.contains("TZ="),
            "child did not run (mode={mode}, TZ={tz:?})\n{stdout}\n{stderr}"
        );
        eprintln!("{stderr}");
    }

    #[test]
    fn parity_with_chrono_across_tz_values() {
        let cases: [Option<&str>; 7] = [
            None,
            Some("UTC"),
            Some("Australia/Lord_Howe"),
            Some("America/New_York"),
            Some(":America/New_York"),
            Some("EST5EDT"),
            Some(""),
        ];
        for tz in cases {
            run_child("parity", tz);
        }
    }

    #[cfg(unix)]
    #[test]
    fn malformed_tz_gives_utc_fields() {
        run_child("utc", Some("Invalid/Zone"));
    }

    // ---- TZ guard ------------------------------------------------------
    //
    // localtime_r and tzset read TZ through getenv, which does not take
    // Rust's environment lock. Nothing in the crate may change TZ at run time.

    fn mutates_tz(text: &str) -> bool {
        let needles = [
            concat!("set_", "var(\"TZ\""),
            concat!("remove_", "var(\"TZ\""),
        ];
        needles.iter().any(|n| text.contains(n))
    }

    fn scan(dir: &Path, files: &mut usize, hits: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                scan(&path, files, hits);
            } else if path.extension().is_some_and(|e| e == "rs") {
                *files += 1;
                if mutates_tz(&std::fs::read_to_string(&path).unwrap()) {
                    hits.push(path.display().to_string());
                }
            }
        }
    }

    #[test]
    fn guard_detects_tz_mutation() {
        assert!(mutates_tz(concat!(
            "std::env::set_",
            "var(\"TZ\", \"UTC\")"
        )));
        assert!(mutates_tz(concat!("env::remove_", "var(\"TZ\")")));
        assert!(!mutates_tz("std::env::set_var(\"HISTV_TMP\", \"x\")"));
    }

    #[test]
    fn no_code_changes_tz_at_run_time() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (mut files, mut hits) = (0, Vec::new());
        for sub in ["src", "tests"] {
            let dir = root.join(sub);
            if dir.is_dir() {
                scan(&dir, &mut files, &mut hits);
            }
        }
        assert!(files > 10, "guard scanned only {files} files");
        assert!(hits.is_empty(), "TZ is changed at run time in: {hits:?}");
    }
}
