//! Putting a built set of ctx in place, as root: every piece, or none.
//!
//! The new pieces are copied beside the old ones first, and signed and checked there. Then each is
//! renamed into place with the old one kept beside it, the server starts again when the protocol
//! changed, and it and the root helper must answer as the new version. If anything fails, the old
//! pieces are renamed back. A journal lets the next run undo a swap the computer died in.
//!
//! The work runs in a process of its own, in its own session and deaf to hangups: restarting the
//! server ends the tab that `sudo ctx update` may have been typed in.

use super::Set;
use super::pieces::{self, Commits, Places, Running, app_program, build_of, chat_sessions_of, fence_of, test_root};
use ctx_protocol::{COMMIT, PROTOCOL_VERSION, VERSION};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// What launchd calls fence's helper.
const LABEL: &str = "com.ctx-fence.helper";
const SKILLS: &[&str] = &["using-ctx", "interactive-programs"];

/// The account the ctx server runs as.
#[derive(Debug, Clone)]
pub struct Owner {
    pub name: String,
    pub uid: u32,
    pub home: PathBuf,
}

impl Owner {
    pub fn named(name: &str) -> Result<Owner, String> {
        let a = ctx_protocol::peer::account_named(name).ok_or(format!("there's no account \"{name}\""))?;
        Ok(Owner { name: a.name, uid: a.uid, home: a.home })
    }

    /// Whose ctx this is: fence's record says, else whoever typed `sudo`.
    pub fn find() -> Result<Owner, String> {
        if test_root().is_some() {
            let home = PathBuf::from(ctx_server::sys::home());
            return Ok(Owner { name: ctx_server::sys::username(), uid: ctx_server::sys::uid(), home });
        }
        let name = ctx_server::fence::machine()
            .map(|m| m.owner)
            .or_else(|| std::env::var("SUDO_USER").ok())
            .filter(|n| n != "root")
            .ok_or("can't tell whose ctx this is; run it with sudo from your own account")?;
        Owner::named(&name)
    }

    /// `program` run as this account, in its login session (so it reaches its launchd jobs and
    /// its desktop), with nothing to read.
    pub fn command(&self, program: &Path) -> Command {
        let mut c = if ctx_server::sys::uid() == self.uid || test_root().is_some() {
            Command::new(program)
        } else if cfg!(target_os = "macos") {
            let mut c = Command::new("/bin/launchctl");
            c.args(["asuser", &self.uid.to_string(), "/usr/bin/sudo", "-n", "-H", "-u", &self.name, "--"]).arg(program);
            c
        } else {
            let mut c = Command::new("runuser");
            c.args(["-u", &self.name, "--"]).arg(program);
            c.env("HOME", &self.home).env("USER", &self.name).env("LOGNAME", &self.name);
            c
        };
        c.current_dir(if self.home.is_dir() { &self.home } else { Path::new("/") });
        c.stdin(Stdio::null());
        c
    }
}

enum Source {
    File(PathBuf),
    Folder(PathBuf),
    Text(String),
    /// Take what's there away.
    Nothing,
}

struct Item {
    source: Source,
    dest: PathBuf,
    mode: u32,
    /// Leave it the owner's (the app); everything else is root's.
    owners: bool,
}

impl Item {
    fn new(source: Source, dest: &Path, mode: u32) -> Item {
        Item { source, dest: dest.into(), mode, owners: false }
    }
}

/// The new copy, and the kept old one, beside `dest`.
fn beside(dest: &Path, what: &str) -> PathBuf {
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    dest.with_file_name(format!(".{name}.ctx-{what}"))
}

fn remove(p: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(_) => Ok(()),
    }
}

