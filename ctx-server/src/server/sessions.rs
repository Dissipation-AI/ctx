//! An agent's tabs close when its session ends (SPEC, "When an agent's session ends").
//!
//! A tab an agent opens belongs to the process the agent runs in: its harness. The kernel says when
//! that process ends, however it does ([`sys::Exits`]). The tab then closes as soon as nothing runs
//! in it and nobody has it on screen. A person who types in it makes it theirs, and it stays.
//!
//! Whose a tab is, is kept on disk as it changes, so the next server knows it too. A tab whose
//! harness can't be found or seen belongs to nobody and never closes by itself.

use super::{LogLine, Server, done};
use crate::activity::Identity;
use crate::sys::{self, Exits, Life, Process};
use ctx_protocol::time::{iso_utc, now_ms};
use ctx_protocol::{ClientKind, Request, TabRef};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::fd::RawFd;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The agent's session a tab belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// The harness.
    pub process: Process,
    /// It has ended.
    pub over: bool,
}

impl Session {
    pub fn of(process: Process) -> Session {
        Session { process, over: false }
    }

    /// With what can be told now about its process.
    pub fn checked(mut self) -> Session {
        self.over |= self.process.life() == Life::Ended;
        self
    }
}

/// What a tab keeps for this besides its [`Session`].
#[derive(Debug, Default)]
pub struct Upkeep {
    /// The command showing the session's transcript, to stop when the session is over.
    follow: Option<String>,
    /// What the shell's own startup files left running (a prompt's helper): it doesn't hold the tab.
    from_startup: Option<Vec<i32>>,
    /// What still runs in the tab of an ended session behind its prompt, and when to look again
    /// without having heard that one of them ended.
    jobs: Option<(Vec<i32>, Instant)>,
}

/// How long before looking again at jobs, some of which can't be watched (another account's).
const LOOK_AGAIN: Duration = Duration::from_secs(60);

pub struct Sessions {
    exits: Exits,
    /// The harnesses that run now, by process id.
    harnesses: HashMap<i32, Process>,
    /// The session a tab being opened now belongs to.
    pub opening: Option<Session>,
    saved: BTreeMap<u64, Session>,
}

impl Sessions {
    pub fn new() -> std::io::Result<Sessions> {
        Ok(Sessions { exits: Exits::new()?, harnesses: HashMap::new(), opening: None, saved: BTreeMap::new() })
    }

    pub fn fd(&self) -> RawFd {
        self.exits.fd()
    }

    /// Know a process as a harness until it ends.
    fn watch(&mut self, p: &Process) -> Life {
        let life = self.exits.watch(p);
        if life == Life::Running {
            self.harnesses.insert(p.pid, p.clone());
        }
        life
    }
}

impl Server {
    /// The session a client acts for: the nearest of these among the processes it was started by.
    ///
    /// - For a hook, or a program that says it's an agent: the first that isn't a shell. A harness
    ///   starts its hooks directly or through a shell, so that is the harness, whatever its name.
    /// - A harness known from an earlier hook or tab, or an agent program ctx recognises by name.
    /// - The shell of a tab: its session, since an agent's commands there are that session's.
    ///
    /// `ctx mcp` lives as long as the session it serves, so it stands for itself. None for a person,
    /// for another account, and when the processes can't be seen.
    pub(super) fn session_of(&mut self, client: i32, kind: ClientKind, who: &Identity) -> Option<Process> {
        if who.principal.is_some() || kind == ClientKind::App {
            return None;
        }
        if kind == ClientKind::Mcp {
            return Process::of(client);
        }
        let unnamed = kind == ClientKind::Hook || who.is_agent && who.pid == client;
        for p in sys::ancestors(client).into_iter().skip(1) {
            if let Some(t) = self.tabs.values().find(|t| t.launch_pid == p.pid) {
                return t.session.as_ref().filter(|s| !s.over).map(|s| s.process.clone());
            }
            if unnamed && !is_shell(&p)
                || self.sessions.harnesses.contains_key(&p.pid)
                || who.is_agent && who.pid == p.pid
            {
                let harness = Process::of(p.pid)?;
                // Commands it starts later, outside any hook, are its too.
                self.sessions.watch(&harness);
                return Some(harness);
            }
        }
        None
    }

