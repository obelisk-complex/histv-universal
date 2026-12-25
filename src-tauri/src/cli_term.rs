//! The terminal on stderr: its width, whether it takes escape codes, and a
//! one-line progress bar that log lines can be printed above.

use std::io::Write;
use std::time::{Duration, Instant};

/// Widest the bar gets, in cells.
const BAR_WIDTH: usize = 40;
/// Shortest time between two redraws of the bar.
const MIN_REDRAW: Duration = Duration::from_millis(50);

/// Columns of the terminal on stderr; 80 when it does not say.
pub fn width() -> usize {
    imp::width().unwrap_or(80)
}

/// Turn on escape codes where that takes a call (Windows consoles). False
/// when the console cannot do them.
pub fn enable_ansi() -> bool {
    imp::enable_ansi()
}

/// Whether the terminal can redraw a line, which a progress bar needs. As in
/// indicatif, not when TERM is `dumb` or unset; a plain Windows console leaves
/// it unset, so it shows no bar.
pub fn can_show_bar() -> bool {
    std::env::var_os("TERM").is_some_and(|term| term != "dumb")
}

/// Whether to colour the bar: <https://no-color.org>, <https://bixense.com/clicolors/>.
fn colours(ansi: bool, var: impl Fn(&str) -> Option<String>) -> bool {
    if var("CLICOLOR_FORCE").is_some_and(|v| v != "0") {
        return true;
    }
    ansi && var("NO_COLOR").is_none() && var("CLICOLOR").is_none_or(|v| v != "0")
}

/// A progress bar on the last line of the terminal.
pub struct Bar {
    percent: f64,
    message: String,
    ansi: bool,
    colour: bool,
    drawn: Option<Instant>,
}

impl Bar {
    pub fn new() -> Self {
        let ansi = enable_ansi();
        Self {
            percent: 0.0,
            message: String::new(),
            ansi,
            colour: colours(ansi, |k| {
                std::env::var_os(k).map(|v| v.to_string_lossy().into_owned())
            }),
            drawn: None,
        }
    }

    pub fn update(&mut self, percent: f64, message: String) {
        self.percent = percent;
        self.set_message(message);
    }

    pub fn set_message(&mut self, message: String) {
        self.message = message;
        if self.drawn.is_none_or(|t| t.elapsed() >= MIN_REDRAW) {
            self.drawn = Some(Instant::now());
            write_err(&self.redraw(width()));
        }
    }

    /// Print a line above the bar.
    pub fn println(&self, line: &str) {
        let cols = width();
        write_err(&format!(
            "{}{line}\n{}",
            self.erase(cols),
            self.redraw(cols)
        ));
    }

    pub fn clear(&self) {
        write_err(&self.erase(width()));
    }

    fn erase(&self, cols: usize) -> String {
        if self.ansi {
            "\r\x1b[2K".into()
        } else {
            format!("\r{}\r", " ".repeat(cols.saturating_sub(1)))
        }
    }

    fn redraw(&self, cols: usize) -> String {
        // The last column stays free: writing there can wrap the line.
        let (line, used) = render(
            self.percent,
            &self.message,
            cols.saturating_sub(1),
            self.colour,
        );
        if self.ansi {
            format!("\r{line}\x1b[K")
        } else {
            let pad = " ".repeat(cols.saturating_sub(1 + used));
            format!("\r{line}{pad}")
        }
    }
}

fn write_err(text: &str) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(text.as_bytes());
    let _ = err.flush();
}

/// The bar in at most `room` columns, and the columns it takes.
fn render(percent: f64, message: &str, room: usize, colour: bool) -> (String, usize) {
    let tenths = (percent * 10.0).round().clamp(0.0, 1000.0) as usize;
    let cells = BAR_WIDTH.min(room.saturating_sub(2));
    let filled = tenths * cells / 1000;
    let (full, rest) = ("━".repeat(filled), "░".repeat(cells - filled));
    let tail: String = format!(" {:>3.0}%  {message}", tenths as f64 / 10.0)
        .chars()
        .take(room.saturating_sub(2 + cells))
        .collect();
    let used = 2 + cells + tail.chars().count();
    let line = if colour {
        format!("  \x1b[36m{full}\x1b[2m{rest}\x1b[0m{tail}")
    } else {
        format!("  {full}{rest}{tail}")
    };
    (line, used)
}

