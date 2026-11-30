//! Desktop notifications reach a D-Bus session bus (Linux only).
//!
//! The Tauri notification plugin hands every toast to `notify-rust`, which
//! sends an `org.freedesktop.Notifications.Notify` call. This test replays the
//! builder sequence of `tauri-plugin-notification 2.3.3` (`desktop.rs`,
//! `imp::Notification::show`) against a private bus, records the call with
//! `dbus-monitor` and compares it with `notify_dbus.golden`. It pins the
//! library path, not the plugin glue.
//!
//! Safety: the test never touches the user's session bus.
//! - It does nothing unless `HISTV_BUS_TEST=1`.
//! - It fails closed when `DBUS_SESSION_BUS_ADDRESS` is already set in its own
//!   environment, or when `dbus-daemon` / `dbus-monitor` is missing.
//! - It starts its own `dbus-daemon` from a generated config (session type, no
//!   service directories, so nothing can be bus-activated) on a socket in a
//!   temporary directory.
//! - The replay runs in a child process with a cleared environment that holds
//!   only the private bus address, so no real display or session variable
//!   reaches it.
//!
//! Regenerate the golden file with `HISTV_BUS_UPDATE_GOLDEN=1`.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const ENABLE: &str = "HISTV_BUS_TEST";
const UPDATE: &str = "HISTV_BUS_UPDATE_GOLDEN";
const CHILD_SCENARIO: &str = "HISTV_NOTIFY_SCENARIO";
const CHILD_BUS_DIR: &str = "HISTV_NOTIFY_BUS_DIR";
const BUS_ENV: &str = "DBUS_SESSION_BUS_ADDRESS";
const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/notify_dbus.golden");
const WAIT: Duration = Duration::from_secs(30);

// What src/js/app.js sends (title and body, no icon, no sound): the plugin
// falls back to `auto_icon()`.
const HISTV_TITLE: &str = "Honey, I Shrunk The Vids";
const HISTV_BODY: &str = "Batch complete: 3 done, 0 failed";

/// Replays the plugin's call sequence for one scenario.
fn replay(scenario: &str) {
    let mut n = notify_rust::Notification::new();
    // Plugin order: body, summary, icon or auto_icon, sound_name.
    n.body(HISTV_BODY);
    n.summary(HISTV_TITLE);
    match scenario {
        "histv" => {
            n.auto_icon();
        }
        "icon_and_sound" => {
            n.icon("histv-icon");
            n.sound_name("message-new-instant");
        }
        other => panic!("unknown scenario {other}"),
    }
    // Blocks until the bus answers or fails; the parent kills this process
    // once the call has been recorded.
    match n.show() {
        Ok(_) => eprintln!("child: show() returned Ok"),
        Err(e) => eprintln!("child: show() returned Err: {e}"),
    }
}

/// Child half. A no-op unless the parent started this process for a scenario.
#[test]
fn replay_child() {
    let Ok(scenario) = std::env::var(CHILD_SCENARIO) else {
        return;
    };
    let dir = std::env::var(CHILD_BUS_DIR).expect("child: bus dir missing");
    let addr = std::env::var(BUS_ENV).expect("child: bus address missing");
    assert!(
        addr.starts_with(&format!("unix:path={dir}/")),
        "child refuses to run against {addr}"
    );
    replay(&scenario);
}