    /// A new tab belongs to the session that asked for it.
    pub(super) fn begin_session(&mut self, n: u64) {
        if let Some(s) = self.sessions.opening.clone() {
            self.belongs_to(n, s);
        }
    }

    fn belongs_to(&mut self, n: u64, mut s: Session) {
        s.over |= self.sessions.watch(&s.process) == Life::Ended;
        if let Some(t) = self.tabs.get_mut(&n) {
            t.session = Some(s);
        }
    }

    /// Someone runs, types or presses something in tab `n`. A person makes it theirs. Another
    /// session (or the same one, resumed) takes over a tab whose own has ended.
    pub(super) fn note_use(&mut self, key: usize, n: Option<u64>, r: &Request) {
        if !matches!(r, Request::Run { .. } | Request::Type { .. } | Request::Press { .. }) {
            return;
        }
        let (Some(n), Some(c)) = (n, self.clients.get(&key)) else { return };
        let kind = c.hello.as_ref().map(|h| h.kind);
        let person = !c.identity.is_agent && kind == Some(ClientKind::Cli);
        match c.session.clone() {
            Some(s) if self.tabs.get(&n).and_then(|t| t.session.as_ref()).is_some_and(|s| s.over) => {
                self.belongs_to(n, Session::of(s));
                self.save_sessions();
            }
            None if person => self.keep_for_person(n),
            _ => {}
        }
    }

    /// A person typed in tab `n`: it's theirs, and only they close it.
    pub(super) fn keep_for_person(&mut self, n: u64) {
        if self.tabs.get_mut(&n).is_some_and(|t| t.session.take().is_some()) {
            self.save_sessions();
        }
    }

    /// `Request::Follow`.
    pub(super) fn follow(&mut self, key: usize, tab: &TabRef, command: String) -> super::Handled {
        if let Ok(n) = self.resolve(key, tab)
            && let Some(t) = self.tabs.get_mut(&n)
        {
            t.upkeep.follow = Some(command.clone());
        }
        self.run_command(key, tab, command, false, None, None, false)
    }

    /// `Request::SessionOver`: this tab and those under it, where they belong to the same process.
    pub(super) fn session_over(&mut self, key: usize, tab: &TabRef) -> super::Handled {
        let n = match self.resolve(key, tab) {
            Ok(n) => n,
            Err(e) => return super::Handled::Reply(ctx_protocol::Response::Error(e)),
        };
        let Some(process) = self.tabs[&n].session.as_ref().map(|s| s.process.clone()) else { return done("") };
        let mut tree = vec![n];
        let mut i = 0;
        while let Some(parent) = tree.get(i).copied() {
            let under = self.tabs.values().filter(|t| t.parent == Some(parent)).map(|t| t.number);
            let new: Vec<u64> = under.filter(|n| !tree.contains(n)).collect();
            tree.extend(new);
            i += 1;
        }
        for n in tree {
            if let Some(s) = self.tabs.get_mut(&n).and_then(|t| t.session.as_mut()).filter(|s| s.process == process) {
                s.over = true;
            }
        }
        self.save_sessions();
        done("")
    }

    /// The first prompt of a tab's shell: what already runs beside it is its startup files' doing.
    pub(super) fn note_first_prompt(&mut self, n: u64) {
        if let Some(t) = self.tabs.get_mut(&n).filter(|t| t.session.is_some() && t.upkeep.from_startup.is_none()) {
            t.upkeep.from_startup = Some(sys::beside_the_shell(t.launch_pid));
            t.upkeep.jobs = None;
        }
    }