#[cfg(unix)]
mod imp {
    pub fn width() -> Option<usize> {
        // SAFETY: `size` is a plain struct the call fills in.
        let size = unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut size);
            size
        };
        (size.ws_row > 0 && size.ws_col > 0).then_some(size.ws_col.into())
    }

    pub fn enable_ansi() -> bool {
        true
    }
}

#[cfg(windows)]
mod imp {
    use std::os::windows::io::{AsRawHandle, RawHandle};

    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 4;

    /// Win32 `CONSOLE_SCREEN_BUFFER_INFO`, with its nested structs laid flat.
    #[repr(C)]
    #[derive(Default)]
    struct ScreenBufferInfo {
        size: [i16; 2],
        cursor: [i16; 2],
        attributes: u16,
        /// Left, top, right, bottom.
        window: [i16; 4],
        maximum: [i16; 2],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetConsoleScreenBufferInfo(console: RawHandle, info: *mut ScreenBufferInfo) -> i32;
        fn GetConsoleMode(console: RawHandle, mode: *mut u32) -> i32;
        fn SetConsoleMode(console: RawHandle, mode: u32) -> i32;
    }

    pub fn width() -> Option<usize> {
        let mut info = ScreenBufferInfo::default();
        // SAFETY: `info` is writable and laid out as the call expects; a
        // handle that is not a console makes it return 0.
        if unsafe { GetConsoleScreenBufferInfo(std::io::stderr().as_raw_handle(), &mut info) } == 0
        {
            return None;
        }
        let [left, _, right, _] = info.window;
        usize::try_from(i32::from(right) - i32::from(left) + 1).ok()
    }

    pub fn enable_ansi() -> bool {
        let console = std::io::stderr().as_raw_handle();
        let mut mode = 0;
        // SAFETY: `mode` is writable; the handle is this process's stderr.
        unsafe {
            // Not a console: a pipe to a terminal such as Git Bash's, which
            // reads escape codes itself.
            GetConsoleMode(console, &mut mode) == 0
                || SetConsoleMode(console, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    pub fn width() -> Option<usize> {
        None
    }

    pub fn enable_ansi() -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(filled: usize, tail: &str) -> String {
        format!("  {}{}{tail}", "━".repeat(filled), "░".repeat(40 - filled))
    }

    /// What indicatif 0.18.5 drew for the same values.
    #[test]
    fn the_bar_fills_with_the_percentage() {
        for (percent, filled, shown) in [
            (0.0, 0, "   0%"),
            (2.4, 0, "   2%"),
            (2.5, 1, "   2%"),
            (50.0, 20, "  50%"),
            (97.4, 38, "  97%"),
            (99.9, 39, " 100%"),
            (100.0, 40, " 100%"),
            (100.5, 40, " 100%"),
            (-1.0, 0, "   0%"),
            (f64::NAN, 0, "   0%"),
        ] {
            let (line, used) = render(percent, "00:01 / 00:02", 99, false);
            assert_eq!(line, bar(filled, &format!("{shown}  00:01 / 00:02")));
            assert_eq!(used, line.chars().count());
        }
    }

    #[test]
    fn the_bar_never_outgrows_the_terminal() {
        for room in 0..100 {
            let (line, used) = render(33.0, "00:01 / 00:02 (pass 1/2)", room, false);
            assert_eq!(used, line.chars().count());
            assert!(used <= room.max(2), "{room}: {line:?}");
        }
        assert_eq!(
            render(50.0, "00:01 / 00:02", 50, false).0,
            bar(20, "  50%  0")
        );
    }

    #[test]
    fn a_console_without_escape_codes_gets_none() {
        let bar = Bar {
            percent: 50.0,
            message: "x".into(),
            ansi: false,
            colour: false,
            drawn: None,
        };
        for text in [bar.redraw(80), bar.erase(80)] {
            assert!(!text.contains('\x1b'), "{text:?}");
            assert_eq!(text.trim_matches('\r').chars().count(), 79);
        }
    }

    #[test]
    fn colour_follows_the_environment() {
        let on = |ansi, vars: &[(&str, &str)]| {
            colours(ansi, |k| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            })
        };
        assert!(on(true, &[]));
        assert!(!on(false, &[]));
        assert!(!on(true, &[("NO_COLOR", "")]));
        assert!(!on(true, &[("CLICOLOR", "0")]));
        assert!(on(false, &[("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")]));
        assert!(on(true, &[("CLICOLOR_FORCE", "0")]));
    }
}
