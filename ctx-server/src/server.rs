//! The server: one single-threaded event loop owning every tab and every client connection.

use crate::activity::{ActivityLog, Identity, LogLine, identify};
use crate::cold::ColdStore;
use crate::scan::Scanner;
use crate::sys;
use crate::tab::{Ctx, Effects, Tab, display_line, plain_line};
use crate::terminal::{Ghostty, Terminal};
use ctx_protocol::agents;
use ctx_protocol::config::{Config, Paths};
use ctx_protocol::time::{iso_utc, now_ms};
use ctx_protocol::*;
use ctx_store::history::{History, search_lines};
use ctx_store::index::{Index, Narrow, TabRow};
use ctx_store::record::{EVENT_MARK, Event, Record, TabLog};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LISTENER: usize = 0;
const SIGNALS: usize = 1;
const TAB_KEY_BASE: usize = 1 << 40;
/// The agent door's socket (see `Paths::door`).
const DOOR_LISTENER: usize = TAB_KEY_BASE - 1;
const ZSHENV: &str = include_str!("../../shell/zsh/.zshenv");
const CTX_ZSH: &str = include_str!("../../shell/ctx.zsh");
const ZSH_COMPLETION: &str = include_str!("../../shell/_ctx");
const REMOTE_BOOTSTRAP: &str = include_str!("../../shell/remote/bootstrap.sh");
const REMOTE_BASH: &str = include_str!("../../shell/remote/ctx.bash");
const LOCAL_BASHRC: &str = include_str!("../../shell/ctx.bashrc");

/// The remote command ssh gets for an interactive session: the bootstrap, base64-encoded so no
/// quoting survives the trip, decoded and run by the remote `sh`.
pub fn ssh_command() -> String {
    let script = REMOTE_BOOTSTRAP.replace("@ZSH@", CTX_ZSH).replace("@BASH@", REMOTE_BASH);
    let b64 = base64(script.as_bytes());
    format!("sh -c 'x={b64}; eval \"$(printf %s \"$x\" | base64 -d 2>/dev/null || printf %s \"$x\" | base64 -D)\"'")
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}
/// Raw frame a client sends after a version mismatch to ask for a restart (never changes).
pub const RESTART_MAGIC: &[u8] = b"ctx: restart the server";
/// What to do about a server of another version with `busy` tabs: `ctx restart server` (from a
/// ctx of any version since this one) restarts it, after asking.
pub fn restart_advice(busy: &[u64]) -> String {
    let tabs: Vec<String> = busy.iter().map(|t| t.to_string()).collect();
    let tabs = match tabs.len() {
        1 => format!("tab {}", tabs[0]),
        n => format!("tabs {} and {}", tabs[..n - 1].join(", "), tabs[n - 1]),
    };
    format!(
        "Restart it to use the new version: `ctx restart server without asking`. That stops what's running in {tabs}; every open tab comes back afterwards."
    )
}

/// Like [`RESTART_MAGIC`], but restarts even when tabs are busy (`ctx restart server without
/// asking` from a ctx of another version). Their programs stop; the tabs come back.
pub const RESTART_ANYWAY_MAGIC: &[u8] = b"ctx: restart the server, stopping what runs";

#[derive(Debug, Clone)]
pub struct Window {
    pub number: u64,
    pub name: Option<String>,
    pub tabs: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq)]
enum Mode {
    Requests,
    Attached(u64),
    App(Vec<u64>),
    /// Feeding a piped tab (after `Request::Piped`).
    Piped(u64),
    /// Waiting for the program it asked to run (`Request::RunPiped`); the server's piped runner,
    /// this process id, runs it.
    RunPiped(i32),
}

struct Client {
    stream: UnixStream,
    inbuf: FrameBuffer,
    out: Vec<u8>,
    hello: Option<Hello>,
    identity: Identity,
    mode: Mode,
    /// A reply is pending (run, wait).
    waiting: bool,
    close_after_flush: bool,
    mismatched: bool,
    /// Descriptors that came with its messages (SCM_RIGHTS), for `RunPiped`.
    fds: Vec<OwnedFd>,
}

#[derive(Debug)]
enum WaitKind {
    Run {
        command: String,
        number: Option<u64>,
        max_lines: usize,
        colors: bool,
        wait: bool,
        sent_at: Instant,
    },
    Idle,
    Shows {
        text: String,
        seen: u64,
    },
    Quiet {
        ms: u64,
    },
    /// A new tab: answer once its shell shows its first prompt.
    Ready {
        opened: Opened,
    },
}

#[derive(Debug)]
struct Waiter {
    client: usize,
    /// CTX.app's id for the request being answered.
    id: Option<u64>,
    tab: u64,
    kind: WaitKind,
    deadline: Option<Instant>,
    started: Instant,
}

enum Handled {
    Reply(Response),
    Deferred,
}

fn ok(o: Output) -> Handled {
    Handled::Reply(Response::Ok(o))
}

fn err(kind: ErrorKind, msg: impl Into<String>) -> Handled {
    Handled::Reply(Response::Error(ErrorReply::new(kind, msg)))
}

fn done(msg: impl Into<String>) -> Handled {
    ok(Output::Done(Done { message: msg.into() }))
}

