//! What `ctx view as json` costs a viewer, against speaking ctx's own protocol directly.
//!
//!     cargo build --release && cargo run --release --example view_bench [rounds]
//!
//! Both paths take turns in one run, against a server of its own in a folder of its own, so a busy
//! machine slows both alike. It prints a Markdown table.

use ctx_protocol::*;
use serde::Deserialize;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

/// What both paths come to: enough of a screen to draw it, with when it was ready.
struct Seen {
    at: Instant,
    tab: u64,
    rows: Vec<(u16, String)>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Said {
    Screen(Shown),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Shown {
    tab: u64,
    changed: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    row: u16,
    runs: Vec<Run>,
}

/// Every field a viewer would read is read.
#[derive(Deserialize)]
#[allow(dead_code)]
struct Run {
    text: String,
    foreground: Option<[u8; 3]>,
    background: Option<[u8; 3]>,
    #[serde(default)]
    bold: bool,
    #[serde(default)]
    cells: Vec<[u16; 2]>,
}

#[derive(Clone, Copy, PartialEq)]
enum Way {
    Direct,
    Json,
}

enum To {
    Direct(UnixStream),
    Json(ChildStdin, Child),
}

struct Viewer {
    to: To,
    seen: Receiver<Seen>,
}

struct Bench {
    dir: PathBuf,
    server: Child,
}

fn ctx_program() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().unwrap().parent().unwrap().join("ctx")
}

impl Bench {
    fn start() -> Bench {
        let dir = PathBuf::from(format!("/tmp/ctx-view-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::write(dir.join("config.toml"), "shell = \"/bin/zsh\"\n").unwrap();
        let mut b = Bench { server: Command::new("true").spawn().unwrap(), dir };
        let _ = b.server.wait();
        b.server = b.command(&["server"]).stderr(Stdio::null()).spawn().unwrap();
        while !b.command(&["status"]).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success() {
            std::thread::sleep(Duration::from_millis(50));
        }
        b
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(ctx_program());
        c.args(args).env("CTX_HOME", &self.dir).env("HOME", self.dir.join("home")).current_dir(&self.dir);
        for v in ["CTX_TAB", "CTX_PARENT_TAB", "CTX_WINDOW", "ZDOTDIR"] {
            c.env_remove(v);
        }
        c
    }

    fn ctx(&self, args: &[&str]) {
        let o = self.command(args).stdin(Stdio::null()).output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    fn view(&self, path: Way, tabs: &[u64]) -> Viewer {
        let (tx, seen) = channel();
        let mut v = match path {
            Way::Direct => {
                let s = UnixStream::connect(self.dir.join("run/server.sock")).unwrap();
                let mut to = s.try_clone().unwrap();
                let hello = Hello {
                    protocol: PROTOCOL_VERSION,
                    client_version: "bench".into(),
                    kind: ClientKind::App,
                    folder: "/".into(),
                    in_tab: None,
                    declared_name: None,
                    interactive: true,
                };
                write_message(&mut to, &hello).unwrap();
                let mut from = BufReader::with_capacity(64 * 1024, s);
                assert!(matches!(read_message::<Welcome>(&mut from), Ok(Some(Welcome::Accepted { .. }))));
                std::thread::spawn(move || {
                    while let Ok(Some(m)) = read_message::<StreamOut>(&mut from) {
                        let StreamOut::Screen(u) = m else { continue };
                        let text = |r: RowUpdate| (r.row, r.runs.into_iter().map(|r| r.text).collect::<String>());
                        let rows = u.changed.into_iter().map(text).collect();
                        if tx.send(Seen { at: Instant::now(), tab: u.tab, rows }).is_err() {
                            break;
                        }
                    }
                });
                Viewer { to: To::Direct(to), seen }
            }
            Way::Json => {
                let mut c =
                    self.command(&["view", "as", "json"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
                let mut from = BufReader::with_capacity(64 * 1024, c.stdout.take().unwrap());
                std::thread::spawn(move || {
                    let mut line = Vec::new();
                    while from.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                        if let Ok(Said::Screen(u)) = serde_json::from_slice(&line) {
                            let text = |r: Row| (r.row, r.runs.into_iter().map(|r| r.text).collect::<String>());
                            let rows = u.changed.into_iter().map(text).collect();
                            if tx.send(Seen { at: Instant::now(), tab: u.tab, rows }).is_err() {
                                break;
                            }
                        }
                        line.clear();
                    }
                });
                Viewer { to: To::Json(c.stdin.take().unwrap(), c), seen }
            }
        };
        v.watch(tabs);
        v
    }

    fn cpu(&self, v: &Viewer) -> f64 {
        cpu(self.server.id()) + v.pid().map_or(0.0, cpu)
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Viewer {
    fn ask(&mut self, r: Request, json: serde_json::Value) {
        match &mut self.to {
            To::Direct(s) => {
                let envelope = Envelope { sentence: String::new(), request: r };
                write_message(s, &StreamIn::Request { id: 0, envelope }).unwrap();
            }
            To::Json(w, _) => writeln!(w, "{json}").unwrap(),
        }
    }

    fn watch(&mut self, tabs: &[u64]) {
        self.ask(Request::Subscribe { tabs: tabs.to_vec() }, serde_json::json!({ "watch": { "tabs": tabs } }));
    }

    fn key(&mut self, tab: u64, k: &str) {
        let input = AppInput::Key { key: k.into(), text: Some(k.into()) };
        self.ask(Request::Input { tab, input }, serde_json::json!({ "key": { "tab": tab, "key": k, "text": k } }));
    }

    fn text(&mut self, tab: u64, t: &str) {
        let input = AppInput::Text(t.into());
        self.ask(Request::Input { tab, input }, serde_json::json!({ "text": { "tab": tab, "text": t } }));
    }

    /// Wait for a screen of the tab with `what` in a changed row.
    fn until(&self, tab: u64, what: &str) -> Instant {
        loop {
            let s = self.seen.recv_timeout(Duration::from_secs(60)).unwrap_or_else(|_| panic!("no {what:?}"));
            if s.tab == tab && s.rows.iter().any(|(_, t)| t.contains(what)) {
                return s.at;
            }
        }
    }

    fn pid(&self) -> Option<u32> {
        match &self.to {
            To::Json(_, c) => Some(c.id()),
            To::Direct(_) => None,
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        match &mut self.to {
            To::Direct(s) => drop(s.shutdown(std::net::Shutdown::Both)),
            To::Json(_, c) => {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

/// Processor seconds a process has used.
#[allow(deprecated)] // libc's names for mach time; no crate for one struct.
fn cpu(pid: u32) -> f64 {
    #[cfg(target_os = "macos")]
    // SAFETY: a zeroed rusage of the version asked for; mach time to seconds by its own ratio.
    unsafe {
        let mut u: libc::rusage_info_v2 = std::mem::zeroed();
        libc::proc_pid_rusage(pid as i32, libc::RUSAGE_INFO_V2, (&raw mut u).cast());
        let mut t: libc::mach_timebase_info = std::mem::zeroed();
        libc::mach_timebase_info(&mut t);
        (u.ri_user_time + u.ri_system_time) as f64 * t.numer as f64 / t.denom as f64 / 1e9
    }
    #[cfg(not(target_os = "macos"))]
    {
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let f: Vec<&str> = s.rsplit(')').next().unwrap_or("").split_whitespace().collect();
        let n = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
        (n(11) + n(12)) / 100.0
    }
}

/// Memory of a process in MB (its physical footprint on macOS).
fn memory(pid: u32) -> f64 {
    #[cfg(target_os = "macos")]
    // SAFETY: as in `cpu`.
    unsafe {
        let mut u: libc::rusage_info_v2 = std::mem::zeroed();
        libc::proc_pid_rusage(pid as i32, libc::RUSAGE_INFO_V2, (&raw mut u).cast());
        u.ri_phys_footprint as f64 / 1048576.0
    }
    #[cfg(not(target_os = "macos"))]
    {
        let s = std::fs::read_to_string(format!("/proc/{pid}/statm")).unwrap_or_default();
        s.split(' ').nth(1).and_then(|p| p.parse::<f64>().ok()).unwrap_or(0.0) * 4096.0 / 1048576.0
    }
}

fn at(sorted: &[f64], p: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len().max(1) as f64
}

fn load() -> f64 {
    let mut l = [0f64; 3];
    // SAFETY: room for three.
    unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
    l[0]
}

/// Key presses in a tab that echoes them, each timed until its letter is on a decoded screen.
fn keys(b: &Bench, path: Way, tab: u64, n: usize, out: &mut Vec<f64>) {
    let mut v = b.view(path, &[tab]);
    std::thread::sleep(Duration::from_millis(200));
    let mut line = String::new();
    for i in 0..n {
        if line.len() >= 60 {
            v.text(tab, "\r");
            std::thread::sleep(Duration::from_millis(60));
            line.clear();
        }
        while v.seen.try_recv().is_ok() {}
        let k = (b'a' + (i % 26) as u8) as char;
        line.push(k);
        let start = Instant::now();
        v.key(tab, &k.to_string());
        out.push(v.until(tab, &line).duration_since(start).as_secs_f64() * 1000.0);
        // Past the server's 8 ms between screens, at uneven distances.
        std::thread::sleep(Duration::from_millis(12 + (i * 7 % 11) as u64));
    }
    v.text(tab, "\r");
    std::thread::sleep(Duration::from_millis(50));
}

#[derive(Default)]
struct Flood {
    lines_per_second: Vec<f64>,
    frames_per_second: Vec<f64>,
    longest_gap: Vec<f64>,
    cpu: Vec<f64>,
}

/// A command that prints a lot, until the text after it is on screen.
fn flood(b: &Bench, path: Way, tab: u64, command: &str, lines: f64, out: &mut Flood) {
    let mut v = b.view(path, &[tab]);
    std::thread::sleep(Duration::from_millis(300));
    while v.seen.try_recv().is_ok() {}
    let (start, used) = (Instant::now(), b.cpu(&v));
    // A mark of its own each time: the last one's may still be on screen.
    let mark = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis();
    v.text(tab, &format!("clear; {command}; echo do''ne-{mark}\r"));
    let done = format!("done-{mark}");
    let (mut frames, mut last, mut gap) = (0, start, Duration::ZERO);
    loop {
        let s = v.seen.recv_timeout(Duration::from_secs(120)).expect("the flood ends");
        frames += 1;
        gap = gap.max(s.at.duration_since(last));
        last = s.at;
        if s.rows.iter().any(|(_, t)| t.starts_with(&done)) {
            break;
        }
    }
    let took = last.duration_since(start).as_secs_f64();
    out.lines_per_second.push(lines / took);
    out.frames_per_second.push(frames as f64 / took);
    out.longest_gap.push(gap.as_secs_f64() * 1000.0);
    out.cpu.push(b.cpu(&v) - used);
}

fn first_screen(b: &Bench, path: Way, tab: u64) -> f64 {
    let start = Instant::now();
    let v = b.view(path, &[tab]);
    let s = v.seen.recv_timeout(Duration::from_secs(10)).expect("a first screen");
    s.at.duration_since(start).as_secs_f64() * 1000.0
}

/// Processor use in percent and the extra process's memory, with nothing happening.
fn idle(b: &Bench, path: Way, tab: u64, seconds: u64) -> (f64, Option<f64>) {
    let v = b.view(path, &[tab]);
    std::thread::sleep(Duration::from_millis(500));
    let used = b.cpu(&v);
    std::thread::sleep(Duration::from_secs(seconds));
    ((b.cpu(&v) - used) / seconds as f64 * 100.0, v.pid().map(memory))
}

fn write_big(file: &Path) -> f64 {
    let mut f = std::io::BufWriter::new(std::fs::File::create(file).unwrap());
    for i in 0..400_000u32 {
        let c = 31 + i % 7;
        writeln!(f, "\x1b[{c}m{i:>8}\x1b[0m \x1b[1mstep\x1b[0m compiling crate {} of {}", i % 977, i % 1009).unwrap();
    }
    400_000.0
}

fn main() {
    let rounds: usize = std::env::args().nth(1).and_then(|n| n.parse().ok()).unwrap_or(6);
    let b = Bench::start();
    let both = [Way::Direct, Way::Json];
    let i = |p: Way| p as usize;
    b.ctx(&["open", "tab", "named", "typing", "at", "/tmp"]);
    b.ctx(&["open", "tab", "named", "flood", "at", "/tmp"]);
    b.ctx(&["run", "in", "typing", "cat > /dev/null", "without", "waiting"]);
    let big = b.dir.join("big.txt");
    let big_lines = write_big(&big);
    let load_before = load();

    let mut key = [vec![], vec![]];
    let mut many = [vec![], vec![]];
    let mut first = [vec![], vec![]];
    let mut yes: [Flood; 2] = Default::default();
    let mut cat: [Flood; 2] = Default::default();
    let mut rest = [vec![], vec![]];
    let mut size = vec![];
    let turns = |r: usize| if r.is_multiple_of(2) { both } else { [Way::Json, Way::Direct] };
    for r in 0..rounds {
        for p in turns(r) {
            keys(&b, p, 1, 250, &mut key[i(p)]);
        }
        for p in turns(r) {
            for _ in 0..10 {
                first[i(p)].push(first_screen(&b, p, 1));
            }
        }
        for p in turns(r) {
            flood(&b, p, 2, "yes | head -n 1000000", 1e6, &mut yes[i(p)]);
        }
        for p in turns(r) {
            flood(&b, p, 2, &format!("cat {}", big.display()), big_lines, &mut cat[i(p)]);
        }
        for p in turns(r) {
            let (percent, mb) = idle(&b, p, 1, 5);
            rest[i(p)].push(percent);
            size.extend(mb);
        }
    }
    for n in 3..=60 {
        b.ctx(&["open", "tab", "named", &format!("tab number {n}"), "at", "/tmp"]);
    }
    for r in 0..rounds {
        for p in turns(r) {
            keys(&b, p, 1, 100, &mut many[i(p)]);
        }
    }
    // One viewer showing all 60, each with a line a second.
    let all: Vec<u64> = (1..=60).collect();
    let mut busy = [0.0, 0.0];
    for n in 3..=60 {
        b.ctx(&["run", "in", "tab", &n.to_string(), "while sleep 1; do date; done", "without", "waiting"]);
    }
    let mut all_size = 0.0;
    for p in both {
        let v = b.view(p, &all);
        std::thread::sleep(Duration::from_secs(2));
        let used = b.cpu(&v);
        std::thread::sleep(Duration::from_secs(10));
        busy[i(p)] = (b.cpu(&v) - used) * 10.0;
        all_size = v.pid().map_or(all_size, memory);
    }

    for v in key.iter_mut().chain(&mut many).chain(&mut first) {
        v.sort_by(f64::total_cmp);
    }
    println!("{} key presses a path, load {load_before:.1} before and {:.1} after\n", key[0].len(), load());
    println!("| | direct | `ctx view` |\n|---|---|---|");
    let row = |name: &str, f: &dyn Fn(usize) -> String| println!("| {name} | {} | {} |", f(0), f(1));
    for (name, p) in [("p50", 0.5), ("p95", 0.95), ("p99", 0.99)] {
        row(&format!("key press to screen, {name}"), &|i| format!("{:.2} ms", at(&key[i], p)));
    }
    for (name, p) in [("p50", 0.5), ("p95", 0.95)] {
        row(&format!("the same with 60 tabs open, {name}"), &|i| format!("{:.2} ms", at(&many[i], p)));
    }
    row("time to first screen, p50", &|i| format!("{:.1} ms", at(&first[i], 0.5)));
    row("time to first screen, p95", &|i| format!("{:.1} ms", at(&first[i], 0.95)));
    for (name, f) in [("`yes`, 1M lines", &yes), ("`cat`, 400k coloured lines", &cat)] {
        row(&format!("{name}: lines/s"), &|i| format!("{:.0}k", mean(&f[i].lines_per_second) / 1000.0));
        row(&format!("{name}: screens/s"), &|i| format!("{:.0}", mean(&f[i].frames_per_second)));
        row(&format!("{name}: longest gap between screens"), &|i| format!("{:.0} ms", mean(&f[i].longest_gap)));
        row(&format!("{name}: processor time, server and view"), &|i| format!("{:.2} s", mean(&f[i].cpu)));
    }
    row("idle processor use, server and view", &|i| format!("{:.2}%", mean(&rest[i])));
    row("60 tabs shown, a line a second each: processor use", &|i| format!("{:.1}%", busy[i]));
    row("memory of the extra process", &|i| if i == 0 { "0".into() } else { format!("{:.1} MB", mean(&size)) });
    row("memory of the extra process, 60 tabs shown", &|i| {
        if i == 0 { "0".into() } else { format!("{all_size:.1} MB") }
    });
}