fn run(cmd: &mut Command) -> Result<String, String> {
    let shown = format!("{cmd:?}");
    let o = cmd.output().map_err(|e| format!("{shown}: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    } else {
        Err(format!("{shown} failed: {}", String::from_utf8_lossy(&o.stderr).trim()))
    }
}

/// Tests stop the work at a named point, under a pretend root only.
fn fail_here(point: &str) -> Result<(), String> {
    if test_root().is_some() && std::env::var("CTX_UPDATE_FAIL").is_ok_and(|f| f == point) {
        return Err(format!("told to fail at {point}"));
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
struct Swap {
    dest: PathBuf,
    had_old: bool,
}

/// Put back whatever `swaps` replaced. Safe to run twice, and after a crash at any point.
fn put_back(swaps: &[Swap]) -> Result<(), String> {
    let mut wrong = Vec::new();
    for s in swaps.iter().rev() {
        let old = beside(&s.dest, "old");
        let r = if old.symlink_metadata().is_ok() {
            remove(&s.dest).and_then(|()| std::fs::rename(&old, &s.dest))
        } else if !s.had_old {
            remove(&s.dest)
        } else {
            Ok(())
        };
        if let Err(e) = r.and_then(|()| remove(&beside(&s.dest, "new"))) {
            wrong.push(format!("{}: {e}", s.dest.display()));
        }
    }
    if wrong.is_empty() { Ok(()) } else { Err(wrong.join("; ")) }
}

struct Install {
    places: Places,
    owner: Owner,
    /// The built set: `bin/` (maybe with ctx-tui and ctx-chat-sessions), `skills/`, maybe `CTX.app`, `fence/` and `set.json`.
    set: PathBuf,
    /// The first install (scripts/install.sh): make what isn't there, leave the app and server be.
    first: bool,
    restart_server: bool,
    app: Option<PathBuf>,
}

impl Install {
    fn real(&self) -> bool {
        test_root().is_none()
    }

    /// fence as it will be installed, in a folder only root can write: fence's own script adds the
    /// signed helper and what has launchd start it. None when the set has no fence.
    fn prepare_fence(&self) -> Result<Option<PathBuf>, String> {
        let dir = self.places.state.join("fence.new");
        remove(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        if !self.set.join("fence/fence").is_file() {
            return Ok(None);
        }
        run(Command::new("cp").arg("-R").arg(self.set.join("fence")).arg(&dir))?;
        if self.real() {
            run(Command::new("chown").args(["-R", "0:0"]).arg(&dir))?;
            run(Command::new("chmod").args(["-R", "go-w"]).arg(&dir))?;
        }
        run(Command::new("/bin/sh").arg(dir.join("prepare.sh")).arg(&dir).arg(&self.owner.name))
            .map_err(|e| format!("couldn't make fence ready: {e}"))?;
        Ok(Some(dir))
    }

    fn has_tui(&self) -> bool {
        self.set.join("bin/ctx-tui").is_file()
    }

    fn has_chat_sessions(&self) -> bool {
        self.set.join("bin/ctx-chat-sessions").is_file()
    }

    fn items(&self, fence: Option<&Path>) -> Result<Vec<Item>, String> {
        let p = &self.places;
        let bin = |n: &str| Source::File(self.set.join("bin").join(n));
        let mac = cfg!(target_os = "macos");
        let mut v = Vec::new();
        // A link into CTX.app (made by the app's own offer) follows the app by itself.
        if self.first || p.has_ctx() {
            v.push(Item::new(bin("ctx"), &p.ctx, 0o755));
            v.push(Item::new(bin("ctx-launch"), &p.launch, 0o755));
            if self.has_tui() {
                v.push(Item::new(bin("ctx-tui"), &p.tui, 0o755));
            }
        }
        if self.has_chat_sessions() {
            v.push(Item::new(bin("ctx-chat-sessions"), &p.chat_sessions, 0o755));
        }
        if self.first || p.claude_skills.join(SKILLS[0]).exists() {
            for skills in [&p.claude_skills, &p.codex_skills] {
                for s in SKILLS {
                    v.push(Item::new(Source::Folder(self.set.join("skills").join(s)), &skills.join(s), 0o755));
                }
            }
        }
        // Login shells (agents' tabs among them) add the lines of /etc/paths.d to PATH.
        if self.first && mac && Path::new("/opt/homebrew/bin").is_dir() {
            v.push(Item::new(Source::Text("/opt/homebrew/bin\n".into()), &p.brew_path, 0o644));
        }
        if let Some(dir) = fence {
            for (name, dest, mode) in
                [("fence", &p.fence, 0o755), ("helper", &p.helper, 0o755), ("service.plist", &p.helper_service, 0o644)]
            {
                v.push(Item::new(Source::File(dir.join(name)), dest, mode));
            }
            if p.old_fence.symlink_metadata().is_ok() {
                v.push(Item::new(Source::Nothing, &p.old_fence, 0));
            }
        }
        if let Some(app) = &self.app {
            v.push(Item { owners: true, ..Item::new(Source::Folder(self.set.join("CTX.app")), app, 0o755) });
        }
        let commits = Set::read(&self.set).map(|s| s.commits);
        let commits = commits.unwrap_or_else(|| Commits { ctx: COMMIT.into(), ..Commits::default() });
        let receipt = json!({
            "commits": commits,
            "version": VERSION,
            "protocol": PROTOCOL_VERSION,
            "installed_at": ctx_protocol::time::iso_utc(ctx_protocol::time::now_ms()),
        });
        v.push(Item::new(Source::Text(format!("{receipt:#}\n")), &p.receipt(), 0o644));
        Ok(v)
    }

    /// Copy one item beside where it goes, as it will be: contents, owner, mode, signature.
    fn copy(&self, i: &Item) -> Result<(), String> {
        let new = beside(&i.dest, "new");
        let err = |e: std::io::Error| format!("couldn't copy to {}: {e}", new.display());
        if let Some(d) = i.dest.parent() {
            std::fs::create_dir_all(d).map_err(err)?;
        }
        remove(&new).map_err(err)?;
        remove(&beside(&i.dest, "old")).map_err(err)?;
        match &i.source {
            Source::Nothing => return Ok(()),
            Source::File(from) => std::fs::copy(from, &new).map(|_| ()).map_err(err)?,
            Source::Text(t) => std::fs::write(&new, t).map_err(err)?,
            Source::Folder(from) if cfg!(target_os = "macos") => {
                run(Command::new("/usr/bin/ditto").arg(from).arg(&new))?;
            }
            Source::Folder(from) => {
                run(Command::new("cp").arg("-R").arg(from).arg(&new))?;
            }
        }
        if !matches!(i.source, Source::Folder(_)) {
            std::fs::set_permissions(&new, std::fs::Permissions::from_mode(i.mode)).map_err(err)?;
        } else if !i.owners {
            run(Command::new("chmod").args(["-R", "a+rX,go-w"]).arg(&new))?;
        }
        if self.real() {
            let whose = if i.owners { self.owner.name.clone() } else { "0:0".into() };
            run(Command::new("chown").args(["-R", &whose]).arg(&new))?;
            if cfg!(target_os = "macos") && (i.owners || i.dest == self.places.helper) {
                run(Command::new("/usr/bin/codesign").args(["--verify", "--deep", "--strict"]).arg(&new))?;
            }
        }
        Ok(())
    }

    fn swap(&self, items: &[Item]) -> Result<Vec<Swap>, String> {
        let swaps: Vec<Swap> =
            items.iter().map(|i| Swap { dest: i.dest.clone(), had_old: i.dest.symlink_metadata().is_ok() }).collect();
        let journal = self.places.journal();
        let write = || -> std::io::Result<()> {
            let mut f = std::fs::File::create(&journal)?;
            f.write_all(&serde_json::to_vec(&swaps)?)?;
            f.sync_all()
        };
        write().map_err(|e| format!("couldn't write {}: {e}", journal.display()))?;
        for (n, (s, i)) in swaps.iter().zip(items).enumerate() {
            let r = (|| -> Result<(), String> {
                if n == swaps.len() / 2 {
                    fail_here("swap")?;
                }
                if s.had_old {
                    std::fs::rename(&s.dest, beside(&s.dest, "old")).map_err(|e| e.to_string())?;
                }
                if matches!(i.source, Source::Nothing) {
                    return Ok(());
                }
                std::fs::rename(beside(&s.dest, "new"), &s.dest).map_err(|e| e.to_string())
            })();
            if let Err(e) = r {
                let e = format!("couldn't put {} in place: {e}", s.dest.display());
                return Err(match self.undo(&swaps) {
                    Ok(()) => e,
                    Err(u) => format!("{e}; and putting the old one back failed: {u}"),
                });
            }
        }
        Ok(swaps)
    }

    /// Put the old files back, and forget the journal once they all are.
    fn undo(&self, swaps: &[Swap]) -> Result<(), String> {
        put_back(swaps)?;
        remove(&self.places.journal()).map_err(|e| e.to_string())
    }

    fn restart_helper(&self) -> Result<(), String> {
        if !self.real() || !self.places.helper_service.exists() {
            return Ok(());
        }
        let _ = Command::new("/bin/launchctl").args(["bootout", &format!("system/{LABEL}")]).output();
        // launchd may still be taking the old one down, and refuses the new one meanwhile.
        let start = Instant::now();
        loop {
            let r = run(Command::new("/bin/launchctl").args(["bootstrap", "system"]).arg(&self.places.helper_service));
            if r.is_ok() || start.elapsed() > Duration::from_secs(15) {
                return r.map(|_| ());
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// What answers now, asked by the set's own ctx as the owner.
    fn probe(&self) -> Result<Running, String> {
        let out = run(self.owner.command(&self.set.join("bin/ctx")).arg("update-probe"))?;
        serde_json::from_str(&out).map_err(|e| format!("couldn't tell what's running: {e}"))
    }

    fn check(&self) -> Result<(), String> {
        fail_here("check")?;
        for (what, program) in [
            ("ctx", Some(self.places.ctx.clone())),
            ("ctx-tui", self.has_tui().then(|| self.places.tui.clone())),
            ("CTX.app", self.app.as_deref().map(app_program)),
        ] {
            let Some(program) = program.filter(|p| p.exists()) else { continue };
            let b = build_of(&program).ok_or(format!("the installed {what} doesn't run"))?;
            if b.ctx != COMMIT || b.protocol != PROTOCOL_VERSION {
                return Err(format!("the installed {what} is {} (ctx {}), not the new one", b.version, b.ctx));
            }
        }
        if self.has_chat_sessions() {
            let new = chat_sessions_of(&self.set.join("bin/ctx-chat-sessions"));
            let now = chat_sessions_of(&self.places.chat_sessions);
            if now.is_none() || now != new {
                return Err(format!("the installed ctx-chat-sessions answers as {now:?}, not {new:?}"));
            }
        }
        if self.set.join("fence").is_dir() {
            let new = fence_of(&self.set.join("fence/fence")).ok_or("the new fence doesn't run")?;
            let start = Instant::now();
            // Asked as the owner, whom the helper answers.
            loop {
                let now = self.probe()?.fence;
                if now.as_ref().is_some_and(|f| f.version == new.version && f.running == Some(new.helper)) {
                    break;
                }
                if start.elapsed() > Duration::from_secs(15) {
                    return Err(format!("the installed fence answers as {now:?}, not {}", new.version));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        Ok(())
    }

    fn restart_server(&self, protocol: u32) -> Result<(), String> {
        let ctx = self.set.join("bin/ctx");
        run(self.owner.command(&ctx).args(["update-restart-server", &protocol.to_string()])).map(|_| ())
    }

    fn app_pids(&self) -> Vec<i32> {
        if !self.real() || self.app.is_none() {
            return Vec::new();
        }
        run(Command::new("/usr/bin/pgrep").args(["-u", &self.owner.uid.to_string(), "-x", "CTX"]))
            .map(|o| o.lines().filter_map(|l| l.trim().parse().ok()).collect())
            .unwrap_or_default()
    }

    /// Quit CTX.app; whether it was open. Quitting it this way closes no tab.
    fn quit_app(&self) -> bool {
        let old = self.app_pids();
        for (signal, wait) in [(libc::SIGTERM, 5), (libc::SIGKILL, 2)] {
            old.iter().for_each(|p| ctx_server::sys::kill(*p, signal));
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(wait) && old.iter().any(|p| ctx_server::sys::alive(*p)) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        !old.is_empty()
    }

    fn open_app(&self) -> Result<(), String> {
        let Some(app) = &self.app else { return Ok(()) };
        run(self.owner.command(Path::new("/usr/bin/open")).arg(app))?;
        let start = Instant::now();
        while self.app_pids().is_empty() {
            if start.elapsed() > Duration::from_secs(15) {
                return Err("CTX.app didn't open".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // Long enough to have connected and drawn, or crashed.
        std::thread::sleep(Duration::from_secs(2));
        if self.app_pids().is_empty() { Err("CTX.app opened and then quit".into()) } else { Ok(()) }
    }

    /// Agents keep their own copy of ctx's plugin, naming the ctx that installed it, so a changed
    /// plugin reaches new sessions only after a reinstall. A failure here undoes nothing.
    fn refresh_hooks(&self) {
        if !self.real() || self.first {
            return;
        }
        let has =
            |f: &str, what: &str| std::fs::read_to_string(self.owner.home.join(f)).is_ok_and(|s| s.contains(what));
        let bundled = self.app.as_ref().map(|a| a.join("Contents/Resources/bin/ctx"));
        let ctx = bundled.unwrap_or_else(|| self.places.ctx.clone());
        for (agent, there) in [
            ("claude", has(".claude/plugins/installed_plugins.json", "\"ctx@ctx\"")),
            ("antigravity", has(".gemini/config/plugins/ctx/hooks.json", "")),
        ] {
            if !there {
                continue;
            }
            let shell = PathBuf::from(super::login_shell_of(&self.owner.name));
            let line = format!("exec '{}' install hooks for {agent}", ctx.display());
            match run(self.owner.command(&shell).args(["-lc", &line])) {
                Ok(_) => println!("Reinstalled ctx's {agent} hooks; new sessions use them."),
                Err(e) => {
                    println!("Couldn't reinstall ctx's {agent} hooks ({e}). Do it with: ctx install hooks for {agent}")
                }
            }
        }
    }

    /// All of it. An error means the old set is back in place, unless it says otherwise.
    fn go(&self) -> Result<(), String> {
        std::fs::create_dir_all(&self.places.state).map_err(|e| format!("{}: {e}", self.places.state.display()))?;
        if let Ok(b) = std::fs::read(self.places.journal()) {
            println!("The last update was cut off part way; putting the old pieces back first.");
            let swaps: Vec<Swap> = serde_json::from_slice(&b).unwrap_or_default();
            self.undo(&swaps)?;
        }
        let fence = self.prepare_fence()?;
        let items = self.items(fence.as_deref())?;
        // launchd starts the helper from its file for each request, so it's told only of a new
        // service: the helpers that run now watch over agents' servers.
        let read = |p: &Path| std::fs::read(p).ok();
        let new_service =
            fence.as_ref().is_some_and(|d| read(&d.join("service.plist")) != read(&self.places.helper_service));
        let old_server = self.probe()?.server_protocol;
        println!("Copying the new pieces beside the old ones...");
        let copied: Result<(), String> = items.iter().try_for_each(|i| self.copy(i)).and_then(|()| fail_here("copy"));
        fence.iter().for_each(|d| drop(remove(d)));
        if let Err(e) = copied {
            items.iter().for_each(|i| drop(remove(&beside(&i.dest, "new"))));
            return Err(e);
        }
        println!("Swapping them in...");
        let swaps = self.swap(&items)?;
        let (mut server_restarted, mut app_was_open) = (false, false);
        let done = (|| {
            if new_service {
                self.restart_helper()?;
            }
            self.check()?;
            // Before the server restarts: the old app would take the new server for a stale one.
            app_was_open = self.quit_app();
            if self.restart_server {
                println!("Restarting the server (tabs come back)...");
                server_restarted = true;
                self.restart_server(PROTOCOL_VERSION)?;
            }
            if app_was_open { self.open_app() } else { Ok(()) }
        })();
        if let Err(e) = done {
            println!("That failed ({e}). Putting the old pieces back...");
            self.undo(&swaps).map_err(|u| format!("{e}; and putting the old pieces back failed: {u}"))?;
            let mut after = if new_service { vec![self.restart_helper()] } else { vec![] };
            // It may not have been closed yet: the pieces are checked first.
            app_was_open |= self.quit_app();
            if let Some(p) = old_server.filter(|_| server_restarted) {
                after.push(self.restart_server(p));
            }
            if app_was_open {
                after.push(self.open_app());
            }
            let wrong: Vec<String> = after.into_iter().filter_map(Result::err).collect();
            return Err(if wrong.is_empty() { e } else { format!("{e}; then, going back: {}", wrong.join("; ")) });
        }
        // From here the new set stands: without the journal nothing would undo it.
        remove(&self.places.journal()).map_err(|e| e.to_string())?;
        items.iter().for_each(|i| drop(remove(&beside(&i.dest, "old"))));
        self.refresh_hooks();
        Ok(())
    }
}

fn ask(question: &str) -> bool {
    eprint!("{question} [y/N] ");
    let _ = std::io::stderr().flush();
    let mut a = String::new();
    let _ = std::io::stdin().read_line(&mut a);
    matches!(a.trim().to_lowercase().as_str(), "y" | "yes")
}

fn tabs_words(busy: &[u64]) -> String {
    let n: Vec<String> = busy.iter().map(u64::to_string).collect();
    match n.len() {
        0 => "Nothing is running in the open tabs".into(),
        1 => format!("What's running in tab {} stops", n[0]),
        k => format!("What's running in tabs {} and {} stops", n[..k - 1].join(", "), n[k - 1]),
    }
}

/// `ctx update-install <set> [--without-asking] [--first <owner>]`, run by the set's own ctx. The
/// ctx that calls it is the older, installed one, so this command line must keep working.
pub fn main(args: &[String]) -> i32 {
    match start(args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("Nothing was changed: {e}");
            1
        }
    }
}

fn start(args: &[String]) -> Result<i32, String> {
    let flag = |f: &str| args.iter().any(|a| a == f);
    let set = PathBuf::from(args.first().ok_or("update-install needs the built set's folder")?);
    let set = set.canonicalize().map_err(|e| format!("{}: {e}", set.display()))?;
    if test_root().is_none() && ctx_server::sys::uid() != 0 {
        return Err("installing needs an administrator: sudo ctx update".into());
    }
    let places = Places::new();
    let optional = places.updates_fence() || places.chat_sessions.is_file();
    if optional && Set::read(&set).is_some_and(|s| s.older()) {
        println!("The ctx installed until now didn't know every piece there is; gathering them again.");
        return super::as_root(flag("--without-asking"));
    }
    let first = args.iter().position(|a| a == "--first").and_then(|i| args.get(i + 1));
    let owner = match first {
        Some(n) => Owner::named(n)?,
        None => Owner::find()?,
    };
    let app = places.app(&owner.home).filter(|_| first.is_none() && set.join("CTX.app").is_dir());
    let mut install =
        Install { places, owner, set, first: first.is_some(), restart_server: flag("--restart-server"), app };
    if flag("--detached") {
        // The lock is the installer's own, so it holds however the terminal that asked goes away.
        std::fs::create_dir_all(&install.places.state).map_err(|e| e.to_string())?;
        let _lock = ctx_server::sys::hold_lock(&install.places.state.join("update.lock"))
            .map_err(|_| "another update is installing right now")?;
        return Ok(match install.go() {
            Ok(()) => {
                println!("Installed ctx {VERSION}.");
                0
            }
            Err(e) => {
                println!("The update wasn't installed; the versions from before it are in place. {e}");
                1
            }
        });
    }
    let run = install.probe()?;
    if !install.first && run.server_protocol.is_some_and(|p| p != PROTOCOL_VERSION) {
        let why = format!(
            "This update has to restart the ctx server (protocol {} to {PROTOCOL_VERSION}). {}; every open tab comes back with its output and folder.",
            run.server_protocol.unwrap_or_default(),
            tabs_words(&run.busy)
        );
        if flag("--without-asking") {
            println!("{why}");
        } else if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
            return Err(format!("{why} To allow that: sudo ctx update without asking"));
        } else if !ask(&format!("{why} Install it now?")) {
            println!("Nothing was changed. The update stays ready; `sudo ctx update` installs it.");
            return Ok(1);
        }
        install.restart_server = true;
    }
    detach(&install, args)
}

/// Do the work in a process that outlives this one, showing what it says while we're here.
fn detach(install: &Install, args: &[String]) -> Result<i32, String> {
    std::fs::create_dir_all(&install.places.state).map_err(|e| e.to_string())?;
    let log_path = install.places.state.join("update.log");
    let log = std::fs::File::create(&log_path).map_err(|e| format!("{}: {e}", log_path.display()))?;
    let mut read = std::fs::File::open(&log_path).map_err(|e| e.to_string())?;
    let mut cmd = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    cmd.arg("update-install").args(args).arg("--detached").current_dir("/").stdin(Stdio::null());
    if install.restart_server {
        cmd.arg("--restart-server");
    }
    cmd.stderr(log.try_clone().map_err(|e| e.to_string())?).stdout(log);
    // SAFETY: setsid and signal are async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            for s in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
                libc::signal(s, libc::SIG_IGN);
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    // Ctrl-C can't stop it half way, so it mustn't look as if it had.
    // SAFETY: ignoring a signal.
    unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
    loop {
        let ended = child.try_wait().map_err(|e| e.to_string())?;
        let mut said = Vec::new();
        let _ = read.read_to_end(&mut said);
        let mut out = std::io::stdout();
        let _ = out.write_all(&said).and_then(|()| out.flush());
        if let Some(status) = ended {
            return Ok(status.code().unwrap_or(1));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `ctx update-probe`: what runs, as this account sees it.
pub fn probe_main() -> i32 {
    println!("{}", serde_json::to_string(&pieces::running()).unwrap_or_default());
    0
}

/// `ctx update-restart-server <protocol>`.
pub fn restart_server_main(protocol: &str) -> i32 {
    let r = protocol.parse().map_err(|_| "which protocol?".to_string()).and_then(crate::client::restart_into);
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ctx-install-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A swap cut off after any number of renames goes back to the old files.
    #[test]
    fn a_cut_off_swap_is_undone_from_any_point() {
        for steps in 0..=5 {
            let d = folder(&format!("undo-{steps}"));
            let (a, b, c) = (d.join("a"), d.join("b"), d.join("c"));
            std::fs::write(&a, "old a").unwrap();
            std::fs::create_dir(&b).unwrap();
            std::fs::write(b.join("f"), "old b").unwrap();
            for p in [&a, &b, &c] {
                std::fs::write(beside(p, "new"), "new").unwrap();
            }
            let renames = [
                (a.clone(), beside(&a, "old")),
                (beside(&a, "new"), a.clone()),
                (b.clone(), beside(&b, "old")),
                (beside(&b, "new"), b.clone()),
                (beside(&c, "new"), c.clone()),
            ];
            for (from, to) in &renames[..steps] {
                std::fs::rename(from, to).unwrap();
            }
            let swaps = [(&a, true), (&b, true), (&c, false)].map(|(p, had_old)| Swap { dest: p.clone(), had_old });
            put_back(&swaps).unwrap();
            put_back(&swaps).unwrap();
            assert_eq!(std::fs::read_to_string(&a).unwrap(), "old a", "after {steps}");
            assert_eq!(std::fs::read_to_string(b.join("f")).unwrap(), "old b", "after {steps}");
            assert!(!c.exists(), "after {steps}");
            assert_eq!(std::fs::read_dir(&d).unwrap().count(), 2, "leftovers after {steps}");
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn the_question_names_the_tabs() {
        assert_eq!(tabs_words(&[]), "Nothing is running in the open tabs");
        assert_eq!(tabs_words(&[4]), "What's running in tab 4 stops");
        assert_eq!(tabs_words(&[4, 5, 9]), "What's running in tabs 4, 5 and 9 stops");
    }
}