/// The tabs open when the server last stopped (`ctx reopen tabs from last session`).
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct LastSession {
    tabs: Vec<u64>,
    /// Their windows: number, name and tab order.
    windows: Vec<(u64, Option<String>, Vec<u64>)>,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct SavedState {
    /// Tabs to bring back when the server starts (after `ctx restart server`).
    reopen: Vec<u64>,
    windows: Vec<(u64, Option<String>, Vec<u64>)>,
    /// Tabs that were open when the server last stopped (for "reopen N tabs from last time").
    last_open: Vec<u64>,
}

pub struct Server {
    paths: Paths,
    /// The window layout last written to disk (see `save_layout`).
    saved_layout: Vec<(u64, Option<String>, Vec<u64>)>,
    config: Config,
    /// What agents' accounts may do with each other's homes, as the OS answers it.
    access: std::cell::RefCell<crate::accounts::Access>,
    config_mtime: Option<std::time::SystemTime>,
    poller: sys::Poller,
    listener: UnixListener,
    /// Where agent accounts connect, opened when the first one's tab starts.
    door: Option<UnixListener>,
    signals: OwnedFd,
    tabs: BTreeMap<u64, Tab>,
    windows: Vec<Window>,
    clients: HashMap<usize, Client>,
    next_key: usize,
    index: Index,
    activity: ActivityLog,
    started: Instant,
    tz: i64,
    last_window: Option<u64>,
    waiters: Vec<Waiter>,
    launch_path: PathBuf,
    integration: PathBuf,
    zdotdir: PathBuf,
    quit: bool,
    restart: bool,
    last_maintenance: Instant,
    last_config_check: Instant,
    pending_show: Option<u64>,
    /// Tabs whose screens changed since the last update to CTX.app.
    dirty: std::collections::BTreeSet<u64>,
    last_frame: Instant,
    server_exe: PathBuf,
    /// `Paths::server_lock`, held while this server runs.
    _lock: std::fs::File,
    /// Requests for tabs still starting, replayed at their first prompt.
    starting: Vec<(usize, Envelope, Instant, Option<u64>)>,
    /// CTX.app's id for the request being handled now.
    current_id: Option<u64>,
    /// Set while a piped tab is being opened: the pid of the program's sender, which stands in
    /// for the tab's shell.
    piping: Option<i32>,
    /// When free memory was last handed back.
    relieved_at: i64,
    /// `ctx type` log lines waiting to see the text on screen before it's logged.
    unconfirmed: Vec<Unconfirmed>,
}

/// Text an agent typed, logged once it shows on screen. Text that never shows (a password
/// prompt, a field that draws `***`, a remote `sudo` over ssh) is logged as `[hidden]`.
struct Unconfirmed {
    line: LogLine,
    /// The same line with the text left out.
    hidden: LogLine,
    tab: u64,
    /// The longest line of the typed text, looked for on screen.
    needle: String,
    /// Absolute row of the cursor when it was typed.
    from_row: u64,
    at: Instant,
}

/// How long typed text has to appear on screen before it's logged as hidden.
const ECHO_WAIT: Duration = Duration::from_secs(2);

/// Run the server until it's told to stop. Returns an error message if it can't start.
pub fn run() -> Result<(), String> {
    // macOS's allocator keeps freed large blocks for reuse; after a flood of output that's tens of
    // megabytes held for nothing. Space-efficient mode hands them back. It's read when the
    // process starts, so set it and start again (once).
    if std::env::var_os("MallocSpaceEfficient").is_none() {
        // SAFETY of set_var: single-threaded at this point, before anything reads the environment.
        unsafe { std::env::set_var("MallocSpaceEfficient", "1") };
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let err = exec_self(&exe);
        return Err(format!("couldn't start the server: {err}"));
    }
    let mut server = Server::start()?;
    server.event_loop();
    server.shutdown();
    if server.restart {
        let exe = server.server_exe.clone();
        drop(server);
        let err = exec_self(&exe);
        return Err(format!("couldn't restart the server: {err}"));
    }
    Ok(())
}

fn exec_self(exe: &std::path::Path) -> io::Error {
    use std::os::unix::process::CommandExt;
    std::process::Command::new(exe).arg("server").exec()
}

impl Server {
    fn start() -> Result<Server, String> {
        crate::fence::confine_server().map_err(|e| format!("couldn't put the server inside its fences: {e}"))?;
        let paths = Paths::resolve(sys::user_temp_dir(), sys::uid(), &sys::home());
        for d in [&paths.data, &paths.runtime, &paths.tabs()] {
            std::fs::create_dir_all(d).map_err(|e| format!("couldn't create {}: {e}", d.display()))?;
            set_mode(d, 0o700);
        }
        let config = Config::load(&paths.config).unwrap_or_else(|e| {
            eprintln!("ctx server: {e}; using defaults");
            Config::default()
        });
        let socket = paths.socket();
        if let Some(d) = socket.parent() {
            let _ = std::fs::create_dir_all(d);
            set_mode(d, 0o700);
        }
        // One server per account. Connecting isn't proof enough: a busy server's queue can refuse
        // a connection, and a second server would take the socket and orphan the first's tabs.
        let lock = sys::hold_lock(&paths.server_lock())
            .map_err(|e| format!("a ctx server is already running on {} ({e})", socket.display()))?;
        if UnixStream::connect(&socket).is_ok() {
            return Err(format!("a ctx server is already running on {}", socket.display()));
        }
        let _ = std::fs::remove_file(&socket);
        let listener =
            UnixListener::bind(&socket).map_err(|e| format!("couldn't listen on {}: {e}", socket.display()))?;
        set_mode(&socket, 0o600);
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        sys::set_cloexec_nonblock(listener.as_raw_fd(), true).map_err(|e| e.to_string())?;

        let (sig_r, sig_w) = sys::signal_pipe().map_err(|e| e.to_string())?;
        sys::install_signal_handlers(sig_w.as_raw_fd());
        std::mem::forget(sig_w);

        let mut poller = sys::Poller::new();
        poller.add(listener.as_raw_fd(), LISTENER, false);
        poller.add(sig_r.as_raw_fd(), SIGNALS, false);

        let index = Index::open(&paths.index()).map_err(|e| format!("couldn't open the index: {e}"))?;
        let activity = ActivityLog::open(&paths.activity_log());

        write_shell_files(&paths.runtime).map_err(|e| format!("couldn't write the shell integration files: {e}"))?;
        let zdotdir = paths.runtime.join("zsh");
        let integration = paths.runtime.join("ctx.zsh");

        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ctx"));
        let launch_path = exe.parent().map(|d| d.join("ctx-launch")).unwrap_or_else(|| PathBuf::from("ctx-launch"));

        let mut server = Server {
            access: Default::default(),
            config_mtime: std::fs::metadata(&paths.config).and_then(|m| m.modified()).ok(),
            paths,
            config,
            poller,
            listener,
            door: None,
            signals: sig_r,
            tabs: BTreeMap::new(),
            windows: Vec::new(),
            clients: HashMap::new(),
            next_key: 2,
            index,
            activity,
            started: Instant::now(),
            tz: sys::tz_offset(),
            last_window: None,
            waiters: Vec::new(),
            launch_path,
            integration,
            zdotdir,
            quit: false,
            restart: false,
            last_maintenance: Instant::now() - Duration::from_secs(86_400),
            last_config_check: Instant::now(),
            pending_show: None,
            dirty: Default::default(),
            last_frame: Instant::now(),
            server_exe: exe,
            _lock: lock,
            saved_layout: Vec::new(),
            starting: Vec::new(),
            current_id: None,
            piping: None,
            relieved_at: 0,
            unconfirmed: Vec::new(),
        };
        server.make_folders();
        server.recover();
        Ok(server)
    }

    /// The CTX folders (`[folders]`), made if they're missing. Every tab gets them as
    /// `CTX_AGENTS`, `CTX_CONTEXT` and `CTX_WORKSPACES`, and tools count on them being there.
    fn make_folders(&self) {
        for (_, path) in self.config.folders.env(&sys::home()) {
            if let Err(e) = std::fs::create_dir_all(&path) {
                eprintln!("ctx server: couldn't make {path}: {e}");
            }
        }
    }

    /// After a crash, reboot or restart: tabs the index thinks are open are marked
    /// interrupted, and tabs that should come back are reopened.
    fn recover(&mut self) {
        let mut state: SavedState =
            std::fs::read(self.paths.state()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let _ = std::fs::remove_file(self.paths.state());
        // After a crash or a reboot there's no saved state; the layout file still has the windows.
        if state.windows.is_empty() {
            state.windows = std::fs::read(self.paths.layout())
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
        }
        let boot = sys::boot_time_secs() * 1000;
        let mut interrupted: Vec<(u64, i64)> = Vec::new();
        for t in self.index.open_tabs().unwrap_or_default() {
            let at = t.last_active_ms;
            if let Ok(mut log) = TabLog::open(&self.paths.tab_log(t.number)) {
                log.push(&Record::Closed { at_ms: at, reason: "interrupted".into() });
                let _ = log.flush();
            }
            let _ = self.index.set_closed(t.number, at, "interrupted");
            for c in self.index.commands(t.number).unwrap_or_default() {
                if c.finished_ms.is_none() {
                    let _ = self.index.finish_command(t.number, c.number, None, at.max(c.started_ms));
                }
            }
            interrupted.push((t.number, at));
        }
        // The last session: what was open when the server stopped, however it stopped.
        let mut last: Vec<u64> = state.last_open.clone();
        last.extend(interrupted.iter().map(|(n, _)| *n).filter(|n| !state.last_open.contains(n)));
        let session = LastSession {
            tabs: last.clone(),
            windows: state
                .windows
                .iter()
                .filter(|(_, _, tabs)| tabs.iter().any(|t| last.contains(t)))
                .cloned()
                .collect(),
        };
        if let Ok(b) = serde_json::to_vec(&session) {
            let _ = std::fs::write(self.paths.last_session(), b);
        }
        // Windows as they were.
        for (n, name, _) in &state.windows {
            let _ = self.index.reserve_above("window", *n);
            let _ = name;
        }
        let mut to_reopen: Vec<(u64, String)> =
            state.reopen.iter().map(|n| (*n, "server restart".to_string())).collect();
        if to_reopen.is_empty() && self.config.reopen_on_launch == "always" {
            for (n, at) in &interrupted {
                let reason = if *at < boot { "reboot" } else { "server restart" };
                to_reopen.push((*n, reason.into()));
            }
        }
        for (n, reason) in to_reopen {
            let window =
                state.windows.iter().find(|(_, _, tabs)| tabs.contains(&n)).map(|(w, name, _)| (*w, name.clone()));
            let window = match window {
                Some((w, name)) => {
                    if !self.windows.iter().any(|x| x.number == w) {
                        self.windows.push(Window { number: w, name, tabs: Vec::new() });
                    }
                    w
                }
                None => self.new_window(None),
            };
            if let Err(e) = self.reopen_tab(n, window, Some(reason), "you") {
                eprintln!("ctx server: couldn't reopen tab {n}: {}", e.message);
            }
        }
        // Keep each window's tab order.
        for (w, _, order) in &state.windows {
            if let Some(win) = self.windows.iter_mut().find(|x| x.number == *w) {
                win.tabs.sort_by_key(|t| order.iter().position(|o| o == t).unwrap_or(usize::MAX));
            }
        }
        self.windows.retain(|w| !w.tabs.is_empty());
    }

    fn cx(&self) -> (i64, i64) {
        (now_ms(), self.tz)
    }

    // -----------------------------------------------------------------------------------------
    // Event loop
    // -----------------------------------------------------------------------------------------

    fn event_loop(&mut self) {
        while !self.quit {
            let timeout = self.next_timeout();
            let ready = match self.poller.wait(timeout) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("ctx server: poll failed: {e}");
                    break;
                }
            };
            for (key, readable, writable) in ready {
                match key {
                    LISTENER => self.accept(false),
                    DOOR_LISTENER => self.accept(true),
                    SIGNALS => self.on_signal(),
                    k if k >= TAB_KEY_BASE => {
                        let n = (k - TAB_KEY_BASE) as u64;
                        if readable {
                            self.on_tab_readable(n);
                        }
                        if writable {
                            self.flush_tab(n);
                        }
                    }
                    k => {
                        if readable {
                            self.on_client_readable(k);
                        }
                        if writable {
                            self.flush_client(k);
                        }
                    }
                }
            }
            self.timers();
            self.send_screen_updates();
            self.flush_all_clients();
        }
    }

    fn next_timeout(&self) -> Duration {
        let mut t = Duration::from_millis(1000);
        let now = Instant::now();
        for w in &self.waiters {
            if let Some(d) = w.deadline {
                t = t.min(d.saturating_duration_since(now));
            }
            if let WaitKind::Quiet { ms } = w.kind
                && let Some(tab) = self.tabs.get(&w.tab)
            {
                let due = tab.last_output_ms + ms as i64 - now_ms();
                t = t.min(Duration::from_millis(due.max(0) as u64));
            }
        }
        if !self.dirty.is_empty() {
            t = t.min(Duration::from_millis(8));
        }
        if self.tabs.values().any(|x| x.pending_enter.is_some())
            || !self.starting.is_empty()
            || !self.unconfirmed.is_empty()
        {
            t = t.min(Duration::from_millis(50));
        }
        t.max(Duration::from_millis(1))
    }

    fn on_signal(&mut self) {
        let mut buf = [0u8; 64];
        while let Ok(n) = sys::read_fd(self.signals.as_raw_fd(), &mut buf) {
            if n == 0 {
                break;
            }
            if buf[..n].iter().any(|b| [libc::SIGTERM, libc::SIGINT, libc::SIGHUP].contains(&(*b as i32))) {
                TERMINATE.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let reaped = sys::reap();
        for (pid, code) in reaped {
            let asked: Vec<usize> =
                self.clients.iter().filter(|(_, c)| c.mode == Mode::RunPiped(pid)).map(|(k, _)| *k).collect();
            for k in asked {
                if let Some(c) = self.clients.get_mut(&k) {
                    c.mode = Mode::Requests;
                    c.waiting = false;
                    c.close_after_flush = true;
                }
                self.reply_with_id(k, None, Response::Ok(Output::Exited(code)));
            }
            // A piped tab's process is its runner, often this server's child: it ends when its
            // feed connection says so (all its copies read), not when the runner is reaped.
            if let Some(n) = self.tabs.values().find(|t| t.launch_pid == pid && t.feed.is_none()).map(|t| t.number) {
                // Drain what's left on the terminal, then end the tab.
                self.on_tab_readable(n);
                if self.tabs.contains_key(&n) {
                    self.end_tab(n, "closed");
                }
            }
        }
        if TERMINATE.load(std::sync::atomic::Ordering::Relaxed) {
            self.quit = true;
        }
    }

    /// Replay held requests whose tab is ready (or all of them after 10 seconds).
    fn replay_starting(&mut self, timed_out_only: bool) {
        let held = std::mem::take(&mut self.starting);
        for (key, env, at, id) in held {
            let target = self.request_tab(key, &env.request);
            let ready = target.and_then(|t| self.tabs.get(&t)).is_none_or(|t| t.at_prompt || !t.integration_expected);
            let expired = at.elapsed() >= Duration::from_secs(10);
            if (ready && !timed_out_only) || expired {
                if self.clients.contains_key(&key) {
                    let outer = std::mem::replace(&mut self.current_id, id);
                    self.on_request(key, env);
                    self.current_id = outer;
                }
            } else {
                self.starting.push((key, env, at, id));
            }
        }
    }

    fn timers(&mut self) {
        if !self.starting.is_empty() {
            self.replay_starting(true);
        }
        let held: Vec<u64> = self.tabs.values().filter(|t| t.pending_enter.is_some()).map(|t| t.number).collect();
        for n in held {
            self.release_enter(n, true);
        }
        self.confirm_typed(None);
        // Echo can come back on without any output (a prompt cancelled by a signal).
        let changed: Vec<u64> =
            self.tabs.values_mut().filter_map(|t| t.refresh_password_input().then_some(t.number)).collect();
        self.dirty.extend(changed);
        let now = Instant::now();
        let ms = now_ms();
        // Waiters: time limits and quiet periods.
        let mut fire: Vec<usize> = Vec::new();
        for (i, w) in self.waiters.iter().enumerate() {
            if w.deadline.is_some_and(|d| now >= d) {
                fire.push(i);
                continue;
            }
            if let WaitKind::Quiet { ms: q } = w.kind
                && let Some(tab) = self.tabs.get(&w.tab)
                && ms - tab.last_output_ms.max(w_started_ms(w)) >= q as i64
            {
                fire.push(i);
            }
        }
        for i in fire.into_iter().rev() {
            let w = self.waiters.remove(i);
            self.fire_waiter(w, ms);
        }
        // Idle tabs give memory back (bounded work per turn), and once everything has been quiet
        // for a while after output, the allocator returns what it no longer uses.
        for tab in self.tabs.values_mut() {
            if ms - tab.last_output_ms >= 2_000 {
                tab.term.compact();
            }
        }
        let last_output = self.tabs.values().map(|t| t.last_output_ms).max().unwrap_or(0);
        if last_output > self.relieved_at && ms - last_output >= 2_000 {
            self.relieved_at = ms;
            sys::release_free_memory();
        }
        // Flush records every 30 seconds while output keeps coming.
        for tab in self.tabs.values_mut() {
            if ms - tab.last_flush_ms >= 30_000
                && (tab.log.has_pending()
                    || !tab.unmarked.is_empty()
                    || tab.running.iter().any(|r| !r.unflushed.is_empty()))
            {
                tab.flush(ms);
            }
        }
        // Config reload.
        if now.duration_since(self.last_config_check) >= Duration::from_secs(2) {
            self.last_config_check = now;
            let mtime = std::fs::metadata(&self.paths.config).and_then(|m| m.modified()).ok();
            if mtime != self.config_mtime {
                self.config_mtime = mtime;
                match Config::load(&self.paths.config) {
                    Ok(c) => {
                        self.config = c;
                        self.make_folders();
                    }
                    Err(e) => eprintln!("ctx server: {e}; keeping the previous settings"),
                }
            }
            self.tz = sys::tz_offset();
        }
        // Daily retention.
        if now.duration_since(self.last_maintenance) >= Duration::from_secs(86_400) {
            self.last_maintenance = now;
            self.prune();
        }
    }

    // -----------------------------------------------------------------------------------------
    // Clients
    // -----------------------------------------------------------------------------------------

    fn accept(&mut self, door: bool) {
        loop {
            let accepted = match (&self.door, door) {
                (Some(d), true) => d.accept(),
                (None, true) => return,
                _ => self.listener.accept(),
            };
            match accepted {
                Ok((stream, _)) => {
                    let fd = stream.as_raw_fd();
                    // Our own user, and the accounts of configured agents.
                    match sys::peer_uid(fd) {
                        Some(u) if u == sys::uid() || self.principal_for(u).is_some() => {}
                        _ => continue,
                    }
                    let _ = stream.set_nonblocking(true);
                    let _ = sys::set_cloexec_nonblock(fd, true);
                    let key = self.next_key;
                    self.next_key += 1;
                    self.poller.add(fd, key, false);
                    self.clients.insert(
                        key,
                        Client {
                            stream,
                            inbuf: FrameBuffer::default(),
                            out: Vec::new(),
                            hello: None,
                            identity: Identity::unknown(),
                            mode: Mode::Requests,
                            waiting: false,
                            close_after_flush: false,
                            mismatched: false,
                            fds: Vec::new(),
                        },
                    );
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    fn drop_client(&mut self, key: usize) {
        if let Some(c) = self.clients.remove(&key) {
            self.poller.delete(c.stream.as_raw_fd());
            match c.mode {
                Mode::Attached(t) => {
                    if let Some(tab) = self.tabs.get_mut(&t) {
                        tab.viewers = tab.viewers.saturating_sub(1);
                    }
                }
                Mode::App(tabs) => {
                    for t in tabs {
                        if let Some(tab) = self.tabs.get_mut(&t) {
                            tab.viewers = tab.viewers.saturating_sub(1);
                        }
                    }
                }
                Mode::Piped(t) => {
                    if let Some(f) = self.tabs.get_mut(&t).and_then(|t| t.feed.as_mut()) {
                        f.end(None);
                    }
                    self.flush_feed(t);
                }
                // Whoever asked went away (an SSH connection dropped): the program gets the
                // hangup it would have had from sshd.
                Mode::RunPiped(pid) => sys::kill(pid, libc::SIGHUP),
                Mode::Requests => {}
            }
        }
        self.waiters.retain(|w| w.client != key);
    }

    fn on_client_readable(&mut self, key: usize) {
        let mut buf = [0u8; 65536];
        let mut closed = false;
        {
            let Some(c) = self.clients.get_mut(&key) else { return };
            loop {
                match sys::recv_with_fds(c.stream.as_raw_fd(), &mut buf, &mut c.fds) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(n) => c.inbuf.extend(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }
        }
        loop {
            let frame = match self.clients.get_mut(&key).map(|c| c.inbuf.next_frame()) {
                Some(Ok(Some(f))) => f,
                Some(Ok(None)) => break,
                _ => {
                    closed = true;
                    break;
                }
            };
            self.on_frame(key, frame);
            if !self.clients.contains_key(&key) {
                return;
            }
        }
        if closed {
            self.drop_client(key);
        }
    }

    fn send(&mut self, key: usize, msg: &impl serde::Serialize) {
        if let Some(c) = self.clients.get_mut(&key)
            && let Ok(bytes) = encode(msg)
        {
            c.out.extend_from_slice(&bytes);
        }
    }

    fn reply(&mut self, key: usize, r: Response) {
        let id = self.current_id;
        self.reply_with_id(key, id, r);
    }

    fn reply_with_id(&mut self, key: usize, id: Option<u64>, r: Response) {
        let in_app = matches!(self.clients.get(&key).map(|c| &c.mode), Some(Mode::App(_)));
        if in_app {
            self.send(key, &StreamOut::Reply { id: id.unwrap_or(0), response: r });
        } else {
            self.send(key, &r);
        }
        if let Some(c) = self.clients.get_mut(&key) {
            c.waiting = false;
        }
    }

    fn flush_client(&mut self, key: usize) {
        let mut drop_it = false;
        if let Some(c) = self.clients.get_mut(&key) {
            while !c.out.is_empty() {
                match c.stream.write(&c.out) {
                    Ok(0) => {
                        drop_it = true;
                        break;
                    }
                    Ok(n) => {
                        c.out.drain(..n);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        drop_it = true;
                        break;
                    }
                }
            }
            let want_write = !c.out.is_empty();
            self.poller.modify(c.stream.as_raw_fd(), want_write);
            if c.out.is_empty() && c.close_after_flush {
                drop_it = true;
            }
        }
        if drop_it {
            self.drop_client(key);
        }
    }

    fn flush_all_clients(&mut self) {
        let keys: Vec<usize> =
            self.clients.iter().filter(|(_, c)| !c.out.is_empty() || c.close_after_flush).map(|(k, _)| *k).collect();
        for k in keys {
            self.flush_client(k);
        }
    }

    fn tab_of_pid(&self, pid: i32) -> Option<u64> {
        self.tabs.values().find(|t| t.launch_pid == pid).map(|t| t.number)
    }

    fn on_frame(&mut self, key: usize, frame: Vec<u8>) {
        let has_hello = self.clients.get(&key).is_some_and(|c| c.hello.is_some());
        let mismatched = self.clients.get(&key).is_some_and(|c| c.mismatched);
        if mismatched {
            if frame == RESTART_MAGIC || frame == RESTART_ANYWAY_MAGIC {
                let busy: Vec<u64> = self.tabs.values().filter(|t| t.busy()).map(|t| t.number).collect();
                if busy.is_empty() || frame == RESTART_ANYWAY_MAGIC {
                    self.restart = true;
                    self.quit = true;
                }
            }
            if let Some(c) = self.clients.get_mut(&key) {
                c.close_after_flush = true;
            }
            return;
        }
        if !has_hello {
            let Ok(hello) = decode::<Hello>(&frame) else {
                self.drop_client(key);
                return;
            };
            if hello.protocol != PROTOCOL_VERSION {
                let busy: Vec<u64> = self.tabs.values().filter(|t| t.busy()).map(|t| t.number).collect();
                let message = format!(
                    "The running ctx server is version {} (protocol {}), and this ctx is version {} (protocol {}). {}",
                    env!("CARGO_PKG_VERSION"),
                    PROTOCOL_VERSION,
                    hello.client_version,
                    hello.protocol,
                    if busy.is_empty() {
                        "Restarting the server picks up the new version.".to_string()
                    } else {
                        restart_advice(&busy)
                    }
                );
                self.send(
                    key,
                    &Welcome::VersionMismatch {
                        server_version: env!("CARGO_PKG_VERSION").into(),
                        server_protocol: PROTOCOL_VERSION,
                        message,
                        busy_tabs: busy,
                    },
                );
                if let Some(c) = self.clients.get_mut(&key) {
                    c.mismatched = true;
                }
                return;
            }
            let fd = self.clients.get(&key).map(|c| c.stream.as_raw_fd()).unwrap_or(-1);
            let pid = sys::peer_pid(fd).unwrap_or(0);
            let uid = sys::peer_uid(fd).unwrap_or(u32::MAX);
            let mut identity = {
                let tabs = &self.tabs;
                identify(
                    pid,
                    hello.declared_name.clone(),
                    &self.config.agent_programs,
                    &agents::real(&self.paths.launchers()),
                    &|p| tabs.values().find(|t| t.launch_pid == p).map(|t| t.number),
                )
            };
            identity.principal = self.principal_for(uid);
            identity.via_hook = hello.kind == ClientKind::Hook;
            if identity.principal.is_some() {
                identity.is_agent = true;
            }
            // CTX.app is the person at the keyboard, whoever launched it; a process an agent rule
            // covers can't claim to be it.
            let is_app = hello.kind == ClientKind::App && identity.principal.is_none();
            if let Some(c) = self.clients.get_mut(&key) {
                c.identity = identity;
                c.identity.is_app = c.identity.is_app || is_app;
                if is_app {
                    c.identity.is_agent = false;
                }
                c.hello = Some(hello);
                // CTX.app talks in stream messages from the start.
                if is_app {
                    c.mode = Mode::App(Vec::new());
                }
            }
            self.send(
                key,
                &Welcome::Accepted { server_version: env!("CARGO_PKG_VERSION").into(), server_pid: std::process::id() },
            );
            return;
        }
        let mode = self.clients.get(&key).map(|c| c.mode.clone()).unwrap_or(Mode::Requests);
        match mode {
            Mode::Requests => {
                let Ok(env) = decode::<Envelope>(&frame) else {
                    self.reply(
                        key,
                        Response::Error(ErrorReply::new(ErrorKind::Failed, "The server couldn't read that request.")),
                    );
                    return;
                };
                self.on_request(key, env);
            }
            Mode::Attached(tab) => {
                let Ok(msg) = decode::<StreamIn>(&frame) else { return };
                self.on_attached_input(key, tab, msg);
            }
            Mode::RunPiped(pid) => {
                // Only signals: whatever else it sends is ignored.
                if let Ok(StreamIn::Signal(sig)) = decode::<StreamIn>(&frame)
                    && (1..32).contains(&sig)
                {
                    sys::kill(pid, sig);
                }
            }
            Mode::Piped(tab) => {
                let Ok(msg) = decode::<StreamIn>(&frame) else { return };
                if let Some(f) = self.tabs.get_mut(&tab).and_then(|t| t.feed.as_mut()) {
                    match msg {
                        StreamIn::Fed { from, bytes } => f.push(from, &bytes),
                        StreamIn::Lost(n) => f.note(&format!("{n} bytes not shown: the tab fell behind")),
                        StreamIn::Ended { status } => f.end(status),
                        _ => {}
                    }
                }
                self.flush_feed(tab);
            }
            Mode::App(_) => {
                let Ok(msg) = decode::<StreamIn>(&frame) else { return };
                match msg {
                    StreamIn::Request { id, envelope } => {
                        self.current_id = Some(id);
                        self.on_request(key, envelope);
                        self.current_id = None;
                    }
                    StreamIn::Detach => self.drop_client(key),
                    _ => {}
                }
            }
        }
    }

    fn log_request(&mut self, key: usize, env: &Envelope, tab: Option<u64>) {
        let Some(c) = self.clients.get(&key) else { return };
        if c.identity.is_app {
            return;
        }
        let is_read = matches!(
            env.request,
            Request::Read { .. }
                | Request::ListCommands { .. }
                | Request::Find { .. }
                | Request::Records { .. }
                | Request::ListTabs
                | Request::ListClosedTabs { .. }
                | Request::ListActivity { .. }
                | Request::Status
        );
        let typed = match &env.request {
            Request::Type { text, .. } => Some(text.clone()),
            Request::Run { command, .. } => Some(command.clone()),
            Request::Press { keys, .. } => Some(keys.join(" ")),
            _ => None,
        };
        let ms = now_ms();
        let mut line = LogLine {
            at: iso_utc(ms),
            at_ms: ms,
            client: c.identity.describe(),
            program: c.identity.program.clone(),
            pid: c.identity.pid,
            start_us: c.identity.start_us,
            declared_name: c.identity.declared.clone(),
            ran_by: c.identity.ran_by(),
            principal: c.identity.principal.clone(),
            sentence: env.sentence.clone(),
            tab,
            typed,
            typed_hidden: false,
        };
        // Text typed at a password prompt is never logged. Other typed text is logged once it
        // shows on screen, so a prompt the terminal can't see (inside ssh, a `***` field) is
        // covered too.
        if let Some(n) = tab
            && let Some(t) = self.tabs.get_mut(&n)
        {
            let typed = match &env.request {
                Request::Type { text, then_press, .. } => Some((text, then_press.as_deref())),
                Request::Run { command, .. } => Some((command, None)),
                _ => None,
            };
            if let Some((text, then_press)) = typed {
                let mut hidden = line.clone();
                hide_typed(&mut hidden, n, &env.request, then_press);
                let needle = text.lines().map(str::trim).max_by_key(|l| l.len()).unwrap_or("").to_string();
                t.refresh_password_input();
                if t.password_input {
                    line = hidden;
                } else if matches!(env.request, Request::Type { .. }) && !needle.is_empty() {
                    let (_, cy) = t.term.cursor();
                    let from_row = t.term.active_top() + cy as u64;
                    self.unconfirmed.push(Unconfirmed { line, hidden, tab: n, needle, from_row, at: Instant::now() });
                    return;
                }
            }
        }
        self.write_log(line, !(is_read && !self.config.log_reads));
    }

    /// Add a line to the activity log (and tell CTX.app, for a tab).
    fn write_log(&mut self, line: LogLine, to_file: bool) {
        if line.tab.is_some() {
            self.push_activity(line.entry());
        }
        if !to_file {
            return;
        }
        if let Some(t) = line.tab {
            self.dirty.insert(t);
        }
        self.activity.append(&line);
    }

    /// Log typed text that has shown on screen in tab `n`, or has waited too long and is hidden.
    fn confirm_typed(&mut self, n: Option<u64>) {
        if self.unconfirmed.is_empty() {
            return;
        }
        let mut done = Vec::new();
        for (i, u) in self.unconfirmed.iter().enumerate() {
            if n.is_some_and(|n| n != u.tab) {
                continue;
            }
            let tab = self.tabs.get(&u.tab);
            if tab.is_some_and(|t| t.shows_since(u.from_row, &u.needle)) {
                done.push((i, false));
            } else if tab.is_none() || u.at.elapsed() >= ECHO_WAIT {
                done.push((i, true));
            }
        }
        for (i, hide) in done.into_iter().rev() {
            let u = self.unconfirmed.remove(i);
            self.write_log(if hide { u.hidden } else { u.line }, true);
        }
    }

    fn on_request(&mut self, key: usize, env: Envelope) {
        let target = self.request_tab(key, &env.request);
        // A tab whose shell hasn't shown its first prompt yet, or is between a command's end and
        // the next prompt (the end mark comes in precmd, the prompt mark in PS1, so a slow precmd
        // leaves a gap): hold the request until the prompt.
        if let Some(t) = target
            && let Some(tab) = self.tabs.get(&t)
            && tab.integration_expected
            && !tab.at_prompt
            && tab.running.is_empty()
            && match tab.last_finished {
                None => now_ms() - tab.created_ms < 10_000,
                // Whatever is in front then is precmd's.
                Some(_) => tab.finished.back().and_then(|c| c.finished_ms).is_some_and(|f| now_ms() - f < 10_000),
            }
            && !matches!(
                env.request,
                Request::ListCommands { .. }
                    | Request::Read { .. }
                    | Request::Records { .. }
                    | Request::CloseTab { .. }
                    // CTX.app's own traffic is answered in order, never held.
                    | Request::Input { .. }
                    | Request::SetLook { .. }
                    | Request::History { .. }
                    | Request::SearchTab { .. }
                    | Request::SavedTab { .. }
                    | Request::Subscribe { .. }
            )
        {
            self.starting.push((key, env, Instant::now(), self.current_id));
            return;
        }
        self.log_request(key, &env, target);
        if let Some(e) = self.refused(key, &env.request, target) {
            self.reply(key, Response::Error(e));
            return;
        }
        if matches!(env.request, Request::Run { .. } | Request::Type { .. } | Request::Press { .. })
            && let Some(n) = target
            && self.tabs.get(&n).is_some_and(|t| t.feed.is_some())
        {
            let m = format!(
                "Tab {n} shows a program that runs on pipes, not on a terminal, so nothing can be typed into it. Read it with `ctx read tab {n}`."
            );
            self.reply(key, Response::Error(ErrorReply::new(ErrorKind::NotAllowed, m)));
            return;
        }
        if let Some(c) = self.clients.get_mut(&key) {
            c.waiting = true;
        }
        let handled = self.handle(key, env.request);
        match handled {
            Handled::Reply(r) => self.reply(key, r),
            Handled::Deferred => {}
        }
    }

    /// The tab a request is about, if it resolves (for the activity log).
    fn request_tab(&self, key: usize, r: &Request) -> Option<u64> {
        let t = match r {
            Request::ListCommands { tab, .. }
            | Request::Read { tab, .. }
            | Request::CloseTab { tab, .. }
            | Request::RenameTab { tab, .. }
            | Request::Move { tab, .. }
            | Request::Clear { tab }
            | Request::Run { tab, .. }
            | Request::Type { tab, .. }
            | Request::Press { tab, .. }
            | Request::Wait { tab, .. }
            | Request::Show { tab }
            | Request::Attach { tab, .. }
            | Request::Records { tab } => tab,
            Request::OpenTab { like: Some(tab), .. } => tab,
            Request::Reopen { tab } | Request::Forget { tab, .. } => return Some(*tab),
            Request::Input { tab, .. } => return Some(*tab),
            _ => return None,
        };
        self.resolve_any(key, t).ok()
    }

    // -----------------------------------------------------------------------------------------
    // Resolving names
    // -----------------------------------------------------------------------------------------

    // -----------------------------------------------------------------------------------------
    // Agents
    // -----------------------------------------------------------------------------------------

    /// Whether `name` is an agent: an account in `ctx-agents`.
    fn account_agent(&self, name: &str) -> Option<ctx_accounts::accounts::Account> {
        crate::accounts::agent(name)
    }

    /// The agent a client is: the agent account it runs as. `None`: it runs as you.
    fn principal_for(&self, uid: u32) -> Option<String> {
        if uid == sys::uid() {
            return None;
        }
        crate::accounts::agent_by_uid(uid).map(|a| a.name)
    }

    fn principal(&self, key: usize) -> Option<&str> {
        self.clients.get(&key).and_then(|c| c.identity.principal.as_deref())
    }

    /// Whether a client may see (list, read, find) or, with `drive`, drive (run, type, press,
    /// close) a tab belonging to `owner`.
    fn may(&self, key: usize, owner: Option<&str>, drive: bool) -> bool {
        let Some(p) = self.principal(key) else { return true };
        if owner == Some(p) {
            return true;
        }
        // An agent account: the OS decides. Reading the owner's home lets it see the tab;
        // writing it lets it drive the tab. Your tabs run as you, and no agent can write your
        // home's access list, so no agent sees or drives yours.
        let Some(me) = self.account_agent(p) else { return false };
        let Some(o) = owner.and_then(|o| self.account_agent(o)) else { return false };
        self.access.borrow_mut().may(&me, &o, drive)
    }

    fn tab_owner(&self, n: u64) -> Option<String> {
        match self.tabs.get(&n) {
            Some(t) => t.owner.clone(),
            None => self.index.owner(n).ok().flatten(),
        }
    }

    fn sees(&self, key: usize, n: u64) -> bool {
        self.may(key, self.tab_owner(n).as_deref(), false)
    }

    /// Why a client may not make this request, if it may not.
    fn refused(&self, key: usize, r: &Request, target: Option<u64>) -> Option<ErrorReply> {
        let p = self.principal(key)?;
        let no = |m: String| Some(ErrorReply::new(ErrorKind::NotAllowed, m));
        if matches!(
            r,
            Request::Input { .. }
                | Request::Subscribe { .. }
                | Request::SetLook { .. }
                | Request::History { .. }
                | Request::SearchTab { .. }
                | Request::SavedTab { .. }
        ) {
            return no("Only CTX.app sends that.".into());
        }
        if matches!(r, Request::ReopenLastSession) {
            return no(format!(
                "Only you reopen the last session's tabs, not the agent \"{p}\". Reopen one of your own with `ctx reopen tab <number>`."
            ));
        }
        if matches!(r, Request::Restart { .. }) {
            return no(format!(
                "Restarting the server stops every tab's shell, so only you can do it, not the agent \"{p}\"."
            ));
        }
        let drives = matches!(
            r,
            Request::Run { .. }
                | Request::Type { .. }
                | Request::Press { .. }
                | Request::CloseTab { .. }
                | Request::RenameTab { .. }
                | Request::Move { .. }
                | Request::Clear { .. }
                | Request::Attach { .. }
                | Request::Reopen { .. }
                | Request::Forget { .. }
                // A copy carries the tab's exported variables.
                | Request::OpenTab { like: Some(_), .. }
        );
        if drives
            && let Some(n) = target
            && !self.may(key, self.tab_owner(n).as_deref(), true)
        {
            if !self.sees(key, n) {
                return Some(ErrorReply::new(
                    ErrorKind::NoSuchTab,
                    format!("There is no tab {n}. {} `ctx list tabs` shows them all.", self.open_tab_list_for(key)),
                ));
            }
            let whose = match self.tab_owner(n) {
                Some(o) => format!("the agent \"{o}\""),
                None => "the person at this Mac".into(),
            };
            return no(format!(
                "Tab {n} belongs to {whose}, and the agent \"{p}\" can't run commands, type or press keys in it. Open a tab of its own: ctx open tab named \"<task>\""
            ));
        }
        let window = match r {
            Request::CloseWindow { window, .. } | Request::RenameWindow { window, .. } => {
                self.resolve_window(window).ok()
            }
            _ => None,
        };
        if let Some(w) = window
            && let Some(win) = self.windows.iter().find(|x| x.number == w)
            && win.tabs.iter().any(|t| !self.may(key, self.tab_owner(*t).as_deref(), true))
        {
            return no(format!(
                "Window {w} has tabs the agent \"{p}\" can't drive, so it can't close or rename the window."
            ));
        }
        None
    }

    fn client_tab(&self, key: usize) -> Option<u64> {
        let c = self.clients.get(&key)?;
        c.identity.in_tab.filter(|t| self.tabs.contains_key(t))
    }

    /// The open tabs this client may see, as a sentence.
    fn open_tab_list_for(&self, key: usize) -> String {
        self.tab_numbers(self.tabs.keys().copied().filter(|n| self.sees(key, *n)).collect())
    }

    fn tab_numbers(&self, nums: Vec<u64>) -> String {
        let nums: Vec<String> = nums.iter().map(|n| n.to_string()).collect();
        match nums.len() {
            0 => "No tabs are open.".into(),
            1 => format!("The open tab is {}.", nums[0]),
            _ => format!("Open tabs are {} and {}.", nums[..nums.len() - 1].join(", "), nums[nums.len() - 1]),
        }
    }

    /// An open tab.
    fn resolve(&self, key: usize, t: &TabRef) -> Result<u64, ErrorReply> {
        match t {
            TabRef::This => self.client_tab(key).ok_or_else(|| {
                ErrorReply::new(
                    ErrorKind::NoSuchTab,
                    format!("Which tab? This isn't running inside a CTX tab, so say which one: in \"<name>\" or in tab <number>. {} `ctx list tabs` shows them.", self.open_tab_list_for(key)),
                )
            }),
            TabRef::Number(n) => {
                if self.tabs.contains_key(n) && self.sees(key, *n) {
                    Ok(*n)
                } else if !self.tabs.contains_key(n) && self.index.tab(*n).ok().flatten().is_some() && self.sees(key, *n) {
                    Err(ErrorReply::new(ErrorKind::NoSuchTab, format!("Tab {n} is closed. `ctx read last 20 lines in tab {n}` reads it, and `ctx reopen tab {n}` brings it back.")))
                } else {
                    Err(ErrorReply::new(
                        ErrorKind::NoSuchTab,
                        format!("There is no tab {n}. {} `ctx list tabs` shows them all, and `ctx list closed tabs` shows ones that have been closed.", self.open_tab_list_for(key)),
                    ))
                }
            }
            TabRef::Name(name) => {
                let visible = || self.tabs.values().filter(|t| self.may(key, t.owner.as_deref(), false));
                if let Some(t) = visible().find(|t| t.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name))) {
                    return Ok(t.number);
                }
                // Closest open name, for a near miss.
                let lower = name.to_lowercase();
                let mut best: Option<(&Tab, usize)> = None;
                for t in visible() {
                    if let Some(n) = &t.name {
                        let d = ctx_distance(&lower, &n.to_lowercase());
                        if d <= 2.max(lower.len() / 4) && best.is_none_or(|(_, bd)| d < bd) {
                            best = Some((t, d));
                        }
                    }
                }
                if let Some((t, _)) = best {
                    return Err(ErrorReply::new(ErrorKind::NoSuchTab, format!("There's no open tab named \"{name}\". Did you mean \"{}\" (tab {})?", t.name.clone().unwrap_or_default(), t.number)));
                }
                if let Ok(closed) = self.index.closed_tabs_named(name)
                    && let Some(c) = closed.iter().find(|c| self.sees(key, c.number))
                {
                    return Err(ErrorReply::new(
                        ErrorKind::NoSuchTab,
                        format!("The tab named \"{name}\" is closed (tab {n}). `ctx read last 20 lines in tab {n}` reads it, and `ctx reopen tab {n}` brings it back.", n = c.number),
                    ));
                }
                let names: Vec<String> = visible().filter_map(|t| t.name.as_ref().map(|n| format!("\"{n}\""))).collect();
                let listing = if names.is_empty() { self.open_tab_list_for(key) } else { format!("Open tabs with names: {}.", names.join(", ")) };
                Err(ErrorReply::new(ErrorKind::NoSuchTab, format!("There's no tab named \"{name}\". {listing} `ctx list tabs` shows them all.")))
            }
        }
    }

    /// An open tab, or a closed one (by number or past name).
    fn resolve_any(&self, key: usize, t: &TabRef) -> Result<u64, ErrorReply> {
        match self.resolve(key, t) {
            Ok(n) => Ok(n),
            Err(e) => match t {
                TabRef::Number(n) if self.index.tab(*n).ok().flatten().is_some() && self.sees(key, *n) => Ok(*n),
                TabRef::Name(name) => match self
                    .index
                    .closed_tabs_named(name)
                    .ok()
                    .and_then(|v| v.into_iter().find(|r| self.sees(key, r.number)))
                {
                    Some(row) => Ok(row.number),
                    None => Err(e),
                },
                _ => Err(e),
            },
        }
    }

    fn resolve_window(&self, w: &WindowRef) -> Result<u64, ErrorReply> {
        let found = match w {
            WindowRef::Number(n) => self.windows.iter().find(|x| x.number == *n),
            WindowRef::Name(name) => {
                self.windows.iter().find(|x| x.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name)))
            }
            WindowRef::New => None,
        };
        found.map(|w| w.number).ok_or_else(|| {
            let list: Vec<String> = self
                .windows
                .iter()
                .map(|w| match &w.name {
                    Some(n) => format!("window {} \"{n}\"", w.number),
                    None => format!("window {}", w.number),
                })
                .collect();
            let shown = match w {
                WindowRef::Number(n) => format!("window {n}"),
                WindowRef::Name(n) => format!("window \"{n}\""),
                WindowRef::New => "a new window".to_string(),
            };
            ErrorReply::new(
                ErrorKind::NoSuchWindow,
                format!(
                    "There is no {shown}. {}",
                    if list.is_empty() {
                        "No windows are open.".to_string()
                    } else {
                        format!("Open windows: {}.", list.join(", "))
                    }
                ),
            )
        })
    }

    fn validate_name(&self, name: &str, except_tab: Option<u64>, for_window: bool) -> Result<String, ErrorReply> {
        let name = name.trim().to_string();
        if let Err(msg) = check_name(&name) {
            return Err(ErrorReply::new(ErrorKind::NotAllowed, msg));
        }
        if !for_window
            && let Some(t) = self.tabs.values().find(|t| {
                Some(t.number) != except_tab && t.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(&name))
            })
        {
            return Err(ErrorReply::new(
                ErrorKind::NotAllowed,
                format!("Tab {} is already named \"{name}\". Names must be different among open tabs.", t.number),
            ));
        }
        Ok(name)
    }

    // -----------------------------------------------------------------------------------------
    // Requests
    // -----------------------------------------------------------------------------------------

    fn handle(&mut self, key: usize, req: Request) -> Handled {
        match req {
            Request::ListTabs => ok(Output::Tabs(self.tab_list_for(Some(key)))),
            Request::ListClosedTabs { limit } => self.list_closed(key, limit),
            Request::Starters { limit } => self.starters(key, limit),
            Request::ReopenLastSession => self.reopen_last_session(key),
            Request::Hand { what } => self.hand(key, what),
            Request::Processes { tab } => self.processes(key, &tab),
            Request::ListCommands { tab, limit } => self.list_commands(key, &tab, limit),
            Request::ListActivity { filter, limit } => self.list_activity(key, filter, limit),
            Request::Read { tab, what, colors, max_lines } => self.read(key, &tab, what, colors, max_lines),
            Request::Find { text, filter, limit } => self.find(key, &text, filter, limit),
            Request::Status => ok(Output::Status(self.status(key))),
            Request::OpenWindow { folder, name } => self.open_window(key, folder, name),
            Request::OpenTab { window, folder, name, agent, like, under } => {
                self.open_tab(key, window, folder, name, agent, like, under)
            }
            Request::Piped { command, folder } => self.piped_tab(key, command, folder),
            Request::RunPiped { argv, folder, env } => self.run_piped(key, argv, folder, env),
            Request::CloseTab { tab, without_asking } => self.close_tab(key, &tab, without_asking),
            Request::CloseWindow { window, without_asking } => self.close_window(&window, without_asking),
            Request::RenameTab { tab, to } => self.rename_tab(key, &tab, &to),
            Request::RenameWindow { window, to } => self.rename_window(&window, &to),
            Request::Move { tab, to, position } => self.move_tab(key, &tab, &to, position),
            Request::Clear { tab } => self.clear(key, &tab),
            Request::Reopen { tab } => {
                let session = self.last_session();
                let window = self.reopen_window(key, tab, &session);
                let by = self.clients.get(&key).map(|c| c.identity.ran_by()).unwrap_or_else(|| "you".into());
                match self.reopen_tab(tab, window, None, &by) {
                    Ok(o) => self.when_ready(key, o),
                    Err(e) => {
                        self.windows.retain(|w| !w.tabs.is_empty());
                        Handled::Reply(Response::Error(e))
                    }
                }
            }
            Request::Forget { tab, without_asking } => self.forget(key, tab, without_asking),
            Request::Run { tab, command, colors, max_lines, within_ms, wait } => {
                self.run_command(key, &tab, command, colors, max_lines, within_ms, wait)
            }
            Request::Type { tab, text, then_press } => self.type_text(key, &tab, &text, then_press),
            Request::Press { tab, keys } => self.press(key, &tab, &keys),
            Request::Wait { tab, until, within_ms } => self.wait(key, &tab, until, within_ms),
            Request::Show { tab } => self.show(key, &tab),
            Request::Attach { tab, columns, rows } => self.attach(key, &tab, columns, rows),
            Request::Subscribe { tabs } => self.subscribe(key, tabs),
            Request::SetLook { tab, look } => self.set_look(tab, look),
            Request::History { tab, from, count } => self.history(tab, from, count),
            Request::SearchTab { tab, text, limit } => self.search_tab(tab, &text, limit),
            Request::SavedTab { tab } => {
                let commands = self.command_records(tab, None, true, usize::MAX, true);
                ok(Output::Records(CommandOutputs { tab, tab_name: self.tab_name(tab), commands }))
            }
            Request::Input { tab, input } => self.app_input(key, tab, input),
            Request::Records { tab } => self.records(key, &tab),
            Request::MatchingTabs { filter, limit } => self.matching_tabs(key, filter, limit),
            Request::WhoRan { pid } => self.who_ran(key, pid),
            Request::Restart { without_asking } => self.restart_request(without_asking),
        }
    }

    fn tab_info(&self, t: &Tab) -> TabInfo {
        let fg = t.foreground();
        let running = t.current().map(|r| r.text.clone()).filter(|s| !s.is_empty()).or_else(|| {
            if !t.integration
                && let Some((_, name)) = &fg
                && !t.shell_in_front()
            {
                return Some(name.clone());
            }
            None
        });
        let state = if t.typing && t.at_prompt {
            "typing"
        } else if t.busy() || (!t.integration && !t.shell_in_front()) {
            "busy"
        } else {
            "idle"
        };
        let permissions_of = fg.as_ref().and_then(|(pid, _)| {
            let resp = sys::responsible_pid(*pid)?;
            if resp == t.launch_pid || resp == *pid && t.shell_in_front() {
                return None;
            }
            if resp == t.launch_pid {
                return None;
            }
            sys::proc_info(resp).map(|p| p.name)
        });
        TabInfo {
            number: t.number,
            name: t.name.clone(),
            folder: t.folder.clone(),
            window: t.window,
            opened_by: t.opened_by.clone(),
            owner: t.owner.clone(),
            title: t.title.clone(),
            state: state.into(),
            running,
            pid: fg.map(|(p, _)| p),
            started: t.current().map(|r| iso_utc(r.started_ms)),
            unread_lines: t.unread_lines,
            columns: t.columns,
            rows: t.rows,
            shell_integration: t.integration,
            permissions_of,
            remote_host: t.ssh_target.clone(),
            remote_command: t.remote_command(),
            remote_name: t.remote_name(),
            parent: t.parent.filter(|p| self.tabs.contains_key(p)),
        }
    }

    fn tab_list(&self) -> TabList {
        self.tab_list_for(None)
    }

    /// The tabs a client may see (`None`: all of them, for CTX.app).
    fn tab_list_for(&self, key: Option<usize>) -> TabList {
        let shown = |t: &&Tab| key.is_none_or(|k| self.may(k, t.owner.as_deref(), false));
        TabList {
            windows: self
                .windows
                .iter()
                .map(|w| WindowInfo {
                    number: w.number,
                    name: w.name.clone(),
                    tabs: w
                        .tabs
                        .iter()
                        .filter_map(|n| self.tabs.get(n))
                        .filter(shown)
                        .map(|t| self.tab_info(t))
                        .collect(),
                })
                .filter(|w| key.is_none() || !w.tabs.is_empty())
                .collect(),
            caller: key.and_then(|k| self.principal(k)).map(str::to_string),
        }
    }

    /// What you usually start tabs with: each tab's first command (with an environment
    /// activation before it joined on), counted by folder and command, most used first.
    fn starters(&self, key: usize, limit: u32) -> Handled {
        let mut rows = self.index.first_commands(400).unwrap_or_default();
        rows.retain(|(tab, ..)| self.sees(key, *tab));
        // Each tab's first commands: (folder, command, when).
        type Firsts = Vec<(String, String, i64)>;
        let mut per_tab: Vec<(u64, Firsts)> = Vec::new();
        for (tab, folder, text, at) in rows {
            match per_tab.last_mut() {
                Some((t, v)) if *t == tab => v.push((folder, text, at)),
                _ => per_tab.push((tab, vec![(folder, text, at)])),
            }
        }
        let mut counts: Vec<StarterInfo> = Vec::new();
        for (_, cmds) in per_tab {
            let Some((folder, first, at)) = cmds.first().cloned() else { continue };
            let command = match cmds.get(1) {
                Some((_, second, _)) if activates_environment(&first) => format!("{first} && {second}"),
                _ => first,
            };
            if command.trim().is_empty() || is_trivial(&command) {
                continue;
            }
            match counts.iter_mut().find(|s| s.folder == folder && s.command == command) {
                Some(s) => s.count += 1,
                None => counts.push(StarterInfo { folder, command, count: 1, last_used: iso_utc(at) }),
            }
        }
        counts.sort_by(|a, b| b.count.cmp(&a.count).then(b.last_used.cmp(&a.last_used)));
        counts.truncate(limit as usize);
        ok(Output::Starters(StarterList { starters: counts }))
    }

    /// What runs in a tab: the shell and everything under it.
    fn processes(&mut self, key: usize, tab: &TabRef) -> Handled {
        let n = match self.resolve_any(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let Some(t) = self.tabs.get(&n) else {
            return ok(Output::Processes(ProcessList { tab: n, processes: Vec::new() }));
        };
        let processes = sys::descendants(t.launch_pid)
            .into_iter()
            .map(|(p, depth)| {
                let args = sys::proc_args(p.pid).map(|a| a.join(" ")).unwrap_or_else(|| p.name.clone());
                let command: String =
                    if args.chars().count() > 160 { args.chars().take(159).collect::<String>() + "…" } else { args };
                ProcessInfo { pid: p.pid, ppid: p.ppid, name: p.name, command, depth: depth as u32 }
            })
            .collect();
        ok(Output::Processes(ProcessList { tab: n, processes }))
    }

    fn list_closed(&self, key: usize, limit: u32) -> Handled {
        let (mut rows, mut total) = self.index.closed_tabs(limit).unwrap_or_default();
        if self.principal(key).is_some() {
            rows.retain(|r| self.sees(key, r.number));
            total = rows.len() as u64;
        }
        ok(Output::ClosedTabs(ClosedTabList {
            tabs: rows
                .into_iter()
                .map(|r| ClosedTab {
                    number: r.number,
                    name: r.name,
                    folder: r.folder,
                    opened_by: r.opened_by,
                    opened_at: iso_utc(r.opened_ms),
                    closed_at: iso_utc(r.closed_ms.unwrap_or(r.last_active_ms)),
                    ended: r.ended.unwrap_or_else(|| "closed".into()),
                    commands: r.commands,
                })
                .collect(),
            total,
        }))
    }

    fn list_commands(&mut self, key: usize, tab: &TabRef, limit: Option<u32>) -> Handled {
        let n = match self.resolve_any(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let rows = self.index.commands(n).unwrap_or_default();
        let total = rows.len() as u64;
        let skip = limit.map(|l| rows.len().saturating_sub(l as usize)).unwrap_or(0);
        let commands = rows
            .into_iter()
            .skip(skip)
            .map(|c| CommandInfo {
                number: c.number,
                command: c.text,
                location: c.location,
                ran_by: c.ran_by,
                exit_status: c.exit_status,
                started_at: iso_utc(c.started_ms),
                finished_at: c.finished_ms.map(iso_utc),
                took_seconds: c.finished_ms.map(|f| (f - c.started_ms) as f64 / 1000.0),
                approximate: c.approximate,
            })
            .collect();
        ok(Output::Commands(CommandList { tab: n, tab_name: self.tab_name(n), commands, total }))
    }

    fn tab_name(&self, n: u64) -> Option<String> {
        match self.tabs.get(&n) {
            Some(t) => t.name.clone(),
            None => self.index.tab(n).ok().flatten().and_then(|r| r.name),
        }
    }

    fn list_activity(&self, key: usize, filter: Filter, limit: u32) -> Handled {
        let tab = match &filter.tab {
            Some(t) => match self.resolve_any(key, t) {
                Ok(n) => Some(n),
                Err(e) => return Handled::Reply(Response::Error(e)),
            },
            None => None,
        };
        let since_ms = filter.since.map(|s| s * 1000);
        let by = filter.by.clone().map(|b| b.to_lowercase());
        let me = self.principal(key).map(str::to_string);
        let entries = self.activity.read(limit as usize, &|l| {
            // An agent sees what happened in tabs it may see, and its own requests.
            if me.is_some() && !l.tab.map_or(l.principal == me, |t| self.sees(key, t)) {
                return false;
            }
            if let Some(t) = tab
                && l.tab != Some(t)
            {
                return false;
            }
            if let Some(s) = since_ms
                && l.at_ms < s
            {
                return false;
            }
            if let Some(b) = &by {
                let matches = if b == "me" {
                    l.ran_by == "you"
                } else {
                    l.program.to_lowercase().contains(b.as_str())
                        || l.principal.as_ref().is_some_and(|p| p.to_lowercase() == *b)
                        || l.declared_name.as_ref().is_some_and(|d| d.to_lowercase().contains(b.as_str()))
                };
                if !matches {
                    return false;
                }
            }
            true
        });
        ok(Output::Activity(ActivityList { entries: entries.iter().map(|l| l.entry()).collect() }))
    }

    fn status(&self, key: usize) -> Status {
        let tabs = self
            .tabs
            .values()
            .filter(|t| self.sees(key, t.number))
            .map(|t| TabMemory {
                number: t.number,
                name: t.name.clone(),
                memory_bytes: t.term.memory_estimate() + t.cold.bytes() as u64,
                scrollback_lines: t.cold.len() as u64 + t.term.history_rows(),
            })
            .collect();
        let saved_bytes = std::fs::read_dir(self.paths.tabs())
            .map(|d| d.filter_map(|e| e.ok()?.metadata().ok()).map(|m| m.len()).sum())
            .unwrap_or(0)
            + std::fs::metadata(self.paths.index()).map(|m| m.len()).unwrap_or(0);
        Status {
            version: env!("CARGO_PKG_VERSION").into(),
            protocol: PROTOCOL_VERSION,
            pid: std::process::id(),
            uptime_seconds: self.started.elapsed().as_secs(),
            socket: self.paths.socket().display().to_string(),
            memory_bytes: sys::memory_footprint(std::process::id() as i32),
            saved_bytes,
            tabs,
        }
    }

    // ----- opening -----

    fn new_window(&mut self, name: Option<String>) -> u64 {
        let n = self
            .index
            .next_number("window")
            .unwrap_or_else(|_| self.windows.iter().map(|w| w.number).max().unwrap_or(0) + 1);
        self.windows.push(Window { number: n, name, tabs: Vec::new() });
        n
    }

    /// Where a new tab goes when no window is named.
    fn default_window(&mut self, key: usize) -> u64 {
        // An agent's tabs go to the Agents window even when the agent runs in one of your tabs:
        // they'd crowd the window you're working in. You see them from Overview or by showing it.
        if self.clients.get(&key).is_some_and(|c| c.identity.is_agent && !c.identity.is_app) {
            return self.agent_window();
        }
        if let Some(t) = self.client_tab(key)
            && let Some(tab) = self.tabs.get(&t)
        {
            return tab.window;
        }
        if let Some(w) = self.last_window.filter(|w| self.windows.iter().any(|x| x.number == *w)) {
            return w;
        }
        if let Some(w) = self
            .windows
            .iter()
            .find(|w| Some(w.name.clone().unwrap_or_default()) != Some(self.config.agent_window_name.clone()))
        {
            return w.number;
        }
        self.new_window(None)
    }

    fn last_session(&self) -> LastSession {
        std::fs::read(self.paths.last_session()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    /// Where a reopened tab goes: back into its window, the one the last session had it in, else
    /// the one the tab index recorded. A window that's gone comes back with its number (window
    /// numbers are never reused), and its name when that's free. Not known: an agent's tab goes to
    /// the Agents window, never into yours; yours goes where a new tab would.
    fn reopen_window(&mut self, key: usize, n: u64, session: &LastSession) -> u64 {
        let row = self.index.tab(n).ok().flatten();
        let agents = row.as_ref().is_some_and(|r| r.opened_by != "you");
        let was = session
            .windows
            .iter()
            .find(|(_, _, tabs)| tabs.contains(&n))
            .map(|(w, name, _)| (*w, name.clone()))
            .or_else(|| row.map(|r| (r.window, None)))
            .filter(|(w, _)| *w != 0);
        let Some((w, name)) = was else {
            return if agents { self.agent_window() } else { self.default_window(key) };
        };
        if !self.windows.iter().any(|x| x.number == w) {
            let name_free = name.as_deref().is_none_or(|nm| {
                !self.windows.iter().any(|x| x.name.as_deref().is_some_and(|o| o.eq_ignore_ascii_case(nm)))
            });
            self.windows.push(Window { number: w, name: name.filter(|_| name_free), tabs: Vec::new() });
        }
        w
    }

    /// The Agents window, made if it's gone.
    fn agent_window(&mut self) -> u64 {
        let name = self.config.agent_window_name.clone();
        if let Some(w) = self.windows.iter().find(|w| w.name.as_deref() == Some(name.as_str())) {
            return w.number;
        }
        self.new_window(Some(name))
    }

    /// Answer `open` once the new shell is ready for commands (its first prompt), so a `run`
    /// right after `open` never races the shell's startup.
    fn when_ready(&mut self, key: usize, o: Opened) -> Handled {
        let ready = o.tab.and_then(|t| self.tabs.get(&t)).is_none_or(|t| !t.integration_expected || t.integration);
        // CTX.app shows the tab at once; typing before the prompt is just buffered.
        let app = self.clients.get(&key).is_some_and(|c| c.identity.is_app);
        if ready || app {
            return ok(Output::Opened(o));
        }
        let tab = o.tab.unwrap_or(0);
        self.waiters.push(Waiter {
            client: key,
            id: self.current_id,
            tab,
            kind: WaitKind::Ready { opened: o },
            deadline: Some(Instant::now() + Duration::from_secs(10)),
            started: Instant::now(),
        });
        Handled::Deferred
    }

    fn open_window(&mut self, key: usize, folder: Option<String>, name: Option<String>) -> Handled {
        let name = match name {
            Some(n) => match self.validate_name(&n, None, true) {
                Ok(n) => {
                    if self.windows.iter().any(|w| w.name.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(&n))) {
                        return err(ErrorKind::NotAllowed, format!("A window is already named \"{n}\"."));
                    }
                    Some(n)
                }
                Err(e) => return Handled::Reply(Response::Error(e)),
            },
            None => None,
        };
        let folder = folder.unwrap_or_else(sys::home);
        let w = self.new_window(name.clone());
        let by = self.clients.get(&key).map(|c| c.identity.ran_by()).unwrap_or_else(|| "you".into());
        let owner = self.principal(key).map(str::to_string);
        match self.spawn_tab(None, w, &folder, None, &by, owner, None) {
            Ok(mut o) => {
                self.last_window = Some(w);
                o.new_window = true;
                o.window_name = name;
                self.when_ready(key, o)
            }
            Err(e) => {
                self.windows.retain(|x| x.number != w);
                Handled::Reply(Response::Error(e))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_tab(
        &mut self,
        key: usize,
        window: Option<WindowRef>,
        folder: Option<String>,
        name: Option<String>,
        agent: Option<String>,
        like: Option<TabRef>,
        under: Option<TabRef>,
    ) -> Handled {
        let source = match like.as_ref().map(|t| self.resolve(key, t)) {
            Some(Ok(n)) => Some(n),
            Some(Err(e)) => return Handled::Reply(Response::Error(e)),
            None => None,
        };
        let parent = match under.as_ref().map(|t| self.resolve(key, t)) {
            Some(Ok(n)) => Some(n),
            Some(Err(e)) => return Handled::Reply(Response::Error(e)),
            None => None,
        };
        // A tab for a named agent: you may open one for any agent, an agent only for itself.
        if let Some(a) = &agent {
            if self.account_agent(a).is_none() {
                return err(
                    ErrorKind::NotAllowed,
                    format!(
                        "There's no agent \"{a}\". `ctx list agents` shows them; `ctx make agent named \"{a}\"` makes one."
                    ),
                );
            }
            // You, the agent itself, or (for agents that are accounts) an agent that may write
            // its home: its administrator.
            if let Some(p) = self.principal(key)
                && p != a
                && !self.may(key, Some(a), true)
            {
                return err(
                    ErrorKind::NotAllowed,
                    format!("Only you, the agent \"{a}\" itself, or an agent that administers it may open its tabs."),
                );
            }
        }
        let name = match name {
            Some(n) => match self.validate_name(&n, None, false) {
                Ok(n) => Some(n),
                Err(e) => return Handled::Reply(Response::Error(e)),
            },
            None => source.and_then(|n| self.copy_name(n)),
        };
        let w = match &window {
            Some(WindowRef::New) => self.new_window(None),
            Some(wr) => match self.resolve_window(wr) {
                Ok(w) => w,
                Err(e) => return Handled::Reply(Response::Error(e)),
            },
            None => match parent.or(source).and_then(|n| self.tabs.get(&n)) {
                Some(t) => t.window,
                None => self.default_window(key),
            },
        };
        let folder = folder.or_else(|| source.and_then(|n| self.tabs.get(&n)).map(|t| t.folder.clone()));
        let folder = folder.or_else(|| agent.as_deref().and_then(|a| self.account_agent(a)).map(|a| a.home));
        let folder = folder.unwrap_or_else(|| {
            if let Some(t) = self.client_tab(key).and_then(|t| self.tabs.get(&t)) {
                return t.folder.clone();
            }
            self.clients
                .get(&key)
                .and_then(|c| c.hello.as_ref())
                .map(|h| h.folder.clone())
                .filter(|f| std::path::Path::new(f).is_dir())
                .unwrap_or_else(sys::home)
        });
        let by = self.clients.get(&key).map(|c| c.identity.ran_by()).unwrap_or_else(|| "you".into());
        if let Some(src) = source {
            // A copy carries the tab's exported variables and history, which whoever owns the tab
            // could have planted, so it runs as that owner (you may copy your agents' tabs; the
            // copy is theirs). Nothing crosses from one account into another's.
            let src_owner = self.tab_owner(src);
            if let Some(a) = &agent
                && src_owner.as_deref() != Some(a.as_str())
            {
                return err(
                    ErrorKind::NotAllowed,
                    format!(
                        "A copy of tab {src} runs as whoever owns tab {src} ({}), so it can't be the agent \"{a}\"'s.",
                        src_owner.as_deref().map_or("you".to_string(), |o| format!("the agent \"{o}\""))
                    ),
                );
            }
            return match self.copy_tab(src, w, &folder, name, &by, src_owner) {
                Ok(o) => {
                    self.place_under(o.tab, parent);
                    self.when_ready(key, o)
                }
                Err(e) => Handled::Reply(Response::Error(e)),
            };
        }
        let owner = agent.or_else(|| self.principal(key).map(str::to_string));
        match self.spawn_tab(None, w, &folder, name, &by, owner, None) {
            Ok(o) => {
                self.place_under(o.tab, parent);
                self.when_ready(key, o)
            }
            Err(e) => {
                self.windows.retain(|w| !w.tabs.is_empty());
                Handled::Reply(Response::Error(e))
            }
        }
    }

    /// Make tab `child` a child of `parent`: recorded, and (in the parent's window) moved to just
    /// after the parent's last descendant, so a tree's tabs stay together.
    fn place_under(&mut self, child: Option<u64>, parent: Option<u64>) {
        let (Some(child), Some(parent)) = (child, parent) else { return };
        if child == parent {
            return;
        }
        let parent_name = self.tabs.get(&parent).and_then(|t| t.name.clone());
        let parent_window = self.tabs.get(&parent).map(|t| t.window);
        let (n, tz) = self.cx();
        if let Some(t) = self.tabs.get_mut(&child) {
            t.parent = Some(parent);
            let cx = Ctx { index: &self.index, config: &self.config, tz, now_ms: n };
            t.add_event(Event::Under { parent, parent_name }, &cx);
            let _ = t.log.flush();
        }
        let Some(window) = self.tabs.get(&child).map(|t| t.window).filter(|w| Some(*w) == parent_window) else {
            return;
        };
        let descends = |mut n: u64| {
            for _ in 0..64 {
                if n == parent {
                    return true;
                }
                match self.tabs.get(&n).and_then(|t| t.parent) {
                    Some(p) => n = p,
                    None => return false,
                }
            }
            false
        };
        let Some(w) = self.windows.iter().position(|x| x.number == window) else { return };
        let mut order = self.windows[w].tabs.clone();
        order.retain(|n| *n != child);
        let Some(last) = order.iter().rposition(|n| descends(*n)) else { return };
        order.insert(last + 1, child);
        if order != self.windows[w].tabs {
            self.windows[w].tabs = order;
            self.broadcast_tabs();
        }
    }

    /// Write a record's commands as zsh history for tab `n` to load, returning the file's path
    /// (`None` when there were no commands).
    fn write_history(&self, n: u64, h: &History) -> Option<String> {
        let mut hist = String::new();
        for c in &h.commands {
            if !c.text.is_empty() {
                hist.push_str(&format!(": {}:0;{}\n", c.started_ms / 1000, c.text.replace('\n', "\\\n")));
            }
        }
        if hist.is_empty() {
            return None;
        }
        let path = self.paths.tab_history(n);
        let _ = std::fs::write(&path, hist);
        set_mode(&path, 0o600);
        Some(path.display().to_string())
    }

    /// The first free `<name> 2`, `<name> 3`… for a copy of tab `n`, or `None` when it has no name.
    fn copy_name(&self, n: u64) -> Option<String> {
        let base = self.tabs.get(&n)?.name.clone()?;
        let taken = |c: &str| self.tabs.values().any(|t| t.name.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(c)));
        // `Src 2` copied again is `Src 3`, not `Src 2 2`, while `Src` is open (`Claude 12345678` is
        // its own name, not a copy of `Claude`).
        let stem = match base.rsplit_once(' ') {
            Some((stem, k)) if k.parse::<u32>().is_ok() && taken(stem) => stem.to_string(),
            _ => base,
        };
        (2..).map(|k| format!("{stem} {k}")).find(|c| check_name(c).is_ok() && !taken(c))
    }

    /// Open a copy of tab `src` beside it: its folder, exported variables (as of its last prompt)
    /// and command history, but a new shell, so nothing it's running.
    fn copy_tab(
        &mut self,
        src: u64,
        window: u64,
        folder: &str,
        name: Option<String>,
        by: &str,
        owner: Option<String>,
    ) -> Result<Opened, ErrorReply> {
        let failed = |m: String| ErrorReply::new(ErrorKind::Failed, m);
        let Some(t) = self.tabs.get_mut(&src) else {
            return Err(ErrorReply::new(ErrorKind::NoSuchTab, format!("There is no tab {src}.")));
        };
        let _ = t.log.flush();
        let (live_env, hidden_env, reported) = (t.env.clone(), t.hidden_env.clone(), t.env_reported);
        let (from_name, columns, rows) = (t.name.clone(), t.columns, t.rows);
        let h = History::load(&self.paths.tab_log(src), self.tz)
            .map_err(|e| failed(format!("couldn't read tab {src}'s record: {e}")))?;
        let number = self.index.next_number("tab").map_err(|e| failed(format!("couldn't number the new tab: {e}")))?;
        let history_file = self.write_history(number, &h);
        let r = Reopening {
            env: if reported { live_env } else { h.env.clone() },
            hidden_env,
            transcript: Vec::new(),
            reason: None,
            last_active_ms: 0,
            history_file,
            prefill: None,
            next_command: 1,
            opened_by: by.to_string(),
            owner,
            opened_ms: now_ms(),
            columns,
            rows,
            copied_from: Some((src, from_name)),
            parent: None,
        };
        let mut o = self.spawn_tab(Some(number), window, folder, name, by, None, Some(r))?;
        // Beside the tab it copies, when they share a window.
        if let Some(w) = self.windows.iter_mut().find(|w| w.number == window)
            && let Some(i) = w.tabs.iter().position(|&x| x == src)
        {
            w.tabs.retain(|&x| x != number);
            w.tabs.insert(i + 1, number);
            self.broadcast_tabs();
        }
        o.like = Some(src);
        Ok(o)
    }

    /// Start a tab's shell, under its owner's profile when an agent owns it. `reopen` carries
    /// what to restore (the owner included).
    #[allow(clippy::too_many_arguments)]
    fn spawn_tab(
        &mut self,
        number: Option<u64>,
        window: u64,
        folder: &str,
        name: Option<String>,
        opened_by: &str,
        owner: Option<String>,
        reopen: Option<Reopening>,
    ) -> Result<Opened, ErrorReply> {
        let owner = match &reopen {
            Some(r) => r.owner.clone(),
            None => owner,
        };
        let failed = |m: String| ErrorReply::new(ErrorKind::Failed, m);
        if !self.launch_path.exists() {
            return Err(failed(format!(
                "ctx-launch is missing (expected at {}). Reinstall ctx.",
                self.launch_path.display()
            )));
        }
        let number = match number {
            Some(n) => n,
            None => self.index.next_number("tab").map_err(|e| failed(format!("couldn't number the new tab: {e}")))?,
        };
        let (columns, rows) =
            reopen.as_ref().map(|r| (r.columns, r.rows)).filter(|(c, r)| *c >= 20 && *r >= 5).unwrap_or((120, 40));
        let (master, slave) =
            sys::open_pty(columns, rows).map_err(|e| failed(format!("couldn't open a terminal: {e}")))?;
        let shell = if self.config.shell.is_empty() { sys::login_shell() } else { self.config.shell.clone() };
        let shell_name = shell.rsplit('/').next().unwrap_or("zsh").to_string();
        let is_zsh = shell_name == "zsh";
        let folder = if std::path::Path::new(folder).is_dir() { folder.to_string() } else { sys::home() };

        // macOS's temp cleanup deletes these after a few days; without them a zsh tab skips the
        // user's startup files, so put them back before every tab.
        if let Err(e) = write_shell_files(&self.paths.runtime) {
            eprintln!("ctx server: couldn't write the shell integration files: {e}");
        }
        let mut env = self.shell_env(number, window, is_zsh);
        // A tab an agent opens has no one to page through output, so its shell turns pagers off.
        let opener = reopen.as_ref().map(|r| r.opened_by.as_str()).unwrap_or(opened_by);
        // In an agent's or service's own account, "you" is the agent itself.
        if opener != "you" || crate::fence::not_a_person() {
            env.push(("CTX_NO_PAGER".into(), "1".into()));
            // ...and its commands go to a history file of agents' own, not into yours, where ↑ in
            // your tabs would bring them up (zsh's share_history reads them in live).
            let file = self.paths.data.join(format!("agent-history.{shell_name}"));
            env.push(("CTX_AGENT_HISTORY".into(), file.display().to_string()));
        }
        // A tab a hook opened stands in for the agent's own shell (`bash -c`), which has no job
        // control: `cmd &` there prints no "[1] 12345" and no "done" line later.
        if opener.ends_with(crate::activity::THROUGH_HOOK) {
            env.push(("CTX_NO_JOBS".into(), "1".into()));
        }
        let mut not_restored = Vec::new();
        if let Some(r) = &reopen {
            for (k, v) in &r.env {
                if skip_on_reopen(k) {
                    continue;
                }
                if self.config.env_excluded(k) {
                    not_restored.push(k.clone());
                    continue;
                }
                env.retain(|(ek, _)| ek != k);
                env.push((k.clone(), v.clone()));
            }
            for name in &r.hidden_env {
                if !not_restored.contains(name) {
                    not_restored.push(name.clone());
                }
            }
            if let Some(h) = &r.history_file {
                env.push(("CTX_REOPEN_HISTORY".into(), h.clone()));
            }
            if let Some(p) = &r.prefill {
                env.push(("CTX_PREFILL".into(), p.clone()));
            }
        }
        let mut args = vec!["ctx-launch".to_string()];
        // An agent's tab, started as its account by the ctx helper.
        let mut as_agent: Option<String> = None;
        let mut limits = ctx_protocol::helper::Limits::default();
        let mut rc_dir = self.paths.runtime.clone();
        // ctx-fence keeps this machine's accounts: it decides who may start whom, and fences the
        // tab and gives it its limits itself.
        let fenced = owner.is_some() && crate::fence::present();
        if let Some(o) = &owner {
            if !fenced {
                let acct = self.account_agent(o).ok_or_else(|| {
                    failed(format!("This tab belongs to the agent \"{o}\", which has no account on this computer now."))
                })?;
                let file = crate::accounts::file(&acct)
                    .map_err(|e| failed(format!("The agent \"{o}\"'s tab didn't open: {e}")))?;
                limits = file.limits;
            }
            let door =
                self.open_door().map_err(|e| failed(format!("couldn't open the way in for agent accounts: {e}")))?;
            self.door_env(&mut env, &door);
            rc_dir = door.join("shell");
            as_agent = Some(o.clone());
            // Your ~/Agents isn't the agent's to reach: its spaces are in CTX_SPACES.
            env.retain(|(k, _)| k != "CTX_AGENT" && k != "CTX_AGENTS");
            env.push(("CTX_AGENT".into(), o.clone()));
        }
        let shell_argv = if shell_name == "bash" {
            // A login bash can't take an rc file; this one reads the login files itself.
            let rc = rc_dir.join("ctx.bashrc").display().to_string();
            vec!["bash".to_string(), "--rcfile".into(), rc, "-i".into()]
        } else {
            vec![format!("-{shell_name}")]
        };
        args.extend([folder.clone(), shell.clone()]);
        args.extend(shell_argv.iter().cloned());
        let piping = self.piping.take();
        let pid = match as_agent {
            _ if piping.is_some() => piping.unwrap_or(0),
            Some(agent) if fenced => {
                let req = ctx_fence::start::Start {
                    account: agent.clone(),
                    folder: folder.clone(),
                    program: shell.clone(),
                    argv: shell_argv,
                    env: env.clone(),
                };
                ctx_fence::start::request(&req, slave.as_raw_fd())
                    .map_err(|e| failed(format!("couldn't start the agent \"{agent}\"'s shell: {e}")))?
            }
            Some(agent) => {
                let req = ctx_protocol::helper::SpawnRequest {
                    agent: agent.clone(),
                    folder: folder.clone(),
                    program: shell.clone(),
                    argv: shell_argv,
                    env: env.clone(),
                    limits,
                };
                sys::helper_spawn(&req, slave.as_raw_fd())
                    .map_err(|e| failed(format!("couldn't start the agent \"{agent}\"'s shell: {e}")))?
            }
            None => {
                let disclaim = sys::can_disclaim() && std::env::var_os("CTX_NO_DISCLAIM").is_none();
                sys::spawn(&self.launch_path, &args, &env, Some(slave.as_raw_fd()), disclaim)
                    .map_err(|e| failed(format!("couldn't start the shell: {e}")))?
            }
        };
        let feed = if piping.is_some() {
            // Ours to write to; never blocking the server (the terminal's other end is ours too).
            let _ = sys::set_cloexec_nonblock(slave.as_raw_fd(), true);
            Some(crate::tab::Feed { slave: Some(slave), pending: Vec::new(), binary: None, ending: false })
        } else {
            drop(slave);
            None
        };

        let log = TabLog::open(&self.paths.tab_log(number))
            .map_err(|e| failed(format!("couldn't open the tab's record: {e}")))?;
        let now = now_ms();
        let mut term: Box<dyn Terminal> = Box::new(Ghostty::new(columns, rows));
        let mut cold = ColdStore::default();
        // Replay the saved output of a reopened tab.
        if let Some(r) = &reopen {
            let keep = r.transcript.len().saturating_sub(5000);
            for l in &r.transcript[..keep] {
                cold.push_line(l.clone());
            }
            for l in &r.transcript[keep..] {
                let shown = display_line(l, true);
                term.write(shown.as_bytes());
                term.write(b"\r\n");
            }
            let _ = term.take_events();
        }
        let mut tab = Tab {
            number,
            name: name.clone(),
            window,
            folder: folder.clone(),
            host: sys::hostname(),
            location: format!("{}@{}", sys::username(), sys::hostname()),
            opened_by: reopen.as_ref().map(|r| r.opened_by.clone()).unwrap_or_else(|| opened_by.to_string()),
            owner: owner.clone(),
            parent: reopen.as_ref().and_then(|r| r.parent),
            opened_ms: reopen.as_ref().map(|r| r.opened_ms).unwrap_or(now),
            master,
            launch_pid: pid,
            feed,
            term,
            scanner: Scanner::default(),
            cold,
            log,
            to_pty: Vec::new(),
            shell: shell.clone(),
            integration_expected: is_zsh || shell_name == "bash",
            integration: false,
            at_prompt: false,
            prompt_pin: None,
            typing: false,
            pending_text: None,
            running: Vec::new(),
            shown_foreground: None,
            finished: Default::default(),
            next_command: reopen.as_ref().map(|r| r.next_command).unwrap_or(1),
            last_exit: None,
            last_finished: None,
            contributors: Vec::new(),
            env: Default::default(),
            hidden_env: Vec::new(),
            env_reported: false,
            title: None,
            last_output_ms: now,
            unread_lines: 0,
            event_queue: Vec::new(),
            viewers: 0,
            look: None,
            unmarked: Vec::new(),
            unmarked_partial: None,
            last_flush_ms: now,
            columns,
            rows,
            ssh_target: None,
            remote_folder: None,
            remote_location: None,
            remote_marks: false,
            pending_enter: None,
            password_input: false,
            output_seq: 0,
            ended: false,
            shell_name,
            created_ms: now,
            render: None,
        };
        tab.log.push(&Record::Opened {
            number,
            at_ms: now,
            window,
            name: name.clone(),
            folder: folder.clone(),
            opened_by: tab.opened_by.clone(),
            columns,
            rows,
        });
        if let Some(o) = &owner {
            tab.log.push(&Record::Owner { owner: o.clone() });
        }
        let _ = self.index.set_owner(number, owner.as_deref());
        let _ = self.index.upsert_tab(&TabRow {
            number,
            name: name.clone(),
            folder: folder.clone(),
            window,
            opened_by: tab.opened_by.clone(),
            opened_ms: tab.opened_ms,
            closed_ms: None,
            ended: None,
            last_active_ms: now,
            commands: 0,
        });
        if reopen.as_ref().is_some_and(|r| r.copied_from.is_none()) {
            let _ = self.index.set_reopened(number, now, window);
        }
        let (n, tz) = self.cx();
        let event = match &reopen {
            Some(Reopening { copied_from: Some((from, from_name)), .. }) => {
                Event::Copied { by: tab.opened_by.clone(), from: *from, from_name: from_name.clone() }
            }
            Some(r) => Event::Reopened { reason: r.reason.clone(), last_active_ms: r.last_active_ms },
            None => Event::Opened { by: tab.opened_by.clone() },
        };
        {
            let cx = Ctx { index: &self.index, config: &self.config, tz, now_ms: n };
            tab.add_event(event, &cx);
        }
        let _ = tab.log.flush();
        self.poller.add(tab.fd(), TAB_KEY_BASE + number as usize, false);
        self.tabs.insert(number, tab);
        if let Some(w) = self.windows.iter_mut().find(|w| w.number == window) {
            w.tabs.push(number);
        }
        self.broadcast_tabs();
        Ok(Opened {
            tab: Some(number),
            window,
            new_window: false,
            window_name: None,
            name,
            folder,
            not_restored,
            like: None,
        })
    }

    /// The way in for agent accounts, which can't reach anything of yours: a socket anyone may
    /// connect to (the server answers only the accounts of configured agents) and a copy of the
    /// shell integration, in a folder others may pass through but not list.
    fn open_door(&mut self) -> io::Result<PathBuf> {
        let door = self.paths.door();
        std::fs::create_dir_all(&door)?;
        // Doors sit in folders anyone may make things in (/tmp, /run/ctx-doors): one someone
        // else made first, or a link, would let them change what agents' tabs run.
        {
            use std::os::unix::fs::MetadataExt;
            let m = std::fs::symlink_metadata(&door)?;
            if !m.is_dir() || m.uid() != sys::uid() {
                return Err(io::Error::other(format!("{} isn't a folder of yours", door.display())));
            }
        }
        set_mode(&door, 0o711);
        let shell = door.join("shell");
        write_shell_files(&shell)?;
        for d in [shell.clone(), shell.join("zsh")] {
            set_mode(&d, 0o755);
            for e in std::fs::read_dir(&d)?.flatten() {
                if e.path().is_file() {
                    set_mode(&e.path(), 0o644);
                }
            }
        }
        if self.door.is_none() {
            let socket = self.paths.door_socket();
            if let Some(d) = socket.parent() {
                std::fs::create_dir_all(d)?;
                set_mode(d, 0o711);
            }
            let _ = std::fs::remove_file(&socket);
            let l = UnixListener::bind(&socket)?;
            set_mode(&socket, 0o666);
            l.set_nonblocking(true)?;
            sys::set_cloexec_nonblock(l.as_raw_fd(), true)?;
            self.poller.add(l.as_raw_fd(), DOOR_LISTENER, false);
            self.door = Some(l);
        }
        Ok(door)
    }

    /// An agent account's tab reaches the server and the shell integration through the door.
    fn door_env(&self, env: &mut Vec<(String, String)>, door: &Path) {
        let shell = door.join("shell");
        let set = |env: &mut Vec<(String, String)>, k: &str, v: String| {
            env.retain(|(ek, _)| ek != k);
            env.push((k.to_string(), v));
        };
        for (k, v) in [
            ("ZDOTDIR", shell.join("zsh")),
            ("CTX_INTEGRATION", shell.join("ctx.zsh")),
            ("CTX_COMPLETION", shell.join("_ctx")),
            ("CTX_SOCKET", self.paths.door_socket()),
        ] {
            set(env, k, v.display().to_string());
        }
        // Your launchers, history and files aren't the agent's.
        env.retain(|(k, _)| {
            !matches!(k.as_str(), "CTX_LAUNCHERS" | "CTX_REOPEN_HISTORY" | "CTX_AGENT_HISTORY" | "CTX_USER_ZDOTDIR")
        });
        if let Some(bin) = self.server_exe.parent() {
            prepend_path(env, bin);
        }
        // `open`, `xdg-open`, `pbcopy` and `pbpaste` reach your session through the server.
        let bridges = door.join("bin");
        if write_bridges(&bridges, &self.server_exe).is_ok() {
            set_mode(door, 0o711);
            prepend_path(env, &bridges);
            env.retain(|(k, _)| k != "CTX_BRIDGES");
            env.push(("CTX_BRIDGES".into(), bridges.display().to_string()));
        }
    }

    fn shell_env(&self, tab: u64, window: u64, is_zsh: bool) -> Vec<(String, String)> {
        let keep = [
            "PATH",
            "HOME",
            "USER",
            "LOGNAME",
            "SHELL",
            "TMPDIR",
            "LANG",
            "SSH_AUTH_SOCK",
            "__CF_USER_TEXT_ENCODING",
            "CTX_HOME",
            "CTX_NO_DISCLAIM",
        ];
        let mut env: Vec<(String, String)> =
            std::env::vars().filter(|(k, _)| keep.contains(&k.as_str()) || k.starts_with("LC_")).collect();
        let set = |env: &mut Vec<(String, String)>, k: &str, v: String| {
            env.retain(|(ek, _)| ek != k);
            env.push((k.to_string(), v));
        };
        if !env.iter().any(|(k, _)| k == "LANG") {
            set(&mut env, "LANG", "en_US.UTF-8".into());
        }
        if !env.iter().any(|(k, _)| k == "PATH") {
            set(&mut env, "PATH", "/usr/bin:/bin:/usr/sbin:/sbin".into());
        }
        // Scoped launchers made with `ctx make launcher` run by name.
        let launchers = self.paths.launchers().join("bin").display().to_string();
        if let Some((_, p)) = env.iter_mut().find(|(k, _)| k == "PATH") {
            *p = format!("{p}:{launchers}");
        }
        set(&mut env, "CTX_LAUNCHERS", launchers);
        for (k, v) in self.config.folders.env(&sys::home()) {
            set(&mut env, k, v);
        }
        // Spaces agents work in together (each a group and a folder here).
        set(&mut env, "CTX_SPACES", ctx_accounts::accounts::spaces_dir().display().to_string());
        if self.config.ssh_integration {
            set(&mut env, "CTX_SSH_COMMAND", ssh_command());
        }
        if !self.config.ssh_integration_skip.is_empty() {
            set(&mut env, "CTX_SSH_SKIP", self.config.ssh_integration_skip.join(" "));
        }
        if !env.iter().any(|(k, _)| k == "HOME") {
            set(&mut env, "HOME", sys::home());
        }
        if !env.iter().any(|(k, _)| k == "USER") {
            set(&mut env, "USER", sys::username());
        }
        set(&mut env, "TERM", "xterm-256color".into());
        set(&mut env, "COLORTERM", "truecolor".into());
        set(&mut env, "TERM_PROGRAM", "ctx".into());
        set(&mut env, "TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION").into());
        set(&mut env, "CTX_TAB", tab.to_string());
        set(&mut env, "CTX_WINDOW", window.to_string());
        if is_zsh {
            if let Ok(z) = std::env::var("ZDOTDIR") {
                set(&mut env, "CTX_USER_ZDOTDIR", z);
            }
            set(&mut env, "ZDOTDIR", self.zdotdir.display().to_string());
            set(&mut env, "CTX_INTEGRATION", self.integration.display().to_string());
            set(&mut env, "CTX_COMPLETION", self.paths.runtime.join("_ctx").display().to_string());
        }
        env
    }

    // ----- closing -----

    fn close_tab(&mut self, key: usize, tab: &TabRef, without_asking: bool) -> Handled {
        let n = match self.resolve(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        if !without_asking && let Some(what) = self.running_description(n) {
            let t = &self.tabs[&n];
            return err(
                ErrorKind::NeedsConfirmation,
                format!(
                    "{} is running {what}. Close it anyway? `ctx close {} without asking`",
                    capital(&t.display_name()),
                    tab_ref_words(t)
                ),
            );
        }
        self.close_now(n);
        done(format!("Closed tab {n}."))
    }

    /// What's running in a tab, for the "asks first" rule.
    fn running_description(&self, n: u64) -> Option<String> {
        let t = self.tabs.get(&n)?;
        if let Some(r) = t.current() {
            return Some(format!("\"{}\"", r.text));
        }
        if !t.shell_in_front() {
            return t.foreground().map(|(_, name)| format!("\"{name}\""));
        }
        None
    }

    fn close_now(&mut self, n: u64) {
        if let Some(t) = self.tabs.get(&n) {
            if let Some(pg) = sys::foreground_pgid(t.fd()) {
                sys::kill_group(pg, libc::SIGHUP);
            }
            sys::kill(t.launch_pid, libc::SIGHUP);
        }
        self.end_tab(n, "closed");
    }

    /// The tab's shell is gone (or it was closed): finish its record and remove it.
    fn end_tab(&mut self, n: u64, reason: &str) {
        let Some(mut tab) = self.tabs.remove(&n) else { return };
        self.poller.delete(tab.fd());
        let (ms, tz) = self.cx();
        {
            let cx = Ctx { index: &self.index, config: &self.config, tz, now_ms: ms };
            // Commands still running end without an exit status.
            while !tab.running.is_empty() {
                let mut fx = Effects::default();
                let _ = &mut fx;
                tab.flush(ms);
                let cmd = tab.running.pop().unwrap();
                tab.log.push(&Record::CommandEnd {
                    number: cmd.number,
                    at_ms: ms,
                    exit_status: None,
                    dropped_lines: cmd.dropped_lines,
                });
            }
            tab.flush(ms);
            if reason == "closed" {
                tab.log.push(&Record::Event { at_ms: ms, event: Event::Closed });
            }
            let _ = cx;
        }
        tab.log.push(&Record::Closed { at_ms: ms, reason: reason.into() });
        let _ = tab.log.flush();
        let _ = self.index.set_closed(n, ms, reason);
        let _ = tz;
        for w in self.windows.iter_mut() {
            w.tabs.retain(|t| *t != n);
        }
        self.windows.retain(|w| !w.tabs.is_empty());
        // Waiters on this tab get their answer now.
        let mine: Vec<Waiter> = {
            let (a, b): (Vec<Waiter>, Vec<Waiter>) =
                std::mem::take(&mut self.waiters).into_iter().partition(|w| w.tab == n);
            self.waiters = b;
            a
        };
        for w in mine {
            let r = Response::Error(ErrorReply::new(ErrorKind::Failed, format!("Tab {n} closed while waiting.")));
            self.reply_with_id(w.client, w.id, r);
        }
        // Attached terminals are told.
        let attached: Vec<usize> =
            self.clients.iter().filter(|(_, c)| c.mode == Mode::Attached(n)).map(|(k, _)| *k).collect();
        for k in attached {
            self.send(k, &StreamOut::Ended { message: format!("Tab {n} ended.") });
            if let Some(c) = self.clients.get_mut(&k) {
                c.close_after_flush = true;
            }
        }
        self.broadcast_tabs();
    }

    fn close_window(&mut self, w: &WindowRef, without_asking: bool) -> Handled {
        let wn = match self.resolve_window(w) {
            Ok(w) => w,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let tabs = self.windows.iter().find(|x| x.number == wn).map(|x| x.tabs.clone()).unwrap_or_default();
        if !without_asking {
            let busy: Vec<String> = tabs
                .iter()
                .filter_map(|n| self.running_description(*n).map(|d| format!("tab {n} is running {d}")))
                .collect();
            if !busy.is_empty() {
                return err(
                    ErrorKind::NeedsConfirmation,
                    format!(
                        "In window {wn}, {}. Close it anyway? `ctx close window {wn} without asking`",
                        busy.join(", and ")
                    ),
                );
            }
        }
        for n in tabs {
            self.close_now(n);
        }
        self.windows.retain(|x| x.number != wn);
        done(format!("Closed window {wn}."))
    }

    fn rename_tab(&mut self, key: usize, tab: &TabRef, to: &str) -> Handled {
        let n = match self.resolve(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let to = match self.validate_name(to, Some(n), false) {
            Ok(t) => t,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let (ms, tz) = self.cx();
        let cx = Ctx { index: &self.index, config: &self.config, tz, now_ms: ms };
        let t = self.tabs.get_mut(&n).unwrap();
        let from = t.name.replace(to.clone());
        t.log.push(&Record::Name { at_ms: ms, name: Some(to.clone()) });
        t.add_event(Event::Renamed { from, to: to.clone() }, &cx);
        let _ = t.log.flush();
        let _ = self.index.set_name(n, Some(&to));
        self.broadcast_tabs();
        done(format!("Tab {n} is now named \"{to}\"."))
    }

    fn rename_window(&mut self, w: &WindowRef, to: &str) -> Handled {
        let wn = match self.resolve_window(w) {
            Ok(w) => w,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let to = match self.validate_name(to, None, true) {
            Ok(t) => t,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        if self.windows.iter().any(|x| x.number != wn && x.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(&to)))
        {
            return err(ErrorKind::NotAllowed, format!("Another window is already named \"{to}\"."));
        }
        if let Some(x) = self.windows.iter_mut().find(|x| x.number == wn) {
            x.name = Some(to.clone());
        }
        self.broadcast_tabs();
        done(format!("Window {wn} is now named \"{to}\"."))
    }

    fn move_tab(&mut self, key: usize, tab: &TabRef, to: &WindowRef, position: Option<u32>) -> Handled {
        let n = match self.resolve(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let wn = match to {
            WindowRef::New => self.new_window(None),
            _ => match self.resolve_window(to) {
                Ok(w) => w,
                Err(e) => return Handled::Reply(Response::Error(e)),
            },
        };
        for w in self.windows.iter_mut() {
            w.tabs.retain(|t| *t != n);
        }
        let mut wname = None;
        if let Some(w) = self.windows.iter_mut().find(|x| x.number == wn) {
            let pos = position.map(|p| (p.max(1) as usize - 1).min(w.tabs.len())).unwrap_or(w.tabs.len());
            w.tabs.insert(pos, n);
            wname = w.name.clone();
        }
        self.windows.retain(|w| !w.tabs.is_empty());
        let (ms, tz) = self.cx();
        let cx = Ctx { index: &self.index, config: &self.config, tz, now_ms: ms };
        if let Some(t) = self.tabs.get_mut(&n) {
            t.window = wn;
            t.log.push(&Record::Window { at_ms: ms, window: wn });
            t.add_event(Event::Moved { window: wn, window_name: wname }, &cx);
            let _ = t.log.flush();
        }
        let _ = self.index.set_window(n, wn);
        self.broadcast_tabs();
        done(format!("Moved tab {n} to window {wn}."))
    }

    fn clear(&mut self, key: usize, tab: &TabRef) -> Handled {
        let n = match self.resolve(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let t = self.tabs.get_mut(&n).unwrap();
        t.flush(now_ms());
        t.term.clear_all();
        t.cold.clear();
        t.prompt_pin = None;
        if t.at_prompt && t.shell_in_front() {
            // Let the shell draw its prompt again at the top.
            t.to_pty.extend_from_slice(b"\x0c");
        }
        self.flush_tab(n);
        self.dirty.insert(n);
        done(format!("Cleared tab {n}. The saved record keeps everything."))
    }

    fn forget(&mut self, key: usize, n: u64, without_asking: bool) -> Handled {
        if self.tabs.contains_key(&n) {
            return err(ErrorKind::NotAllowed, format!("Tab {n} is open. Close it first: `ctx close tab {n}`."));
        }
        if self.index.tab(n).ok().flatten().is_none() && !self.paths.tab_log(n).exists() {
            return err(ErrorKind::NoSuchTab, format!("There is no saved tab {n}. `ctx list closed tabs` shows them."));
        }
        let interactive = self.clients.get(&key).and_then(|c| c.hello.as_ref()).is_some_and(|h| h.interactive);
        if !without_asking {
            let _ = interactive;
            return err(
                ErrorKind::NeedsConfirmation,
                format!(
                    "This permanently deletes tab {n}'s saved record. Delete it? `ctx forget tab {n} without asking`"
                ),
            );
        }
        let _ = std::fs::remove_file(self.paths.tab_log(n));
        let _ = std::fs::remove_file(self.paths.tab_history(n));
        let _ = self.index.forget(n);
        done(format!("Forgot tab {n}. Its saved record is deleted."))
    }

    // ----- reopening -----

    /// A link, file or text an agent hands to your session (its `open`, `xdg-open`, `pbcopy`).
    fn hand(&mut self, key: usize, what: ctx_protocol::Handed) -> Handled {
        use ctx_protocol::Handed;
        let who = self.principal(key).map(|p| format!("the agent \"{p}\"")).unwrap_or_else(|| "you".into());
        match what {
            Handed::Link(url) => {
                let l = url.to_ascii_lowercase();
                if !(l.starts_with("http://") || l.starts_with("https://") || l.starts_with("mailto:")) {
                    return err(ErrorKind::NotAllowed, "Only web and mail links open in the person's session.");
                }
                match sys::open_in_session(&url) {
                    Ok(()) => done(format!("Opened {url} for {who}.")),
                    Err(e) => err(ErrorKind::Failed, e),
                }
            }
            Handed::File { name, bytes } => {
                let name = handed_name(&name);
                if !opens_safely(&name) {
                    return err(
                        ErrorKind::NotAllowed,
                        format!(
                            "\"{name}\" isn't a document, picture, sound or video, so it doesn't open in the person's session (programs, scripts and apps never do). Put it in a shared folder and tell them."
                        ),
                    );
                }
                let dir = self.paths.runtime.join("handed").join(now_ms().to_string());
                let path = dir.join(&name);
                let wrote = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, &bytes));
                if let Err(e) = wrote {
                    return err(ErrorKind::Failed, format!("couldn't keep the file to open: {e}"));
                }
                set_mode(&path, 0o444);
                match sys::open_in_session(&path.display().to_string()) {
                    Ok(()) => done(format!("Opened {name} for {who} (a copy in {}).", dir.display())),
                    Err(e) => err(ErrorKind::Failed, e),
                }
            }
            Handed::Clipboard(text) => match sys::copy_to_clipboard(&text) {
                Ok(()) => done(format!("Copied {} characters to the clipboard for {who}.", text.chars().count())),
                Err(e) => err(ErrorKind::Failed, e),
            },
        }
    }

    /// Every tab of the last session that isn't open now, each back in its window (a window
    /// that's gone comes back with its number, and its name when that's free).
    fn reopen_last_session(&mut self, key: usize) -> Handled {
        let session = self.last_session();
        let by = self.clients.get(&key).map(|c| c.identity.ran_by()).unwrap_or_else(|| "you".into());
        let mut reopened = Vec::new();
        let mut failed = Vec::new();
        for &n in &session.tabs {
            if self.tabs.contains_key(&n) || !self.paths.tab_log(n).exists() {
                continue;
            }
            let window = self.reopen_window(key, n, &session);
            match self.reopen_tab(n, window, Some("last session".into()), &by) {
                Ok(o) => reopened.push(o.tab.unwrap_or(n)),
                Err(e) => failed.push(format!("tab {n}: {}", e.message)),
            }
        }
        // Keep each window's tab order.
        for (w, _, order) in &session.windows {
            if let Some(win) = self.windows.iter_mut().find(|x| x.number == *w) {
                win.tabs.sort_by_key(|t| order.iter().position(|o| o == t).unwrap_or(usize::MAX));
            }
        }
        self.windows.retain(|w| !w.tabs.is_empty());
        let list = |v: &[u64]| v.iter().map(|n| format!("tab {n}")).collect::<Vec<_>>().join(", ");
        let mut msg = match reopened.len() {
            0 if session.tabs.is_empty() => "No tabs were open when the server last stopped.".to_string(),
            0 => "Every tab from the last session is already open.".to_string(),
            1 => format!("Reopened {} from the last session.", list(&reopened)),
            k => format!("Reopened {k} tabs from the last session: {}.", list(&reopened)),
        };
        for f in failed {
            msg.push_str(&format!("\nCouldn't reopen {f}"));
        }
        done(msg)
    }

    fn reopen_tab(&mut self, n: u64, window: u64, reason: Option<String>, by: &str) -> Result<Opened, ErrorReply> {
        if self.tabs.contains_key(&n) {
            return Err(ErrorReply::new(ErrorKind::NotAllowed, format!("Tab {n} is already open.")));
        }
        let path = self.paths.tab_log(n);
        if !path.exists() {
            return Err(ErrorReply::new(
                ErrorKind::NoSuchTab,
                format!("There is no saved tab {n}. `ctx list closed tabs` shows them."),
            ));
        }
        let h = History::load(&path, self.tz)
            .map_err(|e| ErrorReply::new(ErrorKind::Failed, format!("couldn't read tab {n}'s record: {e}")))?;
        // A name now used by an open tab isn't taken back.
        let name = h
            .name
            .clone()
            .filter(|nm| !self.tabs.values().any(|t| t.name.as_deref().is_some_and(|o| o.eq_ignore_ascii_case(nm))));
        // The tab's own commands become its up-arrow history.
        let history_file = self.write_history(n, &h);
        let prefill = h
            .unfinished
            .and_then(|u| h.command(u))
            .map(|c| c.text.clone())
            .filter(|t| !t.is_empty())
            .or_else(|| h.ssh_target.as_ref().map(|t| format!("ssh {t}")));
        let boot = sys::boot_time_secs() * 1000;
        let reason = reason.or_else(|| {
            if h.ended.as_deref() == Some("interrupted") {
                Some(if h.last_active_ms < boot { "reboot".into() } else { "server restart".into() })
            } else {
                None
            }
        });
        let mut transcript = h.transcript.clone();
        // Unfinished commands show what they printed before the tab ended.
        while transcript.last().is_some_and(|l| plain_line(l).trim().is_empty()) {
            transcript.pop();
        }
        let r = Reopening {
            env: h.env.clone(),
            hidden_env: h.hidden_env.clone(),
            transcript,
            reason,
            last_active_ms: h.last_active_ms,
            history_file,
            prefill,
            next_command: h.next_command_number(),
            opened_by: h.opened_by.clone(),
            owner: h.owner.clone(),
            opened_ms: h.opened_ms,
            columns: h.columns,
            rows: h.rows,
            copied_from: None,
            parent: h.parent,
        };
        self.spawn_tab(Some(n), window, &h.folder, name, by, None, Some(r))
    }

    // ----- doing things -----

    fn client_ran_by(&self, key: usize) -> String {
        self.clients
            .get(&key)
            .map(|c| if c.identity.is_app { "you".into() } else { c.identity.ran_by() })
            .unwrap_or_else(|| "you".into())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_command(
        &mut self,
        key: usize,
        tab: &TabRef,
        command: String,
        colors: bool,
        max_lines: Option<u32>,
        within_ms: Option<u64>,
        wait: bool,
    ) -> Handled {
        let n = match self.resolve(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        if command.trim().is_empty() {
            return err(
                ErrorKind::NotAllowed,
                "There's no command to run. Put it in quotes: ctx run in \"<tab>\" \"<command>\"",
            );
        }
        let by = self.client_ran_by(key);
        let pending = self.waiters.iter().any(|w| w.tab == n && matches!(w.kind, WaitKind::Run { number: None, .. }));
        let t = self.tabs.get_mut(&n).unwrap();
        let tab_words = tab_ref_words(t);
        if !t.integration {
            return err(
                ErrorKind::Unsupported,
                format!(
                    "{} has no shell-integration marks (it's inside ssh without ctx's remote integration, or its shell isn't zsh), so ctx can't tell where a command's output ends. Use: ctx type {} into {tab_words} then press enter, then: ctx wait until {tab_words} is quiet for 2 seconds",
                    capital(&t.display_name()),
                    quote(&command)
                ),
            );
        }
        let at_remote_prompt = t.at_prompt && t.ssh_target.is_some();
        if pending
            || !t.at_prompt
            || (!t.running.is_empty() && !at_remote_prompt)
            || (!at_remote_prompt && !t.shell_in_front())
        {
            let what = t
                .current()
                .map(|r| r.text.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| t.foreground().map(|f| f.1))
                .unwrap_or_else(|| "a command".into());
            if t.term.full_screen() || (!t.shell_in_front() && t.running.is_empty()) {
                return err(
                    ErrorKind::Busy,
                    format!(
                        "{} has \"{what}\" in front, not the shell. To talk to it, use: ctx type \"…\" into {tab_words}",
                        capital(&t.display_name())
                    ),
                );
            }
            return err(
                ErrorKind::Busy,
                format!(
                    "{} is running \"{what}\"; open another tab or use: ctx wait until {tab_words} is idle",
                    capital(&t.display_name())
                ),
            );
        }
        if t.typing {
            return err(
                ErrorKind::SomeoneTyping,
                format!(
                    "Someone is typing in {}. ctx won't add to a half-typed command; try again when the prompt is empty.",
                    t.display_name()
                ),
            );
        }
        // An unclosed quote, bracket or here-document would leave the shell at its continuation
        // prompt waiting for the rest, and the command would never start (an agent's own shell
        // fails such a command at once). Refuse it instead, with the shell's own message.
        if !at_remote_prompt && let Some(why) = incomplete_command(&t.shell, &command) {
            return err(
                ErrorKind::NotAllowed,
                format!(
                    "Nothing was run: the command is incomplete, so the shell would wait for more input ({why}). Check its quotes and brackets."
                ),
            );
        }
        t.contributors.push(by);
        let mut bytes = t.term.encode_paste(&command);
        bytes.push(b'\r');
        t.to_pty.extend_from_slice(&bytes);
        t.unread_lines = 0;
        let max = max_lines.unwrap_or(self.config.run_max_lines) as usize;
        self.waiters.push(Waiter {
            client: key,
            id: self.current_id,
            tab: n,
            kind: WaitKind::Run { command, number: None, max_lines: max, colors, wait, sent_at: Instant::now() },
            deadline: within_ms.map(|ms| Instant::now() + Duration::from_millis(ms)),
            started: Instant::now(),
        });
        self.flush_tab(n);
        Handled::Deferred
    }

    fn type_text(&mut self, key: usize, tab: &TabRef, text: &str, then_press: Option<String>) -> Handled {
        let n = match self.resolve(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let by = self.client_ran_by(key);
        let t = self.tabs.get_mut(&n).unwrap();
        let enter = then_press.as_deref().is_some_and(|k| k == "enter" || k == "return");
        if enter && t.integration && t.at_prompt && t.running.is_empty() && t.shell_in_front() {
            return err(
                ErrorKind::NotAllowed,
                format!("To run a shell command, use: ctx run in {} {}", tab_ref_words(t), quote(text)),
            );
        }
        // Typed exactly as keystrokes; multi-line text goes as a bracketed paste (when the
        // program asked for that) so it doesn't run line by line.
        let mut bytes = if text.contains('\n') { t.term.encode_paste(text) } else { text.as_bytes().to_vec() };
        if let Some(k) = &then_press {
            match t.term.encode_key(k) {
                Some(b) => bytes.extend(b),
                None => return err(ErrorKind::NotAllowed, format!("\"{k}\" isn't a key ctx knows.")),
            }
        }
        t.contributors.push(by);
        if enter && t.in_ssh() && !t.remote_marks {
            // Recording from the screen: let the remote echo the text before Enter is noted.
            let enter_len = t.term.encode_key("enter").map(|b| b.len()).unwrap_or(1);
            let (text_bytes, enter_bytes) = bytes.split_at(bytes.len() - enter_len);
            t.to_pty.extend_from_slice(text_bytes);
            t.pending_enter = Some((enter_bytes.to_vec(), text.to_string(), Instant::now()));
        } else {
            t.to_pty.extend_from_slice(&bytes);
        }
        self.flush_tab(n);
        done(format!(
            "Typed into tab {n}{}.",
            match &then_press {
                Some(k) => format!(" and pressed {k}"),
                None => String::new(),
            }
        ))
    }

    fn press(&mut self, key: usize, tab: &TabRef, keys: &[String]) -> Handled {
        let n = match self.resolve(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let by = self.client_ran_by(key);
        let t = self.tabs.get_mut(&n).unwrap();
        let mut bytes = Vec::new();
        for k in keys {
            match t.term.encode_key(k) {
                Some(b) => bytes.extend(b),
                None => {
                    return err(
                        ErrorKind::NotAllowed,
                        format!("\"{k}\" isn't a key ctx knows. Keys are named like enter, escape, up, ctrl-c, f5."),
                    );
                }
            }
        }
        let has_enter = keys.iter().any(|k| k == "enter" || k == "return");
        if has_enter {
            t.contributors.push(by);
            self.enter_pressed(n);
        }
        let Some(t) = self.tabs.get_mut(&n) else { return done("") };
        t.to_pty.extend_from_slice(&bytes);
        self.flush_tab(n);
        done(format!("Pressed {} in tab {n}.", keys.join(" then ")))
    }

    fn wait(&mut self, key: usize, tab: &TabRef, until: WaitCondition, within_ms: u64) -> Handled {
        let n = match self.resolve(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let t = &self.tabs[&n];
        let kind = match until {
            WaitCondition::Idle => {
                if !t.integration && t.shell_in_front() {
                    return ok(Output::Waited(WaitResult {
                        tab: n,
                        tab_name: t.name.clone(),
                        condition: "idle".into(),
                        exit_status: t.last_exit,
                        line: None,
                        waited_seconds: 0.0,
                    }));
                }
                if !t.integration {
                    return err(
                        ErrorKind::Unsupported,
                        format!(
                            "{} has no shell-integration marks, so ctx can't tell when a command finishes. Use: ctx wait until {} is quiet for 2 seconds",
                            capital(&t.display_name()),
                            tab_ref_words(t)
                        ),
                    );
                }
                if !t.busy()
                    && !self.waiters.iter().any(|w| w.tab == n && matches!(w.kind, WaitKind::Run { number: None, .. }))
                {
                    return ok(Output::Waited(WaitResult {
                        tab: n,
                        tab_name: t.name.clone(),
                        condition: "idle".into(),
                        exit_status: t.last_exit,
                        line: None,
                        waited_seconds: 0.0,
                    }));
                }
                WaitKind::Idle
            }
            WaitCondition::Shows(text) => {
                // A running command's output so far counts; when idle, only new output does.
                if let Some(cmd) = t.current() {
                    let (lines, _) = cmd.kept_output();
                    let live = t.live_rows(false);
                    // A full-screen program draws with cursor moves, so its text may never come
                    // through as a line of output: look at its screen too.
                    let screen = if t.term.full_screen() { t.screen_text(false) } else { Vec::new() };
                    let needle = text.to_lowercase();
                    if let Some(l) = lines
                        .iter()
                        .map(|l| plain_line(l))
                        .chain(live)
                        .chain(screen)
                        .find(|l| l.to_lowercase().contains(&needle))
                    {
                        return ok(Output::Waited(WaitResult {
                            tab: n,
                            tab_name: t.name.clone(),
                            condition: "shows".into(),
                            exit_status: None,
                            line: Some(l),
                            waited_seconds: 0.0,
                        }));
                    }
                }
                WaitKind::Shows { text, seen: t.output_seq }
            }
            WaitCondition::QuietFor(ms) => WaitKind::Quiet { ms },
        };
        self.waiters.push(Waiter {
            client: key,
            id: self.current_id,
            tab: n,
            kind,
            deadline: Some(Instant::now() + Duration::from_millis(within_ms)),
            started: Instant::now(),
        });
        Handled::Deferred
    }

    fn show(&mut self, key: usize, tab: &TabRef) -> Handled {
        let n = match self.resolve(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let apps: Vec<usize> =
            self.clients.iter().filter(|(_, c)| matches!(c.mode, Mode::App(_))).map(|(k, _)| *k).collect();
        if let Some(t) = self.tabs.get_mut(&n) {
            t.unread_lines = 0;
        }
        if apps.is_empty() {
            self.pending_show = Some(n);
            let app = std::path::Path::new("/Applications/CTX.app");
            if app.exists() {
                let _ = std::process::Command::new("/usr/bin/open").arg("-a").arg(app).spawn();
                return done(format!("Opening CTX.app at tab {n}."));
            }
            return err(
                ErrorKind::Unsupported,
                format!("CTX.app isn't running or installed. To use tab {n} from this terminal: ctx attach to tab {n}"),
            );
        }
        for k in apps {
            self.send(k, &StreamOut::Show { tab: n });
        }
        done(format!("Showing tab {n} in CTX.app."))
    }

    fn records(&mut self, key: usize, tab: &TabRef) -> Handled {
        let n = match self.resolve_any(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let commands = self.command_records(n, None, false, usize::MAX, false);
        ok(Output::Records(CommandOutputs { tab: n, tab_name: self.tab_name(n), commands }))
    }

    fn matching_tabs(&mut self, key: usize, filter: Filter, limit: u32) -> Handled {
        let tab = match &filter.tab {
            Some(t) => match self.resolve_any(key, t) {
                Ok(n) => Some(n),
                Err(e) => return Handled::Reply(Response::Error(e)),
            },
            None => None,
        };
        let narrow = Narrow { tab, folder: filter.folder, by: filter.by, since_ms: filter.since.map(|s| s * 1000) };
        let tabs: Vec<u64> = self
            .index
            .candidate_tabs(&narrow)
            .unwrap_or_default()
            .into_iter()
            .map(|t| t.number)
            .filter(|n| self.sees(key, *n))
            .take(limit as usize)
            .collect();
        ok(Output::TabNumbers(tabs))
    }

    fn who_ran(&self, key: usize, pid: i32) -> Handled {
        // The tab whose process tree contains this pid (only among tabs the caller may see).
        let chain = sys::ancestors(pid);
        let tab = chain.iter().find_map(|p| self.tab_of_pid(p.pid)).filter(|n| self.sees(key, *n));
        let Some(n) = tab else {
            return ok(Output::RanBy(RanBy { tab: None, ran_by: "unknown".into(), agent_involved: false }));
        };
        let t = &self.tabs[&n];
        let ran_by = t.current().map(|r| r.ran_by.clone()).unwrap_or_else(|| {
            let mut by = t.contributors.clone();
            by.dedup();
            if by.is_empty() { "you".into() } else { by.join(" and ") }
        });
        let agent_involved = ran_by.split(" and ").any(|p| p != "you");
        ok(Output::RanBy(RanBy { tab: Some(n), ran_by, agent_involved }))
    }

    fn restart_request(&mut self, without_asking: bool) -> Handled {
        if !without_asking {
            let busy: Vec<String> = self
                .tabs
                .keys()
                .filter_map(|n| self.running_description(*n).map(|d| format!("tab {n} is running {d}")))
                .collect();
            if !busy.is_empty() {
                return err(
                    ErrorKind::NeedsConfirmation,
                    format!(
                        "Restarting stops what's running: {}. Open tabs come back afterwards, with their output and folders. Restart anyway? `ctx restart server without asking`",
                        busy.join(", ")
                    ),
                );
            }
        }
        self.restart = true;
        self.quit = true;
        let n = self.tabs.len();
        done(if n == 0 {
            "Restarting the server.".to_string()
        } else {
            format!("Restarting the server. The {n} open tab{} will be reopened.", if n == 1 { "" } else { "s" })
        })
    }

    // ----- read -----

    fn read(&mut self, key: usize, tab: &TabRef, what: ReadWhat, colors: bool, max_lines: Option<u32>) -> Handled {
        let n = match self.resolve_any(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let name = self.tab_name(n);
        let words = match &name {
            Some(nm) => quote(nm),
            None => format!("tab {n}"),
        };
        match what {
            ReadWhat::Screen | ReadWhat::LastLines(_) | ReadWhat::Everything => {
                let (lines, total) = if let Some(t) = self.tabs.get_mut(&n) {
                    t.unread_lines = 0;
                    match what {
                        ReadWhat::Screen => {
                            let s = t.screen_text(colors);
                            let len = s.len() as u64;
                            (s, len)
                        }
                        ReadWhat::LastLines(k) => t.last_lines(k as usize, true),
                        _ => t.last_lines(usize::MAX, true),
                    }
                } else {
                    let h = match History::load(&self.paths.tab_log(n), self.tz) {
                        Ok(h) => h,
                        Err(e) => return err(ErrorKind::Failed, format!("couldn't read tab {n}'s record: {e}")),
                    };
                    let total = h.transcript.len() as u64;
                    let take = match what {
                        ReadWhat::Screen => h.rows.max(24) as usize,
                        ReadWhat::LastLines(k) => k as usize,
                        _ => usize::MAX,
                    };
                    let skip = h.transcript.len().saturating_sub(take);
                    (h.transcript[skip..].to_vec(), total)
                };
                let shown = lines.len() as u64;
                let (lines, note) =
                    cap_lines(lines, max_lines.map(|m| m as usize), &format!("ctx read everything in {words}"));
                let (lines, events) = present(lines, colors);
                let note = note.or_else(|| {
                    if matches!(what, ReadWhat::LastLines(_)) && total > shown {
                        Some(format!(
                            "showing the last {} of {} lines; ctx read everything in {words} for all",
                            thousands(shown),
                            thousands(total)
                        ))
                    } else {
                        None
                    }
                });
                ok(Output::Text(TextOutput { tab: n, tab_name: name, lines, events, total_lines: total, note }))
            }
            ReadWhat::LastCommands(k) => {
                let max = max_lines.unwrap_or(self.config.run_max_lines) as usize;
                let commands = self.command_records(n, Some(k as usize), colors, max, true);
                if commands.is_empty() {
                    return err(
                        ErrorKind::NoSuchTab,
                        format!(
                            "No commands have run in tab {n} yet{}.",
                            if self.tabs.get(&n).is_some_and(|t| !t.integration) {
                                " that ctx could see (no shell-integration marks in this tab)"
                            } else {
                                ""
                            }
                        ),
                    );
                }
                ok(Output::CommandsWithOutput(CommandOutputs { tab: n, tab_name: name, commands }))
            }
            ReadWhat::Command(c) => {
                let max = max_lines.unwrap_or(self.config.run_max_lines) as usize;
                let all = self.command_records(n, None, colors, max, true);
                match all.into_iter().find(|r| r.number == c) {
                    Some(r) => {
                        ok(Output::CommandsWithOutput(CommandOutputs { tab: n, tab_name: name, commands: vec![r] }))
                    }
                    None => err(
                        ErrorKind::NoSuchTab,
                        format!("Tab {n} has no command {c}. `ctx list commands in tab {n}` lists them."),
                    ),
                }
            }
        }
    }

    /// Commands with their outputs: from the record on disk, plus whatever is running now.
    /// `last`: only the last N. Outputs longer than `max` lines are cut to head and tail.
    fn command_records(
        &mut self,
        n: u64,
        last: Option<usize>,
        colors: bool,
        max: usize,
        events: bool,
    ) -> Vec<CommandRecord> {
        if let Some(t) = self.tabs.get_mut(&n) {
            t.flush(now_ms());
        }
        let Ok(h) = History::load(&self.paths.tab_log(n), self.tz) else { return Vec::new() };
        let tab_words = match self.tab_name(n) {
            Some(nm) => quote(&nm),
            None => format!("tab {n}"),
        };
        let mut out: Vec<CommandRecord> = Vec::new();
        let running_now: Vec<u64> =
            self.tabs.get(&n).map(|t| t.running.iter().map(|r| r.number).collect()).unwrap_or_default();
        let skip = last.map(|l| h.commands.len().saturating_sub(l)).unwrap_or(0);
        for c in h.commands.iter().skip(skip) {
            let mut output: Vec<String> = c.output.clone();
            // Live rows of the command running now.
            if running_now.contains(&c.number)
                && let Some(t) = self.tabs.get(&n)
                && t.current().is_some_and(|r| r.number == c.number)
            {
                if let Some(r) = t.current() {
                    output.extend(r.saved_tail.lines());
                }
                output.extend(t.live_rows(true));
            }
            let total = output.iter().filter(|l| !l.starts_with(EVENT_MARK)).count() as u64;
            let raw: Vec<String> = output.into_iter().filter(|l| events || !l.starts_with(EVENT_MARK)).collect();
            let (raw, mut note) = cap_lines(raw, Some(max), &format!("ctx read command {} in {tab_words}", c.number));
            let (shown, event_lines) = present(raw, colors);
            if c.dropped_lines > 0 {
                let extra = format!(
                    "{} lines in the middle weren't saved (the per-command limit is {} MB)",
                    thousands(c.dropped_lines),
                    self.config.saved_output_mb_per_command
                );
                note = Some(match note {
                    Some(n) => format!("{n}; {extra}"),
                    None => extra,
                });
            }
            out.push(CommandRecord {
                number: c.number,
                command: c.text.clone(),
                location: c.location.clone(),
                ran_by: c.ran_by.clone(),
                exit_status: c.exit_status,
                started_at: iso_utc(c.started_ms),
                finished_at: c.finished_ms.map(iso_utc),
                took_seconds: c.finished_ms.map(|f| (f - c.started_ms) as f64 / 1000.0),
                approximate: c.approximate,
                full_screen: c.full_screen,
                output: shown,
                events: event_lines,
                output_lines: total,
                note,
            });
        }
        out
    }

    // ----- find -----

    fn find(&mut self, key: usize, text: &str, filter: Filter, limit: u32) -> Handled {
        if text.trim().is_empty() {
            return err(ErrorKind::NotAllowed, "Find what? ctx find \"<text>\"");
        }
        let tab = match &filter.tab {
            Some(t) => match self.resolve_any(key, t) {
                Ok(n) => Some(n),
                Err(e) => return Handled::Reply(Response::Error(e)),
            },
            None => None,
        };
        let ms = now_ms();
        for t in self.tabs.values_mut() {
            t.flush(ms);
        }
        let narrow = Narrow {
            tab,
            folder: filter.folder.clone(),
            by: filter.by.clone(),
            since_ms: filter.since.map(|s| s * 1000),
        };
        let needle = text.to_lowercase();
        let limit = limit.max(1) as usize;
        let mut hits: Vec<(i64, FindHit)> = Vec::new();
        let mut total = 0u64;
        // Names.
        if narrow.by.is_none() && narrow.folder.is_none() {
            for row in self.index.search_names(text, 50).unwrap_or_default() {
                if tab.is_some_and(|t| t != row.number)
                    || narrow.since_ms.is_some_and(|s| row.last_active_ms < s)
                    || !self.sees(key, row.number)
                {
                    continue;
                }
                total += 1;
                hits.push((
                    row.last_active_ms,
                    FindHit {
                        tab: row.number,
                        tab_name: row.name.clone(),
                        found_in: "name".into(),
                        command: None,
                        command_text: None,
                        line: None,
                        ran_by: None,
                        at: iso_utc(row.last_active_ms),
                        text: row.name.clone().unwrap_or_default(),
                        before: vec![],
                        after: vec![],
                    },
                ));
            }
        }
        // Command text.
        for c in self.index.search_commands(text, &narrow, 200).unwrap_or_default() {
            if !self.sees(key, c.tab) {
                continue;
            }
            total += 1;
            hits.push((
                c.started_ms,
                FindHit {
                    tab: c.tab,
                    tab_name: self.tab_name(c.tab),
                    found_in: "command".into(),
                    command: Some(c.number),
                    command_text: Some(c.text.clone()),
                    line: None,
                    ran_by: Some(c.ran_by.clone()),
                    at: iso_utc(c.started_ms),
                    text: format!("{}$ {}", c.location, c.text),
                    before: vec![],
                    after: vec![],
                },
            ));
        }
        // Output, newest tabs first.
        let by_pat = narrow.by.as_ref().map(|b| ctx_store::index::by_pattern(b));
        for row in self.index.candidate_tabs(&narrow).unwrap_or_default() {
            if !self.sees(key, row.number) {
                continue;
            }
            let cmds: HashMap<u64, ctx_store::index::CommandRow> =
                self.index.commands(row.number).unwrap_or_default().into_iter().map(|c| (c.number, c)).collect();
            let mut tab_hits: Vec<(i64, FindHit)> = Vec::new();
            let path = self.paths.tab_log(row.number);
            let _ = search_lines(&path, &needle, |h| {
                let cmd = h.command.and_then(|c| cmds.get(&c));
                if let Some(p) = &by_pat
                    && !cmd.is_some_and(|c| c.ran_by.to_lowercase().contains(p.as_str()))
                {
                    return true;
                }
                if let Some(f) = &narrow.folder
                    && !cmd.is_some_and(|c| {
                        c.folder == *f || c.folder.starts_with(&format!("{}/", f.trim_end_matches('/')))
                    })
                {
                    return true;
                }
                let at = cmd.map(|c| c.started_ms).unwrap_or(row.last_active_ms);
                if narrow.since_ms.is_some_and(|s| at < s) {
                    return true;
                }
                tab_hits.push((
                    at,
                    FindHit {
                        tab: row.number,
                        tab_name: row.name.clone(),
                        found_in: "output".into(),
                        command: h.command,
                        command_text: cmd.map(|c| c.text.clone()),
                        line: Some(h.line),
                        ran_by: cmd.map(|c| c.ran_by.clone()),
                        at: iso_utc(at),
                        text: h.text,
                        before: h.before,
                        after: h.after,
                    },
                ));
                true
            });
            total += tab_hits.len() as u64;
            hits.extend(tab_hits);
            if hits.len() > limit * 20 {
                break;
            }
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.line.cmp(&a.1.line)));
        let shown = hits.len().min(limit);
        let note = if total as usize > shown {
            Some(format!(
                "showing the newest {} of {} matches; narrow with in \"<tab>\", at <folder>, by <who> or since <time>, or say up to {} results",
                shown,
                thousands(total),
                (limit * 5).min(1000)
            ))
        } else {
            None
        };
        ok(Output::Found(FindResults {
            text: text.to_string(),
            hits: hits.into_iter().take(limit).map(|(_, h)| h).collect(),
            total,
            note,
        }))
    }

    // ----- attach and CTX.app -----

    fn attach(&mut self, key: usize, tab: &TabRef, columns: u16, rows: u16) -> Handled {
        let n = match self.resolve(key, tab) {
            Ok(n) => n,
            Err(e) => return Handled::Reply(Response::Error(e)),
        };
        let name = self.tab_name(n);
        self.reply(key, Response::Ok(Output::Attached(Attached { tab: n, tab_name: name })));
        let ms = now_ms();
        let redraw = {
            let t = self.tabs.get_mut(&n).unwrap();
            t.viewers += 1;
            t.unread_lines = 0;
            t.resize(columns.max(20), rows.max(5), ms);
            redraw_bytes(t.term.as_ref())
        };
        if let Some(c) = self.clients.get_mut(&key) {
            c.mode = Mode::Attached(n);
        }
        self.send(key, &StreamOut::Bytes(redraw));
        Handled::Deferred
    }

    /// Send a held-back Enter once the typed text is on screen, or the output has paused for
    /// 100 ms (no echo, e.g. a password prompt), or after 600 ms.
    fn release_enter(&mut self, n: u64, _timer: bool) {
        let due = match self.tabs.get(&n) {
            Some(t) => match &t.pending_enter {
                Some((_, text, at)) => {
                    let echoed = t.cursor_line().ends_with(text.trim_end());
                    let quiet = now_ms() - t.last_output_ms >= 100 && at.elapsed() >= Duration::from_millis(100);
                    echoed || quiet || at.elapsed() >= Duration::from_millis(600)
                }
                None => false,
            },
            None => false,
        };
        if !due {
            return;
        }
        let Some((bytes, _, _)) = self.tabs.get_mut(&n).and_then(|t| t.pending_enter.take()) else { return };
        self.enter_pressed(n);
        if let Some(t) = self.tabs.get_mut(&n) {
            t.to_pty.extend_from_slice(&bytes);
        }
        self.flush_tab(n);
    }

    /// Enter was pressed in tab `n` (before the bytes reach the program).
    fn enter_pressed(&mut self, n: u64) {
        let (ms, tz) = self.cx();
        let cx = Ctx { index: &self.index, config: &self.config, tz, now_ms: ms };
        if let Some(t) = self.tabs.get_mut(&n) {
            t.note_enter(&cx);
        }
    }

    fn on_attached_input(&mut self, key: usize, n: u64, msg: StreamIn) {
        match msg {
            StreamIn::Bytes(b) => {
                if b.contains(&b'\r') {
                    self.enter_pressed(n);
                }
                if let Some(t) = self.tabs.get_mut(&n) {
                    if b.contains(&b'\r') || b.contains(&b'\n') || !b.is_empty() {
                        t.contributors.push("you".into());
                    }
                    t.to_pty.extend_from_slice(&b);
                }
                self.flush_tab(n);
            }
            StreamIn::Resize { columns, rows } => {
                if let Some(t) = self.tabs.get_mut(&n) {
                    t.resize(columns.max(20), rows.max(5), now_ms());
                }
            }
            StreamIn::Detach => {
                if let Some(t) = self.tabs.get_mut(&n) {
                    t.viewers = t.viewers.saturating_sub(1);
                }
                if let Some(c) = self.clients.get_mut(&key) {
                    c.mode = Mode::Requests;
                    c.close_after_flush = true;
                }
            }
            StreamIn::Request { .. }
            | StreamIn::Fed { .. }
            | StreamIn::Lost(_)
            | StreamIn::Ended { .. }
            | StreamIn::Signal(_) => {}
        }
    }

    fn subscribe(&mut self, key: usize, tabs: Vec<u64>) -> Handled {
        let old = match self.clients.get(&key).map(|c| c.mode.clone()) {
            Some(Mode::App(old)) => old,
            _ => Vec::new(),
        };
        for t in &old {
            if let Some(tab) = self.tabs.get_mut(t) {
                tab.viewers = tab.viewers.saturating_sub(1);
            }
        }
        for t in &tabs {
            if let Some(tab) = self.tabs.get_mut(t) {
                tab.viewers += 1;
                tab.unread_lines = 0;
            }
            self.dirty.insert(*t);
        }
        if let Some(c) = self.clients.get_mut(&key) {
            c.mode = Mode::App(tabs.clone());
        }
        // First update of each subscribed tab is a full screen.
        for t in &tabs {
            if let Some(update) = self.tabs.get_mut(t).and_then(|tab| crate::screen::update(tab, true)) {
                self.send(key, &StreamOut::Screen(update));
            }
        }
        if let Some(n) = self.pending_show.take() {
            self.send(key, &StreamOut::Show { tab: n });
        }
        let list = self.tab_list();
        self.send(key, &StreamOut::TabsChanged(list));
        done("Subscribed.")
    }

    fn app_input(&mut self, _key: usize, n: u64, input: AppInput) -> Handled {
        let Some(t) = self.tabs.get_mut(&n) else {
            return err(ErrorKind::NoSuchTab, format!("Tab {n} isn't open."));
        };
        match input {
            AppInput::Key { key, text } if key == "enter" || key == "return" => {
                let bytes = t.term.encode_key(&key).or_else(|| text.map(|s| s.into_bytes())).unwrap_or_default();
                t.contributors.push("you".into());
                self.enter_pressed(n);
                if let Some(t) = self.tabs.get_mut(&n) {
                    t.to_pty.extend_from_slice(&bytes);
                }
            }
            AppInput::Key { key, text } => {
                let bytes = t.term.encode_key(&key).or_else(|| text.map(|s| s.into_bytes())).unwrap_or_default();
                if key == "enter" || key == "return" || !bytes.is_empty() {
                    t.contributors.push("you".into());
                }
                t.to_pty.extend_from_slice(&bytes);
            }
            AppInput::Text(s) => {
                t.contributors.push("you".into());
                t.to_pty.extend_from_slice(s.as_bytes());
            }
            AppInput::Paste(s) => {
                t.contributors.push("you".into());
                let b = t.term.encode_paste(&s);
                t.to_pty.extend_from_slice(&b);
            }
            AppInput::Resize { columns, rows } => {
                t.resize(columns.max(20), rows.max(5), now_ms());
                self.dirty.insert(n);
            }
            AppInput::Focus(f) => {
                if t.term.focus_reporting() {
                    t.to_pty.extend_from_slice(if f { b"\x1b[I" } else { b"\x1b[O" });
                }
            }
            AppInput::Mouse(m) => {
                let b = t.term.encode_mouse(&m);
                t.to_pty.extend_from_slice(&b);
            }
        }
        // The screen changes when the program answers, not when input goes in.
        self.flush_tab(n);
        Handled::Reply(Response::Ok(Output::Done(Done { message: String::new() })))
    }

    fn set_look(&mut self, n: u64, look: Look) -> Handled {
        let Some(t) = self.tabs.get_mut(&n) else {
            return err(ErrorKind::NoSuchTab, format!("Tab {n} isn't open."));
        };
        if t.look.as_ref() != Some(&look) {
            t.term.set_look(&look);
            t.look = Some(look);
            if let Some(r) = t.render.as_mut() {
                r.force_full = true;
            }
            self.dirty.insert(n);
        }
        done("")
    }

    fn tab_palette(t: &Tab) -> [[u8; 3]; 256] {
        match &t.look {
            Some(l) => ctx_protocol::sgr::full_palette(&l.palette),
            None => ctx_protocol::sgr::full_palette(&ctx_protocol::sgr::DEFAULT_ANSI),
        }
    }

    fn history(&mut self, n: u64, from: Option<u64>, count: u32) -> Handled {
        let Some(t) = self.tabs.get(&n) else {
            return err(ErrorKind::NoSuchTab, format!("Tab {n} isn't open."));
        };
        let first = t.cold.dropped_lines;
        let end = first + t.cold.len() as u64;
        let count = (count as u64).min(10_000);
        let from = from.unwrap_or(end.saturating_sub(count)).clamp(first, end);
        let upto = (from + count).min(end);
        let palette = Self::tab_palette(t);
        let lines = t
            .cold
            .range((from - first) as usize, (upto - first) as usize)
            .into_iter()
            .map(|l| match ctx_store::record::split_event_line(&l) {
                Some((_, text)) => {
                    let mut runs = ctx_protocol::sgr::runs(text, &palette);
                    crate::screen::measure_cells(&mut runs);
                    HistoryLine { runs, event: true }
                }
                None => {
                    let mut runs = ctx_protocol::sgr::runs(&l, &palette);
                    crate::screen::measure_cells(&mut runs);
                    HistoryLine { runs, event: false }
                }
            })
            .collect();
        ok(Output::History(HistoryLines { tab: n, first, end, from, lines }))
    }

    fn search_tab(&mut self, n: u64, text: &str, limit: u32) -> Handled {
        let Some(t) = self.tabs.get(&n) else {
            return err(ErrorKind::NoSuchTab, format!("Tab {n} isn't open."));
        };
        let needle: Vec<char> = text.to_lowercase().chars().collect();
        let mut matches = Vec::new();
        let mut more = false;
        if needle.is_empty() {
            return ok(Output::TabMatches(TabMatches { tab: n, matches, more }));
        }
        let scan = |place: MatchPlace, line: &str, matches: &mut Vec<TabMatch>| -> bool {
            let hay: Vec<char> = ctx_store::ansi::strip(line).to_lowercase().chars().collect();
            let mut i = 0;
            while i + needle.len() <= hay.len() {
                if hay[i..i + needle.len()] == needle[..] {
                    if matches.len() >= limit as usize {
                        return false;
                    }
                    matches.push(TabMatch { place, start: i as u32, end: (i + needle.len()) as u32 });
                    i += needle.len();
                } else {
                    i += 1;
                }
            }
            true
        };
        let first = t.cold.dropped_lines;
        'outer: {
            for (i, l) in t.cold.all().iter().enumerate() {
                let l = ctx_store::record::split_event_line(l).map(|(_, t)| t).unwrap_or(l);
                if !scan(MatchPlace::History(first + i as u64), l, &mut matches) {
                    more = true;
                    break 'outer;
                }
            }
            let top = t.term.active_top();
            for y in 0..t.rows {
                let row = t.term.row(top + y as u64, false);
                if !scan(MatchPlace::Screen(y), &row, &mut matches) {
                    more = true;
                    break 'outer;
                }
            }
        }
        ok(Output::TabMatches(TabMatches { tab: n, matches, more }))
    }

    /// Tell CTX.app that another client typed into or read a tab.
    fn push_activity(&mut self, entry: ActivityEntry) {
        let apps: Vec<usize> =
            self.clients.iter().filter(|(_, c)| matches!(c.mode, Mode::App(_))).map(|(k, _)| *k).collect();
        for k in apps {
            self.send(k, &StreamOut::Activity(entry.clone()));
        }
    }

    /// The windows and their tabs, kept on disk whenever they change, so a crash or a reboot
    /// (which skip `shutdown`) still knows which window each tab was in.
    fn save_layout(&mut self) {
        let layout: Vec<(u64, Option<String>, Vec<u64>)> =
            self.windows.iter().map(|w| (w.number, w.name.clone(), w.tabs.clone())).collect();
        if layout != self.saved_layout {
            if let Ok(b) = serde_json::to_vec(&layout) {
                let _ = std::fs::write(self.paths.layout(), b);
            }
            self.saved_layout = layout;
        }
    }

    fn broadcast_tabs(&mut self) {
        self.save_layout();
        let apps: Vec<usize> =
            self.clients.iter().filter(|(_, c)| matches!(c.mode, Mode::App(_))).map(|(k, _)| *k).collect();
        if apps.is_empty() {
            return;
        }
        let list = self.tab_list();
        for k in apps {
            self.send(k, &StreamOut::TabsChanged(list.clone()));
        }
    }

    fn send_screen_updates(&mut self) {
        if self.dirty.is_empty() || self.last_frame.elapsed() < Duration::from_millis(8) {
            return;
        }
        let dirty: Vec<u64> = std::mem::take(&mut self.dirty).into_iter().collect();
        let apps: Vec<(usize, Vec<u64>)> = self
            .clients
            .iter()
            .filter_map(|(k, c)| if let Mode::App(t) = &c.mode { Some((*k, t.clone())) } else { None })
            .collect();
        if apps.is_empty() {
            return;
        }
        for n in dirty {
            let Some(update) = self.tabs.get_mut(&n).and_then(|t| crate::screen::update(t, false)) else { continue };
            for (k, tabs) in &apps {
                if tabs.contains(&n) {
                    self.send(*k, &StreamOut::Screen(update.clone()));
                    // Only frames that carry something count towards the one-per-8 ms limit.
                    self.last_frame = Instant::now();
                }
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Tab I/O
    // -----------------------------------------------------------------------------------------

    fn on_tab_readable(&mut self, n: u64) {
        let mut buf = vec![0u8; 16384];
        let mut ended = false;
        let mut total = 0usize;
        loop {
            let Some(fd) = self.tabs.get(&n).map(|t| t.fd()) else { return };
            match sys::read_fd(fd, &mut buf) {
                Ok(0) => {
                    ended = true;
                    break;
                }
                Ok(k) => {
                    total += k;
                    self.on_tab_output(n, &buf[..k]);
                    // Be fair to other tabs: at most 32 KB per turn.
                    if total >= 32 * 1024 {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    // EIO: every process holding the terminal has exited.
                    ended = true;
                    break;
                }
            }
        }
        if ended && self.tabs.contains_key(&n) {
            self.end_tab(n, "closed");
            return;
        }
        // The terminal had room again: more of a piped program's output.
        self.flush_feed(n);
    }

    /// Write a piped tab's pending output to its terminal, as much as fits. The last of it, after
    /// the program ends, is a mark that ends the tab once the tab has read it (see `piped-end`).
    fn flush_feed(&mut self, n: u64) {
        let Some(f) = self.tabs.get_mut(&n).and_then(|t| t.feed.as_mut()) else { return };
        while !f.pending.is_empty()
            && let Some(fd) = f.slave.as_ref().map(|s| s.as_raw_fd())
        {
            match sys::write_fd(fd, &f.pending) {
                Ok(k) => {
                    f.pending.drain(..k);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    /// `Request::RunPiped`: run the program as this server's child, on the asker's own pipes, so
    /// it is inside this server's fences with every other program of the account. The server's
    /// piped runner (`ctx piped-runner`) runs it and feeds its piped tab; the asker waits for
    /// `Output::Exited`.
    fn run_piped(&mut self, key: usize, argv: Vec<String>, folder: String, env: Vec<(String, String)>) -> Handled {
        let Some(c) = self.clients.get_mut(&key) else { return Handled::Deferred };
        // Only this server's own account: an agent reaching your server through its door must
        // never get a program run as you.
        if sys::peer_uid(c.stream.as_raw_fd()) != Some(sys::uid()) {
            c.fds.clear();
            return err(ErrorKind::NotAllowed, "Only this server's own account may run programs through it.");
        }
        if c.fds.len() != 3 || argv.is_empty() {
            c.fds.clear();
            return err(ErrorKind::Failed, "A piped run needs a program and its three standard streams.");
        }
        let mut fds = std::mem::take(&mut c.fds).into_iter();
        let (stdin, stdout, stderr) = (fds.next().unwrap(), fds.next().unwrap(), fds.next().unwrap());
        let mut cmd = std::process::Command::new(&self.server_exe);
        cmd.arg("piped-runner").args(&argv).env_clear().envs(env).stdin(stdin).stdout(stdout).stderr(stderr);
        if std::path::Path::new(&folder).is_dir() {
            cmd.current_dir(&folder);
        }
        {
            use std::os::unix::process::CommandExt;
            // Its own session, as the asker's program was: the server's signals aren't its.
            // SAFETY: setsid is async-signal-safe.
            unsafe {
                cmd.pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) });
            }
        }
        match cmd.spawn() {
            Ok(child) => {
                let pid = child.id() as i32;
                // Reaped by the server's SIGCHLD loop, which answers the asker.
                std::mem::forget(child);
                if let Some(c) = self.clients.get_mut(&key) {
                    c.mode = Mode::RunPiped(pid);
                    c.waiting = true;
                }
                Handled::Deferred
            }
            Err(e) => err(ErrorKind::Failed, format!("couldn't start the piped runner: {e}")),
        }
    }

    /// `Request::Piped`: open a tab that shows a program running on pipes; this connection then
    /// feeds it.
    fn piped_tab(&mut self, key: usize, command: String, folder: String) -> Handled {
        let Some(pid) = self.clients.get(&key).and_then(|c| sys::peer_pid(c.stream.as_raw_fd())) else {
            return err(ErrorKind::Failed, "couldn't tell which program is asking".to_string());
        };
        let w = self.default_window(key);
        let by = self.clients.get(&key).map(|c| c.identity.ran_by()).unwrap_or_else(|| "you".into());
        let owner = self.principal(key).map(str::to_string);
        self.piping = Some(pid);
        let opened = self.spawn_tab(None, w, &folder, None, &by, owner, None);
        self.piping = None;
        match opened {
            Ok(o) => {
                let n = o.tab.unwrap_or(0);
                if let Some(f) = self.tabs.get_mut(&n).and_then(|t| t.feed.as_mut()) {
                    // The command as a shell would mark it: its line, then its output.
                    f.pending.extend_from_slice(b"\x1b]133;A\x07\x1b]133;B\x07");
                    // Control characters would end the marks early.
                    let line: String = command.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
                    f.pending.extend_from_slice(line.as_bytes());
                    f.pending.extend_from_slice(b"\n");
                    f.pending.extend_from_slice(format!("\x1b]6973;cmd;{line}\x07").as_bytes());
                    f.pending.extend_from_slice(b"\x1b]133;C\x07");
                }
                self.flush_feed(n);
                if let Some(c) = self.clients.get_mut(&key) {
                    c.mode = Mode::Piped(n);
                }
                Handled::Reply(Response::Ok(Output::Opened(o)))
            }
            Err(e) => {
                self.windows.retain(|w| !w.tabs.is_empty());
                Handled::Reply(Response::Error(e))
            }
        }
    }

    fn on_tab_output(&mut self, n: u64, data: &[u8]) {
        let (ms, tz) = self.cx();
        let fx = {
            let Some(t) = self.tabs.get_mut(&n) else { return };
            let cx = Ctx { index: &self.index, config: &self.config, tz, now_ms: ms };
            let fx = t.process_output(data, &cx);
            t.refresh_password_input();
            fx
        };
        // A new program in front (it printed, so it's there now): clients show its name.
        let foreground_changed = self.tabs.get_mut(&n).is_some_and(|t| {
            let fg = sys::foreground_pgid(t.fd());
            std::mem::replace(&mut t.shown_foreground, fg) != fg
        });
        // Attached terminals get the raw output (minus ctx's private reports).
        let attached: Vec<usize> =
            self.clients.iter().filter(|(_, c)| c.mode == Mode::Attached(n)).map(|(k, _)| *k).collect();
        if !attached.is_empty() {
            let clean = strip_private(data);
            for k in attached {
                self.send(k, &StreamOut::Bytes(clean.clone()));
            }
        }
        if !fx.replies.is_empty()
            && let Some(t) = self.tabs.get_mut(&n)
        {
            t.to_pty.extend_from_slice(&fx.replies);
        }
        if fx.title_changed
            || fx.folder_changed
            || !fx.started.is_empty()
            || !fx.finished.is_empty()
            || fx.prompt
            || foreground_changed
        {
            self.broadcast_tabs();
        }
        if let Some(c) = &fx.clipboard {
            let apps: Vec<usize> =
                self.clients.iter().filter(|(_, cl)| matches!(cl.mode, Mode::App(_))).map(|(k, _)| *k).collect();
            for k in apps {
                self.send(k, &StreamOut::Clipboard { tab: n, text: c.clone() });
            }
        }
        self.dirty.insert(n);
        self.enforce_memory(n);
        self.check_waiters(n, &fx);
        self.release_enter(n, false);
        self.confirm_typed(Some(n));
        if fx.prompt {
            self.replay_starting(false);
        }
        self.flush_tab(n);
        if fx.piped_end {
            self.end_tab(n, "closed");
        }
    }

    fn flush_tab(&mut self, n: u64) {
        let Some(t) = self.tabs.get_mut(&n) else { return };
        // Nothing reads a piped tab's terminal: keys and pastes go nowhere.
        if t.feed.is_some() {
            t.to_pty.clear();
        }
        while !t.to_pty.is_empty() {
            match sys::write_fd(t.fd(), &t.to_pty) {
                Ok(k) => {
                    t.to_pty.drain(..k);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let want_write = !t.to_pty.is_empty();
        self.poller.modify(t.fd(), want_write);
    }

    /// Keep scrollback within its budgets: per tab, then in total (least recently viewed first).
    fn enforce_memory(&mut self, n: u64) {
        let per_tab = (self.config.scrollback_mb_per_tab * 1024.0 * 1024.0) as usize;
        if let Some(t) = self.tabs.get_mut(&n) {
            t.cold.enforce(per_tab);
        }
        let total_max = (self.config.scrollback_mb_total * 1024.0 * 1024.0) as usize;
        let mut total: usize = self.tabs.values().map(|t| t.cold.bytes()).sum();
        if total <= total_max {
            return;
        }
        let mut order: Vec<(i64, u64)> =
            self.tabs.values().map(|t| (if t.viewers > 0 { i64::MAX } else { t.last_output_ms }, t.number)).collect();
        order.sort();
        for (_, tn) in order {
            while total > total_max {
                let Some(t) = self.tabs.get_mut(&tn) else { break };
                let freed = t.cold.drop_oldest();
                if freed == 0 {
                    break;
                }
                total -= freed;
            }
            if total <= total_max {
                break;
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Waiters
    // -----------------------------------------------------------------------------------------

    fn check_waiters(&mut self, n: u64, fx: &Effects) {
        let mut i = 0;
        while i < self.waiters.len() {
            if self.waiters[i].tab != n {
                i += 1;
                continue;
            }
            let mut fire = false;
            {
                let t = &self.tabs[&n];
                let w = &mut self.waiters[i];
                match &mut w.kind {
                    WaitKind::Run { number, wait, sent_at, .. } => {
                        if number.is_none() {
                            if let Some(s) = fx.started.first() {
                                *number = Some(*s);
                                if !*wait {
                                    fire = true;
                                }
                            } else if (fx.prompt_without_command.is_some() || fx.prompt)
                                && sent_at.elapsed() < Duration::from_secs(3600)
                            {
                                // The shell refused the line and is back at the prompt: a syntax
                                // error ends with a command-end mark; bash's "event not found"
                                // (history expansion) runs no PROMPT_COMMAND, so only the new
                                // prompt's own mark says so.
                                fire = true;
                            }
                        }
                        if let Some(num) = number
                            && fx.finished.iter().any(|(f, _)| f == num)
                        {
                            fire = true;
                        }
                    }
                    WaitKind::Idle => {
                        // Idle once the prompt is back: a wait that starts after the command
                        // ended but before the prompt arrived has no command left to see finish.
                        if (fx.prompt || !fx.finished.is_empty()) && !t.busy() {
                            fire = true;
                        }
                    }
                    WaitKind::Shows { text, seen } => {
                        if t.output_seq > *seen {
                            let needle = text.to_lowercase();
                            // Look at recent lines (new output is near the bottom).
                            let mut lines = t.recent_output(t.rows as usize * 2 + fx.new_lines as usize);
                            if t.term.full_screen() {
                                lines.extend(t.screen_text(false)); // see above: drawn, not printed
                            }
                            if lines.iter().any(|l| l.to_lowercase().contains(&needle)) {
                                fire = true;
                            }
                        }
                    }
                    WaitKind::Quiet { .. } => {}
                    WaitKind::Ready { .. } => fire = fx.prompt || t.integration,
                }
            }
            if fire {
                let w = self.waiters.remove(i);
                self.fire_waiter_with(w, now_ms(), fx);
            } else {
                i += 1;
            }
        }
    }

    fn fire_waiter(&mut self, w: Waiter, ms: i64) {
        self.fire_waiter_with(w, ms, &Effects::default());
    }

    fn fire_waiter_with(&mut self, w: Waiter, _ms: i64, fx: &Effects) {
        let timed_out = w.deadline.is_some_and(|d| Instant::now() >= d);
        let waited = w.started.elapsed().as_secs_f64();
        let Some(t) = self.tabs.get(&w.tab) else {
            self.reply(
                w.client,
                Response::Error(ErrorReply::new(ErrorKind::Failed, format!("Tab {} closed while waiting.", w.tab))),
            );
            return;
        };
        let words = tab_ref_words(t);
        let name = t.name.clone();
        let response = match w.kind {
            WaitKind::Ready { opened } => Response::Ok(Output::Opened(opened)),
            WaitKind::Run { command, number, max_lines, colors, wait, .. } => {
                let tab_n = w.tab;
                // The caller sees this output now.
                if let Some(tm) = self.tabs.get_mut(&tab_n) {
                    tm.unread_lines = 0;
                }
                let Some(t) = self.tabs.get(&tab_n) else { return };
                match number {
                    None if timed_out => Response::Error(ErrorReply::new(
                        ErrorKind::TimeLimit,
                        format!(
                            "The command didn't start in tab {tab_n} within the time limit. ctx read {words} shows what's on screen."
                        ),
                    )),
                    None => {
                        // Back at the prompt without a command: show what the shell said.
                        let (lines, _) = t.last_lines(t.rows as usize, colors);
                        let status = fx.prompt_without_command.flatten();
                        let lines: Vec<String> =
                            lines.into_iter().rev().take(10).collect::<Vec<_>>().into_iter().rev().collect();
                        Response::Ok(Output::Ran(RunResult {
                            tab: tab_n,
                            tab_name: name,
                            command_number: None,
                            command,
                            exit_status: status.or(Some(1)),
                            still_running: false,
                            took_seconds: waited,
                            output_lines: lines.len() as u64,
                            output: lines,
                            events: vec![],
                            note: Some("the shell didn't run it (see its message above)".into()),
                        }))
                    }
                    Some(num) => {
                        let finished = t.finished.iter().find(|r| r.number == num);
                        let running = t.running.iter().find(|r| r.number == num);
                        let (mut lines, gap, total, exit, still) = match (finished, running) {
                            (Some(f), _) => {
                                let (l, gap) = f.kept_output();
                                (l, gap, f.total_lines, t.last_exit_for(num), false)
                            }
                            (None, Some(r)) => {
                                let (mut l, gap) = r.kept_output();
                                let live = t.live_rows(true);
                                let extra = live.len() as u64;
                                l.extend(live);
                                (l, gap, r.total_lines + extra, None, true)
                            }
                            _ => (Vec::new(), false, 0, None, false),
                        };
                        let read_all = format!("ctx read command {num} in {words}");
                        let (raw, mut note) = cap_lines(std::mem::take(&mut lines), Some(max_lines), &read_all);
                        let (lines, events) = present(raw, colors);
                        if gap && note.is_none() {
                            note = Some(format!("some lines in the middle are not shown; {read_all} for all"));
                        }
                        let started_only = !wait && still;
                        if still {
                            let msg = if started_only {
                                format!(
                                    "started in tab {tab_n} as command {num}; check on it with: ctx read last command in {words}, or ctx wait until {words} is idle"
                                )
                            } else {
                                format!(
                                    "still running in tab {tab_n}; use ctx wait until {words} is idle, or ctx read last command in {words}"
                                )
                            };
                            note = Some(match note {
                                Some(n) => format!("{n}; {msg}"),
                                None => msg,
                            });
                        }
                        let took = finished.map(|f| f.total_time()).unwrap_or(waited);
                        Response::Ok(Output::Ran(RunResult {
                            tab: tab_n,
                            tab_name: name,
                            command_number: Some(num),
                            command,
                            exit_status: exit,
                            still_running: still,
                            took_seconds: took,
                            output: lines,
                            events,
                            output_lines: total,
                            note,
                        }))
                    }
                }
            }
            WaitKind::Idle => {
                if timed_out {
                    Response::Error(ErrorReply::new(
                        ErrorKind::TimeLimit,
                        format!(
                            "{} is still busy after {}. It keeps running; ctx read last command in {words} shows its output so far.",
                            capital(&t.display_name()),
                            ctx_protocol::time::duration_words(waited)
                        ),
                    ))
                } else {
                    Response::Ok(Output::Waited(WaitResult {
                        tab: w.tab,
                        tab_name: name,
                        condition: "idle".into(),
                        exit_status: t.last_exit,
                        line: None,
                        waited_seconds: waited,
                    }))
                }
            }
            WaitKind::Shows { text, .. } => {
                if timed_out {
                    Response::Error(ErrorReply::new(
                        ErrorKind::TimeLimit,
                        format!(
                            "\"{text}\" didn't appear in {} within {}.",
                            t.display_name(),
                            ctx_protocol::time::duration_words(waited)
                        ),
                    ))
                } else {
                    let needle = text.to_lowercase();
                    let lines = t.recent_output(t.rows as usize * 2 + fx.new_lines as usize);
                    let line = lines.into_iter().rev().find(|l| l.to_lowercase().contains(&needle));
                    Response::Ok(Output::Waited(WaitResult {
                        tab: w.tab,
                        tab_name: name,
                        condition: "shows".into(),
                        exit_status: None,
                        line,
                        waited_seconds: waited,
                    }))
                }
            }
            WaitKind::Quiet { ms } => {
                let quiet_for = now_ms() - t.last_output_ms.max(w_started_ms(&w)) >= ms as i64;
                if timed_out && !quiet_for {
                    Response::Error(ErrorReply::new(
                        ErrorKind::TimeLimit,
                        format!(
                            "{} kept printing for {}.",
                            capital(&t.display_name()),
                            ctx_protocol::time::duration_words(waited)
                        ),
                    ))
                } else {
                    Response::Ok(Output::Waited(WaitResult {
                        tab: w.tab,
                        tab_name: name,
                        condition: "quiet".into(),
                        exit_status: None,
                        line: None,
                        waited_seconds: waited,
                    }))
                }
            }
        };
        self.reply_with_id(w.client, w.id, response);
    }

    // -----------------------------------------------------------------------------------------
    // Maintenance and shutdown
    // -----------------------------------------------------------------------------------------

    /// Retention: closed tabs older than `keep_closed_tabs_days`, then the oldest until the
    /// saved total fits `saved_total_gb`.
    fn prune(&mut self) {
        let now = now_ms();
        let max_age = self.config.keep_closed_tabs_days as i64 * 86_400_000;
        let max_bytes = (self.config.saved_total_gb * 1024.0 * 1024.0 * 1024.0) as u64;
        let closed = self.index.closed_oldest_first().unwrap_or_default();
        let size_of = |n: u64| std::fs::metadata(self.paths.tab_log(n)).map(|m| m.len()).unwrap_or(0);
        let mut total: u64 = std::fs::read_dir(self.paths.tabs())
            .map(|d| d.filter_map(|e| e.ok()?.metadata().ok()).map(|m| m.len()).sum())
            .unwrap_or(0);
        for row in closed {
            let too_old = now - row.closed_ms.unwrap_or(row.last_active_ms) > max_age;
            if too_old || total > max_bytes {
                total = total.saturating_sub(size_of(row.number));
                let _ = std::fs::remove_file(self.paths.tab_log(row.number));
                let _ = std::fs::remove_file(self.paths.tab_history(row.number));
                let _ = self.index.forget(row.number);
            }
        }
    }

    fn shutdown(&mut self) {
        let state = SavedState {
            reopen: if self.restart { self.tabs.keys().copied().collect() } else { Vec::new() },
            windows: self.windows.iter().map(|w| (w.number, w.name.clone(), w.tabs.clone())).collect(),
            last_open: self.tabs.keys().copied().collect(),
        };
        if let Ok(b) = serde_json::to_vec(&state) {
            let _ = std::fs::write(self.paths.state(), b);
        }
        let numbers: Vec<u64> = self.tabs.keys().copied().collect();
        let reason = "interrupted";
        for n in numbers {
            if let Some(t) = self.tabs.get(&n) {
                sys::kill(t.launch_pid, libc::SIGHUP);
                if let Some(pg) = sys::foreground_pgid(t.fd()) {
                    sys::kill_group(pg, libc::SIGHUP);
                }
            }
            self.end_tab(n, reason);
        }
        self.flush_all_clients();
        let _ = std::fs::remove_file(self.paths.socket());
    }
}

pub static TERMINATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn w_started_ms(w: &Waiter) -> i64 {
    now_ms() - w.started.elapsed().as_millis() as i64
}

struct Reopening {
    env: BTreeMap<String, String>,
    hidden_env: Vec<String>,
    transcript: Vec<String>,
    reason: Option<String>,
    last_active_ms: i64,
    history_file: Option<String>,
    prefill: Option<String>,
    next_command: u64,
    opened_by: String,
    owner: Option<String>,
    opened_ms: i64,
    columns: u16,
    rows: u16,
    /// Set for a copy (`open tab like`): the tab copied and its name.
    copied_from: Option<(u64, Option<String>)>,
    /// The tab it was a child of.
    parent: Option<u64>,
}

/// Variables that belong to the old process and aren't restored.
fn skip_on_reopen(k: &str) -> bool {
    matches!(k, "PWD" | "OLDPWD" | "SHLVL" | "TMPDIR" | "SSH_AUTH_SOCK" | "_" | "ZDOTDIR")
        || k.starts_with("TERM")
        || k.starts_with("CTX_")
        || k.starts_with("XPC_")
        || k.starts_with("__CF")
        || k == "COLORTERM"
}

/// Check a tab or window name against the rules.
pub fn check_name(name: &str) -> Result<(), String> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 64 {
        return Err("A name is 1 to 64 characters long.".into());
    }
    if let Some(bad) = n.chars().find(|c| !(c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_')) {
        return Err(format!("Names can use letters, digits, spaces, - and _, but not \"{bad}\"."));
    }
    if !n.chars().any(char::is_alphabetic) {
        return Err("A name needs at least one letter, so it can't be mistaken for a number.".into());
    }
    if ctx_cli::grammar::is_sentence_word(n) {
        return Err(format!(
            "\"{n}\" is one of ctx's sentence words, so it can't be a name. Try a longer name, such as \"{n} tab\"."
        ));
    }
    Ok(())
}

fn ctx_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + usize::from(a[i - 1] != b[j - 1]));
        }
        prev = cur;
    }
    prev[b.len()]
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// How to name a tab in a suggested sentence.
/// Keep typed text out of a log line: it went to a password prompt.
fn hide_typed(line: &mut LogLine, n: u64, r: &Request, then_press: Option<&str>) {
    line.typed = None;
    line.typed_hidden = true;
    line.sentence = match r {
        Request::Run { .. } => format!("ctx run in tab {n} [hidden]"),
        _ => match then_press {
            Some(k) => format!("ctx type [hidden] into tab {n} then press {k}"),
            None => format!("ctx type [hidden] into tab {n}"),
        },
    };
}

fn tab_ref_words(t: &Tab) -> String {
    match &t.name {
        Some(n) => quote(n),
        None => format!("tab {}", t.number),
    }
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Cut long output to head and tail, saying how much was skipped and how to see it all.
fn cap_lines(lines: Vec<String>, max: Option<usize>, read_all: &str) -> (Vec<String>, Option<String>) {
    let Some(max) = max else { return (lines, None) };
    if lines.len() <= max || max == 0 {
        return (lines, None);
    }
    let head = max / 2;
    let tail = max - head;
    let skipped = lines.len() - head - tail;
    let mut out: Vec<String> = lines[..head].to_vec();
    out.push(format!("… {} lines skipped …", thousands(skipped as u64)));
    out.extend_from_slice(&lines[lines.len() - tail..]);
    let note = format!(
        "showing the first {} and last {} of {} lines; {read_all} for all",
        thousands(head as u64),
        thousands(tail as u64),
        thousands(lines.len() as u64)
    );
    (out, Some(note))
}

/// Stored lines → lines to show (styled or plain) and where the event lines are.
fn present(raw: Vec<String>, colors: bool) -> (Vec<String>, Vec<EventLine>) {
    let mut events = Vec::new();
    let mut shown = Vec::with_capacity(raw.len());
    for (i, l) in raw.iter().enumerate() {
        if let Some((json, _)) = ctx_store::record::split_event_line(l) {
            events.push(EventLine { line: i as u64 + 1, event: json.to_string() });
        }
        shown.push(display_line(l, colors));
    }
    (shown, events)
}

/// Remove ctx's private OSC reports from bytes going to an attached terminal.
fn strip_private(data: &[u8]) -> Vec<u8> {
    let marker = b"\x1b]6973;";
    if !data.windows(marker.len()).any(|w| w == marker) {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i..].starts_with(marker) {
            let mut j = i + marker.len();
            while j < data.len() && data[j] != 0x07 && !(data[j] == 0x1b && data.get(j + 1) == Some(&b'\\')) {
                j += 1;
            }
            i = if j < data.len() && data[j] == 0x07 { j + 1 } else { j + 2 };
            continue;
        }
        out.push(data[i]);
        i += 1;
    }
    out
}

/// Bytes that redraw a tab's whole state in another terminal (for `attach`).
fn redraw_bytes(t: &dyn Terminal) -> Vec<u8> {
    let mut out = b"\x1b[H\x1b[2J\x1b[3J".to_vec();
    if let Some(g) = t.ghostty() {
        let opts = ghostty_vt::fmt::FormatterOptions::new()
            .with_format(ghostty_vt::fmt::Format::Vt)
            .with_unwrap(false)
            .with_trim(false)
            .with_style(true)
            .with_cursor(true)
            .with_modes(true)
            .with_scrolling_region(true)
            .with_keyboard(true)
            .with_pwd(false)
            .with_hyperlink(true)
            .with_charsets(true)
            .with_tabstops(true);
        if let Ok(mut f) = ghostty_vt::fmt::Formatter::new(g, opts)
            && let Ok(bytes) = f.format_alloc()
        {
            out.extend_from_slice(&bytes);
            return out;
        }
    }
    for (i, row) in t.screen(true).iter().enumerate() {
        out.extend_from_slice(format!("\x1b[{};1H{row}", i + 1).as_bytes());
    }
    out
}

/// Writes the shell integration files into the runtime dir, skipping any that are already current.
fn write_shell_files(runtime: &std::path::Path) -> io::Result<()> {
    let zdotdir = runtime.join("zsh");
    std::fs::create_dir_all(&zdotdir)?;
    set_mode(runtime, 0o700);
    // bash tabs: the login files, then the same marks as the remote bash integration.
    let bashrc = format!("{LOCAL_BASHRC}\n{REMOTE_BASH}");
    for (path, text) in [
        (zdotdir.join(".zshenv"), ZSHENV),
        (runtime.join("ctx.zsh"), CTX_ZSH),
        (runtime.join("_ctx"), ZSH_COMPLETION),
        (runtime.join("ctx.bashrc"), bashrc.as_str()),
    ] {
        if std::fs::read(&path).ok().as_deref() != Some(text.as_bytes()) {
            std::fs::write(&path, text)?;
        }
    }
    Ok(())
}

/// Put `dir` first on the environment's PATH.
fn prepend_path(env: &mut Vec<(String, String)>, dir: &Path) {
    match env.iter_mut().find(|(k, _)| k == "PATH") {
        Some((_, p)) => *p = format!("{}:{p}", dir.display()),
        None => env.push(("PATH".into(), format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", dir.display()))),
    }
}

/// The names that hand things to your session from an agent's tab (see the `ctx` crate's
/// bridge.rs): each runs `ctx bridge <name>`.
fn write_bridges(dir: &Path, ctx: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    set_mode(dir, 0o755);
    let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    for name in ["open", "xdg-open", "pbcopy", "pbpaste"] {
        let path = dir.join(name);
        let text = format!("#!/bin/sh\nexec {} bridge {name} \"$@\"\n", q(&ctx.display().to_string()));
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            std::fs::write(&path, text)?;
        }
        set_mode(&path, 0o755);
    }
    Ok(())
}

/// A handed file's name: its last part, no leading dots, something even if empty.
fn handed_name(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or("").trim_start_matches('.').trim();
    if base.is_empty() { "file".into() } else { base.chars().filter(|c| !c.is_control()).collect() }
}

/// Kinds of file that open in a viewer or editor, never run: documents, pictures, sound and video.
/// (An allow list: a new kind of runnable file must not slip through.)
fn opens_safely(name: &str) -> bool {
    const KINDS: &[&str] = &[
        "pdf", "txt", "md", "markdown", "csv", "tsv", "json", "log", "rtf", "html", "htm", "xml", "yaml", "yml",
        "toml", "tex", "bib", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "pages", "numbers",
        "key", "epub", "png", "jpg", "jpeg", "gif", "webp", "heic", "tiff", "tif", "bmp", "svg", "ico", "mp3", "m4a",
        "wav", "aac", "flac", "ogg", "mp4", "m4v", "mov", "webm", "mkv", "avi", "ics", "vcf", "eml",
    ];
    name.rsplit_once('.').is_some_and(|(_, ext)| KINDS.contains(&ext.to_ascii_lowercase().as_str()))
}

fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

/// Commands that set up an environment for the next one (`conda activate x`, `source .venv/bin/activate`).
fn activates_environment(cmd: &str) -> bool {
    let c = cmd.trim();
    c.starts_with("conda activate")
        || c.starts_with("mamba activate")
        || c.starts_with("micromamba activate")
        || c.starts_with("workon ")
        || c.starts_with("pyenv shell")
        || c.starts_with("nvm use")
        || c.starts_with("poetry shell")
        || c.starts_with("pipenv shell")
        || (c.starts_with("source ") || c.starts_with(". ")) && c.contains("activate")
        || c == "nix develop"
}

/// First commands not worth offering (`clear`, `exit`).
fn is_trivial(cmd: &str) -> bool {
    matches!(cmd.trim(), "clear" | "exit" | "reset" | "logout")
}

/// Why `command` is incomplete for `shell` (bash or zsh), or None when it parses or the shell
/// can't be asked. Only incompleteness counts: other syntax errors are the shell's to report.
fn incomplete_command(shell: &str, command: &str) -> Option<String> {
    let name = shell.rsplit('/').next().unwrap_or("");
    if name != "bash" && name != "zsh" {
        return None;
    }
    let out = std::process::Command::new(shell)
        .args(["-n", "-c", command])
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let msg = String::from_utf8_lossy(&out.stderr);
    let incomplete = [
        "unexpected EOF",           // bash: unclosed quote
        "unexpected end of file",   // bash: unclosed if/for/brace
        "delimited by end-of-file", // bash: here-document without its end word
        "unmatched",                // zsh: unmatched " or ' (zsh doesn't tell an unclosed `if` from other errors)
    ];
    if !incomplete.iter().any(|m| msg.contains(m)) {
        return None;
    }
    let line = msg.lines().find(|l| incomplete.iter().any(|m| l.contains(m))).unwrap_or("").trim();
    let line =
        line.split_once(": -c: ").map(|(_, r)| r).or_else(|| line.rsplit_once(": ").map(|(_, r)| r)).unwrap_or(line);
    Some(format!("{name}: {line}"))
}

#[cfg(test)]
mod starter_tests {
    use super::*;

    #[test]
    fn environment_activations() {
        assert!(activates_environment("conda activate ml"));
        assert!(activates_environment("source .venv/bin/activate"));
        assert!(!activates_environment("source ~/.zshrc"));
        assert!(!activates_environment("jupyter lab"));
        assert!(is_trivial("clear") && !is_trivial("ls"));
    }

    #[test]
    fn shell_files_come_back_after_cleanup() {
        let runtime = std::env::temp_dir().join(format!("ctx-shell-files-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&runtime);
        write_shell_files(&runtime).unwrap();
        // What macOS's dirhelper leaves behind: the zsh dir, emptied.
        std::fs::remove_file(runtime.join("zsh/.zshenv")).unwrap();
        std::fs::remove_file(runtime.join("ctx.zsh")).unwrap();
        std::fs::write(runtime.join("_ctx"), "stale").unwrap();
        write_shell_files(&runtime).unwrap();
        assert_eq!(std::fs::read_to_string(runtime.join("zsh/.zshenv")).unwrap(), ZSHENV);
        assert_eq!(std::fs::read_to_string(runtime.join("ctx.zsh")).unwrap(), CTX_ZSH);
        assert_eq!(std::fs::read_to_string(runtime.join("_ctx")).unwrap(), ZSH_COMPLETION);
        // The whole dir gone, as after a manual wipe.
        std::fs::remove_dir_all(&runtime).unwrap();
        write_shell_files(&runtime).unwrap();
        assert!(runtime.join("ctx.bashrc").exists());
        std::fs::remove_dir_all(&runtime).unwrap();
    }
}
