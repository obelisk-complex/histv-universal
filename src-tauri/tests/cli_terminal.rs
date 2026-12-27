//! The CLI on a real terminal: progress bar, live queue table and Ctrl+C.
//! Runs histv-cli on a pseudo-terminal and replays its output on a small
//! screen, so the checks are about what a person sees.

#![cfg(all(unix, feature = "cli"))]

mod common;

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// Enough of a terminal for what the CLI prints.
struct Screen {
    cols: usize,
    rows: Vec<Vec<char>>,
    row: usize,
    col: usize,
}

impl Screen {
    fn put(&mut self, c: char) {
        if self.col == self.cols {
            self.col = 0;
            self.row += 1;
        }
        while self.rows.len() <= self.row {
            self.rows.push(Vec::new());
        }
        let line = &mut self.rows[self.row];
        while line.len() <= self.col {
            line.push(' ');
        }
        line[self.col] = c;
        self.col += 1;
    }

    fn feed(&mut self, text: &str) {
        let mut it = text.chars().peekable();
        while let Some(c) = it.next() {
            match c {
                '\r' => self.col = 0,
                '\n' => self.row += 1,
                '\x1b' if it.peek() == Some(&'[') => {
                    it.next();
                    let mut arg = String::new();
                    let end = loop {
                        match it.next() {
                            Some(c) if c.is_ascii_alphabetic() => break c,
                            Some(c) => arg.push(c),
                            None => return,
                        }
                    };
                    match end {
                        'A' => self.row = self.row.saturating_sub(arg.parse().unwrap_or(1)),
                        'K' => {
                            if let Some(line) = self.rows.get_mut(self.row) {
                                if arg == "2" {
                                    line.clear();
                                } else {
                                    line.truncate(self.col);
                                }
                            }
                        }
                        'm' => {}
                        other => panic!("escape {other:?} is not handled"),
                    }
                }
                c => self.put(c),
            }
        }
    }

    fn lines(&self) -> Vec<String> {
        self.rows
            .iter()
            .map(|l| l.iter().collect::<String>().trim_end().to_string())
            .collect()
    }
}

/// The lines on a `cols`-wide screen after `text`.
fn screen(text: &str, cols: u16) -> Vec<String> {
    let mut s = Screen {
        cols: cols.into(),
        rows: vec![],
        row: 0,
        col: 0,
    };
    s.feed(text);
    s.lines()
}

struct Session {
    child: Child,
    master: File,
    out: Vec<u8>,
    _home: tempfile::TempDir,
}