/// A private bus plus a recorder; everything is killed and removed on drop.
struct Bus {
    dir: PathBuf,
    addr: String,
    daemon: Child,
    monitor: Child,
    lines: Receiver<String>,
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.monitor.kill();
        let _ = self.monitor.wait();
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn clean(cmd: &mut Command, home: &Path) {
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/local/bin")
        .env("HOME", home);
}

impl Bus {
    fn start(tag: &str) -> Bus {
        assert!(
            std::env::var_os(BUS_ENV).is_none(),
            "{BUS_ENV} is set in the test environment; refusing to run next to a real session bus"
        );
        let dir = std::env::temp_dir().join(format!("histv-bus-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create bus dir");
        let socket = dir.join("bus");
        assert!(
            socket.as_os_str().len() < 100,
            "socket path too long for AF_UNIX: {}",
            socket.display()
        );
        let conf = dir.join("session.conf");
        std::fs::write(
            &conf,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                socket.display()
            ),
        )
        .expect("write bus config");

        let mut cmd = Command::new("dbus-daemon");
        clean(&mut cmd, &dir);
        let mut daemon = cmd
            .arg(format!("--config-file={}", conf.display()))
            .arg("--nofork")
            .arg("--print-address")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("dbus-daemon missing: install the dbus package");
        let mut first = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut first)
            .expect("read daemon address");
        let addr = first.trim().to_string();
        assert!(
            addr.starts_with(&format!("unix:path={}", socket.display())),
            "unexpected bus address {addr:?}"
        );

        let mut cmd = Command::new("dbus-monitor");
        clean(&mut cmd, &dir);
        let mut monitor = cmd
            .arg("--address")
            .arg(&addr)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("dbus-monitor missing: install the dbus package");
        let out = monitor.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let bus = Bus {
            dir,
            addr,
            daemon,
            monitor,
            lines,
        };
        // The monitor's own NameAcquired signal is the first thing it prints.
        bus.wait_for(|l| l.contains("member=NameAcquired"));
        bus
    }