    /// Every turn of the event loop: note which sessions have ended, and close what they leave.
    pub(super) fn close_ended_sessions(&mut self) {
        let ended = self.sessions.exits.ended();
        if !ended.is_empty() {
            self.sessions.harnesses.retain(|pid, _| !ended.contains(pid));
            for t in self.tabs.values_mut() {
                if let Some(s) = t.session.as_mut().filter(|s| ended.contains(&s.process.pid)) {
                    s.over = true;
                }
                if t.upkeep.jobs.as_ref().is_some_and(|(pids, _)| pids.iter().any(|p| ended.contains(p))) {
                    t.upkeep.jobs = None;
                }
            }
            self.save_sessions();
        }
        let over: Vec<u64> =
            self.tabs.values().filter(|t| t.session.as_ref().is_some_and(|s| s.over)).map(|t| t.number).collect();
        for n in over {
            self.stop_following(n);
            if self.config.close_tabs_of_ended_agents && self.nothing_left(n) {
                self.log_close(n);
                self.close_now(n);
            }
        }
    }

    /// The transcript shown in tab `n` ends with its session.
    fn stop_following(&mut self, n: u64) {
        let Some(t) = self.tabs.get_mut(&n) else { return };
        if t.upkeep.follow.is_some() && t.current().map(|r| &r.text) == t.upkeep.follow.as_ref() {
            t.upkeep.follow = None;
            t.to_pty.push(0x03); // ctrl-c
            self.flush_tab(n);
        }
    }

    /// Nobody has tab `n` on screen or waits for something in it, and nothing runs in it: neither
    /// in front nor behind the prompt (`server &`).
    fn nothing_left(&mut self, n: u64) -> bool {
        let awaited = self.waiters.iter().any(|w| w.tab == n)
            || self.starting.iter().any(|(key, env, ..)| self.request_tab(*key, &env.request) == Some(n));
        let Some(t) = self.tabs.get_mut(&n) else { return false };
        if awaited || t.viewers > 0 || t.busy() || !t.shell_in_front() {
            t.upkeep.jobs = None;
            return false;
        }
        if t.upkeep.jobs.as_ref().is_some_and(|(_, again)| Instant::now() < *again) {
            return false;
        }
        let mut jobs = sys::beside_the_shell(t.launch_pid);
        jobs.retain(|p| !t.upkeep.from_startup.as_ref().is_some_and(|s| s.contains(p)));
        // Each is watched, so its end brings us back here.
        let exits = &mut self.sessions.exits;
        jobs.retain(|p| Process::of(*p).is_some_and(|p| exits.watch(&p) != Life::Ended));
        let none = jobs.is_empty();
        t.upkeep.jobs = (!none).then(|| (jobs, Instant::now() + LOOK_AGAIN));
        none
    }

    fn log_close(&mut self, n: u64) {
        let ms = now_ms();
        let pid = std::process::id() as i32;
        let line = LogLine {
            at: iso_utc(ms),
            at_ms: ms,
            client: format!("ctx (pid {pid})"),
            program: "ctx".into(),
            pid,
            start_us: 0,
            declared_name: None,
            ran_by: format!("ctx (pid {pid})"),
            principal: None,
            sentence: format!("ctx close tab {n} (its agent's session ended)"),
            tab: Some(n),
            typed: None,
            typed_hidden: false,
        };
        self.write_log(line, true);
    }

    // ----- between servers -----

    /// Whose the tabs were when the last server stopped, however it stopped.
    pub(super) fn recorded_sessions(&self) -> BTreeMap<u64, Session> {
        let saved = std::fs::read(self.paths.tab_sessions()).ok();
        let saved: BTreeMap<u64, Session> = saved.and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        saved.into_iter().map(|(n, s)| (n, s.checked())).collect()
    }

    pub(super) fn save_sessions(&mut self) {
        // Tabs that end because the server stops keep theirs, for the next one.
        if !self.quit {
            self.write_sessions();
        }
    }