impl Session {
    /// Start histv-cli with the pseudo-terminal as its controlling terminal.
    fn start(
        cols: u16,
        env: &[(&str, Option<&str>)],
        args: &[&str],
        sources: &[PathBuf],
    ) -> Session {
        let home = tempfile::tempdir().unwrap();
        let (mut master, mut slave) = (-1, -1);
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        size.ws_col = cols;
        size.ws_row = if cols == 0 { 0 } else { 40 };
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size, // macOS takes it as mutable
            )
        };
        assert_eq!(rc, 0, "openpty");
        let (master, slave) = unsafe { (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        unsafe {
            let flags = libc::fcntl(master.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_histv-cli"));
        cmd.env("XDG_CACHE_HOME", env!("CARGO_TARGET_TMPDIR"))
            .args(args)
            .arg("--output")
            .arg(home.path().join("out"))
            .args(sources)
            .env("HOME", home.path())
            .env("XDG_DATA_HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR")
            .env_remove("CLICOLOR_FORCE")
            .current_dir(home.path())
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        for (name, value) in env {
            match value {
                Some(value) => cmd.env(name, value),
                None => cmd.env_remove(name),
            };
        }
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        Session {
            child,
            master,
            out: Vec::new(),
            _home: home,
        }
    }

    fn read(&mut self) {
        let mut buf = [0u8; 65536];
        while let Ok(n @ 1..) = self.master.read(&mut buf) {
            self.out.extend_from_slice(&buf[..n]);
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }

    fn wait_for(&mut self, what: &str, seen: impl Fn(&str) -> bool) {
        let end = Instant::now() + Duration::from_secs(120);
        loop {
            self.read();
            if seen(&self.text()) {
                return;
            }
            assert!(
                Instant::now() < end && self.child.try_wait().unwrap().is_none(),
                "never saw {what}:\n{}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn ctrl_c(&mut self) {
        self.master.write_all(b"\x03").unwrap();
    }

    /// Everything printed, once the program has ended.
    fn finish(mut self) -> String {
        let end = Instant::now() + Duration::from_secs(120);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < end, "did not end:\n{}", self.text());
            self.read();
            std::thread::sleep(Duration::from_millis(5));
        }
        self.read();
        self.text()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `n` sources that take a while to encode in software.
fn sources(dir: &Path, n: usize, secs: u32) -> Vec<PathBuf> {
    let first = common::create_test_source(dir, secs).expect("fixture");
    (0..n)
        .map(|i| {
            let p = dir.join(format!("clip{i}.mkv"));
            std::fs::copy(&first, &p).unwrap();
            p
        })
        .collect()
}

const ENCODE: &[&str] = &["--encoder", "libx265", "--bitrate", "0.1"];

fn is_bar(line: &str) -> bool {
    line.contains('━') || line.contains('░')
}

/// Filled cells, empty cells and the text after the bar.
fn split_bar(line: &str) -> (usize, usize, String) {
    let filled = line.matches('━').count();
    let empty = line.matches('░').count();
    let rest = line.trim_start_matches([' ', '━', '░']).to_string();
    (filled, empty, rest)
}

#[test]
fn verbose_mode_shows_one_bar_below_the_log_and_removes_it() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = sources(dir.path(), 1, 20);
    let args = [ENCODE, &["--log-level", "verbose", "--delete-source"]].concat();
    let text = Session::start(100, &[], &args, &src).finish();
    let mut bars = Vec::new();
    // Replay every prefix that ends in a carriage return: each state was on screen.
    for (i, _) in text.match_indices('\r') {
        let now: Vec<_> = screen(&text[..i], 100)
            .into_iter()
            .filter(|l| is_bar(l))
            .collect();
        assert!(now.len() <= 1, "two bars at once: {now:?}");
        bars.extend(now);
    }
    for part in [" / ", "Checking the"] {
        assert!(
            bars.iter().any(|b| b.contains(part)),
            "no {part:?}: {bars:?}"
        );
    }
    for bar in &bars {
        let (filled, empty, rest) = split_bar(bar);
        assert_eq!(filled + empty, 40, "{bar:?}");
        let (pct, times) = rest.split_once('%').unwrap_or_else(|| panic!("{bar:?}"));
        let pct: usize = pct.trim().parse().unwrap();
        assert!(filled.abs_diff(pct * 40 / 100) <= 1, "{bar:?}");
        let times = times.trim();
        assert!(
            times.is_empty() || times.contains(" / ") || times.ends_with(char::is_alphabetic),
            "{bar:?}"
        );
    }
    assert!(text.contains("\x1b[36m"), "the filled part is cyan");

    let lines = screen(&text, 100);
    assert!(!lines.iter().any(|l| is_bar(l)), "{lines:#?}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("Batch complete. Done: 1")),
        "{lines:#?}"
    );
}

#[test]
fn no_color_keeps_the_bar_and_drops_its_colour() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = sources(dir.path(), 1, 5);
    let args = [ENCODE, &["--log-level", "verbose"]].concat();
    let s = Session::start(100, &[("NO_COLOR", Some("1"))], &args, &src);
    let all = s.finish();
    let at = all.find(['━', '░']).expect("a bar");
    let line = &all[at..all[at..].find('%').unwrap() + at];
    assert!(!line.contains('\x1b'), "{line:?}");
}

#[test]
fn a_terminal_that_cannot_redraw_a_line_gets_no_bar() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // Deleting the source has the output checked, which has a bar too.
    let args = [ENCODE, &["--log-level", "verbose", "--delete-source"]].concat();
    for term in [Some("dumb"), None] {
        let src = sources(dir.path(), 1, 5);
        let all = Session::start(100, &[("TERM", term)], &args, &src).finish();
        assert!(!all.contains(['━', '░']), "TERM={term:?}: {all}");
        assert!(all.contains("Checking the output against"), "{all}");
        assert!(all.contains("Batch complete. Done: 1"), "{all}");
    }
}

/// Width of the rule under the table header: the terminal width less two.
fn rule_width(cols: u16) -> usize {
    let dir = tempfile::tempdir().unwrap();
    let src = sources(dir.path(), 1, 1);
    let s = Session::start(cols, &[], ENCODE, &src);
    let all = s.finish();
    let table = all.find("Queue [").expect("the table");
    let start = table + all[table..].find("----------").expect("the table's rule");
    all[start..].chars().take_while(|c| *c == '-').count()
}

#[test]
fn the_live_table_follows_the_terminal_width() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    assert_eq!(rule_width(133), 131);
    assert_eq!(rule_width(40), 58, "never narrower than 60");
    assert_eq!(rule_width(0), 78, "80 when the terminal gives no size");
}

fn encoding_started(text: &str) -> bool {
    screen(text, 200)
        .iter()
        .any(|l| is_bar(l) && split_bar(l).0 > 0)
}

#[test]
fn ctrl_c_once_stops_the_file_and_the_batch_goes_on() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut src = sources(dir.path(), 1, 60);
    src.extend(
        sources(
            &{
                let d = dir.path().join("short");
                std::fs::create_dir(&d).unwrap();
                d
            },
            1,
            1,
        )
        .into_iter()
        .map(|p| {
            let to = p.with_file_name("short.mkv");
            std::fs::rename(&p, &to).unwrap();
            to
        }),
    );
    let mut s = Session::start(200, &[], ENCODE, &src);
    s.wait_for("progress", encoding_started);
    s.ctrl_c();
    s.wait_for("the notice", |t| {
        t.contains("Cancelling current file (press Ctrl+C again to cancel batch)...")
    });
    let all = s.finish();
    assert!(!all.contains("Cancelling batch..."), "{all}");
    assert!(all.contains("Batch complete. Done: 1"), "{all}");
    assert!(src.iter().all(|p| p.exists()));
}

#[test]
fn ctrl_c_twice_stops_the_batch() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = sources(dir.path(), 3, 60);
    let mut s = Session::start(200, &[], ENCODE, &src);
    s.wait_for("progress", encoding_started);
    s.ctrl_c();
    s.wait_for("the first notice", |t| {
        t.contains("Cancelling current file")
    });
    s.ctrl_c();
    s.wait_for("the second notice", |t| t.contains("Cancelling batch..."));
    let all = s.finish();
    assert!(all.contains("Batch complete. Done: 0"), "{all}");
    assert!(src.iter().all(|p| p.exists()));
}