    /// Reads recorder lines until `hit` matches one; returns that line.
    fn wait_for(&self, hit: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) if hit(&line) => return line,
                Ok(_) => {}
                Err(_) => panic!("recorder saw nothing matching within {WAIT:?}"),
            }
        }
    }

    /// Starts the replay child and returns the lines of the recorded `Notify`
    /// call (the arguments only, header excluded).
    fn record_notify(&self, scenario: &str) -> Vec<String> {
        let exe = std::env::current_exe().expect("current_exe");
        let mut cmd = Command::new(exe);
        clean(&mut cmd, &self.dir);
        let mut child = cmd
            .args(["--exact", "replay_child", "--nocapture", "--test-threads=1"])
            .env(BUS_ENV, &self.addr)
            .env(CHILD_BUS_DIR, &self.dir)
            .env(CHILD_SCENARIO, scenario)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn replay child");

        self.wait_for(|l| {
            l.starts_with("method call")
                && l.contains("destination=org.freedesktop.Notifications")
                && l.contains("member=Notify")
        });
        // Top-level arguments sit at three spaces; the last one is the int32
        // expire_timeout. Nested values are indented deeper.
        let mut args = Vec::new();
        loop {
            let line = self.wait_for(|_| true);
            let last = line.starts_with("   int32 ");
            args.push(line);
            if last {
                break;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        args
    }
}

/// One `Notify` call, as `dbus-monitor` prints it.
struct Notify {
    app_name: String,
    replaces_id: String,
    icon: String,
    summary: String,
    body: String,
    actions: Vec<String>,
    hints: Vec<String>,
    timeout: String,
}

fn unquote(v: &str) -> String {
    v.strip_prefix("string \"")
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or_else(|| panic!("not a string: {v}"))
        .to_string()
}

fn parse(args: &[String]) -> Notify {
    // Group lines by top-level argument.
    let mut groups: Vec<Vec<&str>> = Vec::new();
    for l in args {
        // An array's closing bracket also sits at three spaces.
        if l.starts_with("   ") && !l.starts_with("    ") && l.trim() != "]" {
            groups.push(vec![l.trim()]);
        } else {
            groups
                .last_mut()
                .expect("continuation before argument")
                .push(l.trim());
        }
    }
    assert_eq!(groups.len(), 8, "Notify has 8 arguments: {args:?}");
    let single = |i: usize| groups[i][0].to_string();
    // Array contents, one normalised entry per element (dict entries joined).
    let array = |i: usize| -> Vec<String> {
        let g = &groups[i];
        assert!(g[0].starts_with("array ["), "not an array: {g:?}");
        let mut out = Vec::new();
        let mut cur: Option<Vec<String>> = None;
        for l in &g[1..g.len().saturating_sub(1)] {
            if l.ends_with("entry(") {
                cur = Some(Vec::new());
            } else if *l == ")" {
                out.push(cur.take().unwrap().join(" "));
            } else {
                let norm = l.split_whitespace().collect::<Vec<_>>().join(" ");
                match cur.as_mut() {
                    Some(c) => c.push(norm),
                    None => out.push(norm),
                }
            }
        }
        out.sort();
        out
    };
    Notify {
        app_name: unquote(&single(0)),
        replaces_id: single(1),
        icon: unquote(&single(2)),
        summary: unquote(&single(3)),
        body: unquote(&single(4)),
        actions: array(5),
        hints: array(6),
        timeout: single(7),
    }
}

impl Notify {
    /// Stable rendering: the test binary's own name (app name and
    /// `auto_icon`) is replaced, so a changed Cargo hash does not matter.
    fn render(&self, exe: &str) -> String {
        let sub = |s: &str| {
            if s == exe {
                "<exe>".to_string()
            } else {
                s.to_string()
            }
        };
        format!(
            "app_name: {}\nreplaces_id: {}\nicon: {}\nsummary: {}\nbody: {}\nactions: {:?}\nhints: {:?}\ntimeout: {}\n",
            sub(&self.app_name),
            self.replaces_id,
            sub(&self.icon),
            self.summary,
            self.body,
            self.actions,
            self.hints,
            self.timeout
        )
    }
}

fn exe_name() -> String {
    std::env::current_exe()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}

fn enabled() -> bool {
    if std::env::var(ENABLE).as_deref() == Ok("1") {
        return true;
    }
    eprintln!("skipped: set {ENABLE}=1 to run against a private D-Bus bus");
    false
}

fn run(scenario: &str) -> Notify {
    let bus = Bus::start(scenario);
    parse(&bus.record_notify(scenario))
}

fn compare_golden(sections: &[(&str, String)]) {
    let rendered: String = sections
        .iter()
        .map(|(name, body)| format!("[{name}]\n{body}\n"))
        .collect();
    if std::env::var(UPDATE).as_deref() == Ok("1") {
        std::fs::write(GOLDEN, &rendered).expect("write golden");
        return;
    }
    let want =
        std::fs::read_to_string(GOLDEN).expect("read golden (HISTV_BUS_UPDATE_GOLDEN=1 writes it)");
    assert_eq!(rendered, want, "recorded Notify call differs from {GOLDEN}");
}

#[test]
fn notify_reaches_the_bus() {
    if !enabled() {
        return;
    }
    let exe = exe_name();

    let histv = run("histv");
    assert_eq!(histv.app_name, exe);
    assert_eq!(histv.summary, HISTV_TITLE);
    assert_eq!(histv.body, HISTV_BODY);
    assert_eq!(histv.icon, exe, "auto_icon uses the executable name");
    assert!(
        !histv.hints.iter().any(|h| h.contains("sound-name")),
        "no sound requested: {:?}",
        histv.hints
    );
    assert_eq!(histv.timeout, "int32 -1");

    let full = run("icon_and_sound");
    assert_eq!(full.app_name, exe);
    assert_eq!(full.summary, HISTV_TITLE);
    assert_eq!(full.body, HISTV_BODY);
    assert_eq!(full.icon, "histv-icon");
    assert!(
        full.hints
            .iter()
            .any(|h| h.contains("sound-name") && h.contains("message-new-instant")),
        "sound hint missing: {:?}",
        full.hints
    );
    assert_eq!(full.timeout, "int32 -1");

    compare_golden(&[
        ("histv", histv.render(&exe)),
        ("icon_and_sound", full.render(&exe)),
    ]);
}