    /// The server is about to stop. An ended agent's tab that somebody has on screen comes back,
    /// as theirs.
    pub(super) fn sessions_at_stop(&mut self) {
        for t in self.tabs.values_mut().filter(|t| t.viewers > 0) {
            t.session.take_if(|s| s.over);
        }
        self.write_sessions();
    }

    fn write_sessions(&mut self) {
        let now: BTreeMap<u64, Session> =
            self.tabs.values().filter_map(|t| Some((t.number, t.session.clone()?))).collect();
        if now == self.sessions.saved {
            return;
        }
        if let Ok(b) = serde_json::to_vec(&now) {
            let _ = std::fs::write(self.paths.tab_sessions(), b);
        }
        self.sessions.saved = now;
    }
}

/// Whether a process is a shell: its program has the name of one the system lists as a login shell,
/// wherever it's installed.
fn is_shell(p: &sys::ProcInfo) -> bool {
    static NAMES: OnceLock<HashSet<String>> = OnceLock::new();
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    let names = NAMES.get_or_init(|| {
        let listed = std::fs::read_to_string("/etc/shells").unwrap_or_default();
        let listed = listed.lines().map(str::trim).filter(|l| l.starts_with('/')).map(String::from);
        let mut names = HashSet::new();
        for shell in listed.chain(["/bin/sh".into(), "/bin/bash".into(), sys::login_shell()]) {
            // `/bin/sh` is often a link to the shell it really is.
            names.extend(name(Path::new(&shell)));
            names.extend(std::fs::canonicalize(&shell).ok().and_then(|p| name(&p)));
        }
        names
    });
    names.contains(&sys::proc_path(p.pid).and_then(|p| name(&p)).unwrap_or_else(|| p.name.clone()))
}

/// Whether what an attached terminal sent is only its own reports (answers to a program's questions,
/// focus, the mouse), which nobody typed.
pub(super) fn only_reports(mut b: &[u8]) -> bool {
    while !b.is_empty() {
        let len = match b {
            [0x1b, b'[', rest @ ..] => {
                let Some(end) = rest.iter().position(|c| (0x40..=0x7e).contains(c)) else { return false };
                match rest[end] {
                    b'M' if end == 0 => 6, // the old mouse report: three bytes follow
                    b'c' | b'n' | b'y' | b't' | b'R' | b'I' | b'O' | b'M' | b'm' => end + 3,
                    _ => return false,
                }
            }
            // A string (OSC, DCS) up to its end mark.
            [0x1b, b']' | b'P', rest @ ..] => match rest.iter().position(|c| matches!(c, 0x07 | 0x1b)) {
                Some(end) if rest[end] == 0x07 => end + 3,
                Some(end) => end + 4,
                None => return false,
            },
            _ => return false,
        };
        b = &b[len.min(b.len())..];
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_terminals_own_reports_arent_typing() {
        for report in [
            "\x1b[?62;c",
            "\x1b[12;40R",
            "\x1b[I",
            "\x1b[<0;3;4M\x1b[<0;3;4m",
            "\x1b[M !!",
            "\x1b]11;rgb:0/0/0\x07\x1b[O",
        ] {
            assert!(only_reports(report.as_bytes()), "{report:?}");
        }
        for typed in ["a", "\r", "\x03", "\x1b", "\x1b[A", "\x1b[Ix", "\x1b[200~ls\x1b[201~"] {
            assert!(!only_reports(typed.as_bytes()), "{typed:?}");
        }
    }

    #[test]
    fn shells_are_known_wherever_they_are() {
        let me = sys::proc_info(std::process::id() as i32).unwrap();
        assert!(!is_shell(&me));
        let mut sh = std::process::Command::new("/bin/sh")
            .args(["-c", "read x; exit"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(is_shell(&sys::proc_info(sh.id() as i32).unwrap()));
        drop(sh.stdin.take());
        sh.wait().unwrap();
    }
}
