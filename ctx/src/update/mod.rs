//! `ctx update`: every installed piece of ctx, moved together to the newest versions that passed
//! CI. Fetching and building happen as you, in your cache folder, and change nothing installed.
//! `sudo ctx update` does that part too (as you, not as root) and then has the new set install
//! itself (`install.rs`), so `sudo` has its password before anything starts, and nothing here
//! ever asks for one.

pub mod install;
pub mod pieces;

use crate::exec::{Caller, Out, message};
use ctx_cli::parse::Format;
use ctx_protocol::with_schema;
use install::Owner;
use pieces::{Commits, Places, app_program, build_of, chat_sessions_of, commit_in, fence_of};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const INSTALL: &str = "sudo ctx update";
/// A whole build takes a few minutes; one stuck on a download never ends by itself.
const BUILD_LIMIT: Duration = Duration::from_secs(30 * 60);

/// Ctrl-C, or the terminal going away, during the build: it's in its own process group, so it has
/// to be stopped by hand.
static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The account's login shell, for the programs only its own PATH has (cargo, zig, claude).
pub fn login_shell_of(name: &str) -> String {
    let found = std::ffi::CString::new(name).ok().and_then(|n| {
        // SAFETY: getpwnam returns static storage or null; copied out at once.
        unsafe {
            let pw = libc::getpwnam(n.as_ptr());
            (!pw.is_null() && !(*pw).pw_shell.is_null())
                .then(|| std::ffi::CStr::from_ptr((*pw).pw_shell).to_string_lossy().into_owned())
        }
    });
    found.filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into())
}

/// Where sets are fetched and built: a cache, which may be deleted at any time.
fn cache() -> PathBuf {
    let home = PathBuf::from(ctx_server::sys::home());
    if ctx_protocol::config::Paths::is_custom() {
        return crate::client::paths().data.join("update");
    }
    match std::env::var_os("XDG_CACHE_HOME").filter(|c| !c.is_empty()) {
        Some(c) => PathBuf::from(c).join("ctx/update"),
        None if cfg!(target_os = "macos") => home.join("Library/Caches/ctx/update"),
        None => home.join(".cache/ctx/update"),
    }
}

/// Checkouts to build from as they are, instead of what passed CI on GitHub: a folder holding
/// `ctx`, `ctx-app` and maybe `ctx-tui`, `ctx-fence` and `ctx-chat-sessions`. For trying unmerged work, and for tests.
fn local_checkouts() -> Option<PathBuf> {
    std::env::var_os("CTX_UPDATE_FROM").filter(|f| !f.is_empty()).map(PathBuf::from)
}

/// The repositories this ctx makes a set from.
const REPOS: &[&str] = &["ctx", "ctx-app", "ctx-tui", "ctx-fence", "ctx-chat-sessions"];

/// `set.json`, in a set's folder.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
struct Set {
    #[serde(flatten)]
    commits: Commits,
    /// [`REPOS`] of the ctx that gathered it.
    #[serde(default)]
    repos: Vec<String>,
}

impl Set {
    fn of(commits: &Commits) -> Set {
        Set { commits: commits.clone(), repos: REPOS.iter().map(|r| r.to_string()).collect() }
    }

    fn read(set: &Path) -> Option<Set> {
        serde_json::from_slice(&std::fs::read(set.join("set.json")).ok()?).ok()
    }

    /// Whether an older ctx gathered it, which didn't know every repository there is now.
    fn older(&self) -> bool {
        REPOS.iter().any(|r| !self.repos.iter().any(|x| x == r))
    }
}

enum Prepared {
    /// Built and checked, in this folder.
    Ready {
        set: PathBuf,
        commits: Commits,
        restart: bool,
    },
    UpToDate,
}

/// `ctx update` and `sudo ctx update`.
pub fn run(without_asking: bool, format: Format, caller: Caller) -> Out {
    let mut out = Out::default();
    let refuse = |out: Out, m: &str| {
        let mut out = out;
        out.ctx_error = true;
        match format {
            Format::Text => out.err(m),
            _ => message(&mut out, m, format),
        }
        out.code(1)
    };
    if caller == Caller::Mcp {
        return refuse(
            out,
            &format!("Updating ctx needs a terminal and an administrator. Ask the person to run: {INSTALL}"),
        );
    }
    if std::env::current_exe().is_ok_and(|p| p.starts_with("/usr/bin")) {
        return refuse(
            out,
            "This ctx came with the system's ctx package, which updates it (on CTXOS, with the system).",
        );
    }
    if ctx_server::sys::uid() == 0 {
        return match as_root(without_asking) {
            Ok(code) => out.code(code),
            Err(e) => refuse(out, &format!("Nothing was changed: {e}")),
        };
    }
    if ctx_server::fence::not_a_person() {
        return refuse(out, &format!("Only the person this computer belongs to can update ctx: {INSTALL}"));
    }
    match prepare() {
        Err(e) => refuse(out, &format!("Nothing was changed: {e}")),
        Ok(Prepared::UpToDate) => {
            let now = pieces::installed(&Places::new(), Path::new(&ctx_server::sys::home()));
            match format {
                Format::Text => {
                    out.line("ctx is up to date.");
                    pieces::lines(&now).iter().for_each(|l| out.line(l));
                }
                _ => print_json(&mut out, json!({"state": "up_to_date", "run": null, "installed": now}), format),
            }
            out
        }
        Ok(Prepared::Ready { commits, restart, .. }) => {
            match format {
                Format::Text => {
                    out.line(format!("Ready to install: {}.", words(&commits)));
                    out.line(if restart {
                        "It has to restart the ctx server, and asks before it does."
                    } else {
                        "Open tabs keep running."
                    });
                    out.line(format!("Install it with: {INSTALL}"));
                }
                _ => print_json(
                    &mut out,
                    json!({"state": "ready", "run": INSTALL, "commits": commits, "restarts_server": restart}),
                    format,
                ),
            }
            out
        }
    }
}

fn print_json(out: &mut Out, v: serde_json::Value, format: Format) {
    message_value(out, with_schema(v), format);
}

fn message_value(out: &mut Out, v: serde_json::Value, format: Format) {
    if format == Format::Toon {
        out.line(ctx_protocol::toon::encode(&v));
    } else {
        out.line(serde_json::to_string_pretty(&v).unwrap_or_default());
    }
}

fn words(c: &Commits) -> String {
    let short = |c: &str| c.chars().take(7).collect::<String>();
    let mut w = format!("ctx {}", short(&c.ctx));
    for (n, c) in
        [("CTX.app", &c.ctx_app), ("ctx-tui", &c.ctx_tui), ("fence", &c.fence), ("ctx-chat-sessions", &c.chat_sessions)]
    {
        if let Some(c) = c {
            w.push_str(&format!(", {n} {}", short(c)));
        }
    }
    w
}

/// Root: have the owner's own account fetch and build, then become the new set's installer.
fn as_root(without_asking: bool) -> Result<i32, String> {
    use std::os::unix::process::CommandExt;
    let owner = Owner::find()?;
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    // `env` carries what sudo would drop.
    let mut c = owner.command(Path::new("/usr/bin/env"));
    if let Some(f) = local_checkouts() {
        c.arg(format!("CTX_UPDATE_FROM={}", f.display()));
    }
    c.arg(&me).arg("update-prepare").stdout(Stdio::piped());
    let o = c.spawn().and_then(|c| c.wait_with_output()).map_err(|e| format!("{c:?}: {e}"))?;
    if !o.status.success() {
        // It said why.
        return Ok(1);
    }
    let set = String::from_utf8_lossy(&o.stdout).trim().to_string();
    if set.is_empty() {
        println!("ctx is up to date. `ctx status` shows the installed versions.");
        return Ok(0);
    }
    let mut c = Command::new(Path::new(&set).join("bin/ctx"));
    c.args(["update-install", &set]);
    if without_asking {
        c.arg("--without-asking");
    }
    Err(format!("couldn't start the new ctx: {}", c.exec()))
}

/// `ctx update-prepare`, run as the owner by `sudo ctx update`: prints the set's folder, or
/// nothing when there's nothing to install.
pub fn prepare_main() -> i32 {
    match prepare() {
        Ok(Prepared::Ready { set, commits, .. }) => {
            eprintln!("Built {}.", words(&commits));
            println!("{}", set.display());
            0
        }
        Ok(Prepared::UpToDate) => 0,
        Err(e) => {
            eprintln!("Nothing was changed: {e}");
            1
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Fetching
// ---------------------------------------------------------------------------------------------

fn run_quiet(cmd: &mut Command) -> Result<String, String> {
    let o = cmd.stdin(Stdio::null()).output().map_err(|e| format!("couldn't run {:?}: {e}", cmd.get_program()))?;
    if o.status.success() {
        return Ok(String::from_utf8_lossy(&o.stdout).trim().to_string());
    }
    let err = String::from_utf8_lossy(&o.stderr);
    Err(err.trim().lines().last().unwrap_or("it failed").to_string())
}

fn git(folder: &Path, args: &[&str]) -> Result<String, String> {
    run_quiet(Command::new("git").arg("-C").arg(folder).args(args).env("GIT_TERMINAL_PROMPT", "0"))
}

/// `/bin/sh -c script` from your login shell, which knows where cargo, zig and gh are; this process
/// may have been started without it. `script` holds no single quote: what varies goes in variables.
fn in_login_shell(script: &str) -> Command {
    let mut c = Command::new(login_shell_of(&ctx_server::sys::username()));
    c.args(["-lc", &format!("/bin/sh -c '{script}'")]);
    c
}

/// The repositories only those invited can read. gh, logged in as you, asks for them.
const PRIVATE: &[&str] = &["ctx-fence", "ctx-chat-sessions"];

/// The newest commit on the repository's `main` whose CI run passed.
fn newest_passed(repo: &str) -> Result<String, String> {
    let path = format!(
        "repos/Dissipation-AI/{repo}/actions/workflows/ci.yml/runs?branch=main&event=push&status=success&per_page=1"
    );
    let body = if PRIVATE.contains(&repo) {
        // (What a login shell says of its own comes first.)
        run_quiet(in_login_shell("gh api \"$CTX_ASK\"").env("CTX_ASK", &path))
            .map(|said| said[said.find('{').unwrap_or(0)..].to_string())
    } else {
        let url = format!("https://api.github.com/{path}");
        run_quiet(Command::new("curl").args(["-fsS", "--max-time", "30", "--retry", "2", &url]))
    };
    let body = body.map_err(|e| format!("couldn't ask GitHub which {repo} passed its checks: {e}"))?;
    passed_commit(&body).ok_or(format!("GitHub lists no version of {repo} that passed its checks"))
}

fn passed_commit(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let sha = v["workflow_runs"][0]["head_sha"].as_str()?;
    (sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit())).then(|| sha.to_string())
}

/// Fetch `repo` into `folder` and check out the commit to install; returns it. `installed` (when
/// known) is never replaced by an older commit of `main`: CI may still be running on it.
fn fetch(repo: &str, folder: &Path, installed: Option<&str>) -> Result<String, String> {
    if git(folder, &["rev-parse", "--git-dir"]).as_deref() != Ok(".git") {
        let _ = std::fs::remove_dir_all(folder);
        std::fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        git(folder, &["init", "-q"])?;
    }
    let commit = if let Some(from) = local_checkouts() {
        let from = from.join(repo).display().to_string();
        git(folder, &["fetch", "-q", &from, "HEAD"]).map_err(|e| format!("couldn't fetch {from}: {e}"))?;
        git(folder, &["rev-parse", "FETCH_HEAD"])?
    } else {
        let passed = newest_passed(repo)?;
        let url = format!("https://github.com/Dissipation-AI/{repo}.git");
        let main = "+refs/heads/main:refs/remotes/origin/main";
        let got = if PRIVATE.contains(&repo) {
            let gh = "git -c credential.helper= -c credential.helper=\"!gh auth git-credential\"";
            let script = format!("{gh} -C \"$CTX_INTO\" fetch -q \"$CTX_ASK\" \"{main}\"");
            run_quiet(
                in_login_shell(&script).env("CTX_INTO", folder).env("CTX_ASK", &url).env("GIT_TERMINAL_PROMPT", "0"),
            )
        } else {
            git(folder, &["fetch", "-q", &url, main])
        };
        got.map_err(|e| format!("couldn't fetch {repo} from GitHub: {e}"))?;
        let within = |a: &str, b: &str| git(folder, &["merge-base", "--is-ancestor", a, b]).is_ok();
        if !within(&passed, "refs/remotes/origin/main") {
            return Err(format!("{repo} {passed} passed its checks but isn't on main any more"));
        }
        match installed.and_then(|i| git(folder, &["rev-parse", "--verify", "-q", &format!("{i}^{{commit}}")]).ok()) {
            Some(i) if i != passed && within(&passed, &i) && within(&i, "refs/remotes/origin/main") => {
                eprintln!("The installed {repo} is newer than the newest that passed its checks; keeping it.");
                i
            }
            _ => passed,
        }
    };
    git(folder, &["checkout", "-q", "--detach", "-f", &commit])
        .map_err(|e| format!("couldn't check out {repo}: {e}"))?;
    Ok(commit)
}

/// [`fetch`] a piece the rest works without: when it can't be had, what's installed of it stays.
fn fetch_optional(name: &str, repo: &str, src: &Path, installed: Option<&str>) -> Option<String> {
    let got = match local_checkouts() {
        Some(from) if !from.join(repo).is_dir() => Err(format!("there's no {repo} in {}", from.display())),
        _ => fetch(repo, &src.join(repo), installed),
    };
    got.map_err(|e| eprintln!("{name} stays as it is, and the rest is updated: {e}")).ok()
}

// ---------------------------------------------------------------------------------------------
// Building
// ---------------------------------------------------------------------------------------------

fn same(a: &str, full: &str) -> bool {
    a.len() >= 7 && full.starts_with(a)
}

/// Fetch, build and check the newest set, without touching anything installed.
fn prepare() -> Result<Prepared, String> {
    let dir = cache();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let _lock = ctx_server::sys::hold_lock(&dir.join("lock"))
        .map_err(|_| "another `ctx update` is building right now".to_string())?;
    let places = Places::new();
    let app = places.app(Path::new(&ctx_server::sys::home()));
    let ctx_now = build_of(&places.ctx).or_else(|| Some(app.as_ref()?).and_then(|a| build_of(&app_program(a))));
    let app_now = app.as_ref().and_then(|a| build_of(&app_program(a)));

    eprintln!("Looking for the newest versions...");
    let src = dir.join("src");
    let ctx = fetch("ctx", &src.join("ctx"), ctx_now.as_ref().map(|b| b.ctx.as_str()))?;
    let mut ctx_app = None;
    if app.is_some() {
        ctx_app = Some(fetch("ctx-app", &src.join("ctx-app"), app_now.as_ref().map(|b| b.commit()))?);
    }
    let tui_now = build_of(&places.tui);
    // (Checkouts of your own may leave it out; what's installed then stays.)
    let ctx_tui = match local_checkouts() {
        Some(from) if !from.join("ctx-tui").is_dir() => None,
        _ => Some(fetch("ctx-tui", &src.join("ctx-tui"), tui_now.as_ref().map(|b| b.commit()))?),
    };
    let fence_now = fence_of(&places.fence);
    let fence = match local_checkouts() {
        _ if !cfg!(target_os = "macos") => {
            if places.fence.is_file() {
                eprintln!("fence came as a package, ctx-fence, which updates it; updating the rest.");
            } else if Path::new("/usr/bin/ctx-fence").is_file() {
                eprintln!(
                    "This computer has an older ctx-fence package. Until it's updated, agents' ctx servers won't start."
                );
            }
            None
        }
        _ if !places.updates_fence() => {
            eprintln!("fence, which keeps agents' accounts, isn't installed; updating the rest.");
            None
        }
        _ => fetch_optional("fence", "ctx-fence", &src, fence_now.as_ref().map(|f| f.commit())),
    };
    let chats_now = chat_sessions_of(&places.chat_sessions);
    let chat_sessions = if places.chat_sessions.is_file() {
        fetch_optional("ctx-chat-sessions", "ctx-chat-sessions", &src, chats_now.as_deref().map(commit_in))
    } else {
        // (Its package, on Linux, puts it in /usr/bin and updates it.)
        if !Path::new("/usr/bin/ctx-chat-sessions").is_file() {
            eprintln!("ctx-chat-sessions, which keeps agents' sessions, isn't installed; updating the rest.");
        }
        None
    };
    let commits = Commits { ctx, ctx_app, ctx_tui, fence, chat_sessions };
    let running = pieces::running();
    let receipt = std::fs::read(places.receipt())
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| serde_json::from_value::<Commits>(v["commits"].clone()).ok());
    // (An optional piece that can't be fetched is no reason to install the rest again.)
    let receipt = receipt.map(|r| Commits {
        fence: commits.fence.as_ref().and(r.fence),
        chat_sessions: commits.chat_sessions.as_ref().and(r.chat_sessions),
        ..r
    });
    let current = receipt.as_ref() == Some(&commits)
        && !places.journal().exists()
        && (!places.ctx.exists() || ctx_now.as_ref().is_some_and(|b| same(&b.ctx, &commits.ctx)))
        && app_now.as_ref().is_none_or(|b| {
            same(&b.ctx, &commits.ctx) && commits.ctx_app.as_ref().is_some_and(|c| same(b.commit(), c))
        })
        && app.is_some() == app_now.is_some()
        && commits.ctx_tui.as_ref().is_none_or(|c| {
            // A ctx that's only CTX.app's own has no folder to put it in.
            !places.has_ctx() || tui_now.as_ref().is_some_and(|b| same(&b.ctx, &commits.ctx) && same(b.commit(), c))
        })
        && commits.fence.as_ref().is_none_or(|c| {
            fence_now.as_ref().is_some_and(|f| same(f.commit(), c) && f.running.is_none_or(|r| r == f.helper))
        })
        && commits.chat_sessions.as_ref().is_none_or(|c| chats_now.as_deref().is_some_and(|v| same(commit_in(v), c)));
    if current {
        return Ok(Prepared::UpToDate);
    }

    let set = dir.join("ready");
    if Set::read(&set).as_ref() != Some(&Set::of(&commits)) {
        eprintln!("Building {} (a few minutes the first time)...", words(&commits));
        build(&dir, &src, &commits)?;
        eprintln!("Checking the build...");
        let new = dir.join("ready.new");
        stage(&src, &new, &commits)?;
        let _ = std::fs::remove_dir_all(&set);
        std::fs::rename(&new, &set).map_err(|e| format!("{}: {e}", set.display()))?;
    }
    let new = build_of(&set.join("bin/ctx")).ok_or("the new ctx doesn't run")?;
    let restart = running.server_protocol.is_some_and(|p| p != new.protocol);
    Ok(Prepared::Ready { set, commits, restart })
}

fn build(dir: &Path, src: &Path, commits: &Commits) -> Result<(), String> {
    let log_path = dir.join("build.log");
    let log = std::fs::File::create(&log_path).map_err(|e| format!("{}: {e}", log_path.display()))?;
    // ctx first: CTX.app carries it (`CTX_BIN` says where it is).
    let mut script = String::from(
        "unset CARGO_TARGET_DIR; (cd \"$CTX_UPDATE_SRC/ctx\" && cargo build --release --locked) && \
         export CTX_BIN=\"$CTX_UPDATE_SRC/ctx/target/release/ctx\"",
    );
    if commits.ctx_app.is_some() {
        script.push_str(" && (cd \"$CTX_UPDATE_SRC/ctx-app\" && cargo xtask bundle)");
    }
    if commits.ctx_tui.is_some() {
        script.push_str(" && (cd \"$CTX_UPDATE_SRC/ctx-tui\" && cargo build --release)");
    }
    if commits.fence.is_some() {
        script.push_str(" && (cd \"$CTX_UPDATE_SRC/ctx-fence\" && cargo build --release --locked)");
    }
    if commits.chat_sessions.is_some() {
        script.push_str(" && (cd \"$CTX_UPDATE_SRC/ctx-chat-sessions\" && cargo build --release --locked)");
    }
    // In a group of its own, so running out of time ends the compilers too.
    use std::os::unix::process::CommandExt;
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(s, stop as *const () as libc::sighandler_t);
        }
    }
    let build = in_login_shell(&script);
    let mut build = Command::new("nice")
        .args(["-n", "10"])
        .arg(build.get_program())
        .args(build.get_args())
        .env("CTX_UPDATE_SRC", src)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("couldn't start the build: {e}"))?;
    let start = Instant::now();
    let status = loop {
        if let Some(s) = build.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        let stopped = STOP.load(std::sync::atomic::Ordering::Relaxed);
        if stopped || start.elapsed() > BUILD_LIMIT {
            ctx_server::sys::kill_group(build.id() as i32, libc::SIGKILL);
            let _ = build.wait();
            return Err(if stopped {
                "stopped".into()
            } else {
                format!(
                    "the build took over {} minutes and was stopped. A firewall may be holding one of its downloads. Its output: {}",
                    BUILD_LIMIT.as_secs() / 60,
                    log_path.display()
                )
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if status.success() {
        return Ok(());
    }
    let text = std::fs::read_to_string(&log_path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let end = lines[lines.len().saturating_sub(15)..].join("\n  ");
    Err(format!("the build failed. The end of {}:\n  {end}", log_path.display()))
}

/// Gather what was built into `set`, and try it: every program says it's the right build, and a
/// server of its own opens a tab.
fn stage(src: &Path, set: &Path, commits: &Commits) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(set);
    let io = |e: std::io::Error| format!("couldn't gather the build: {e}");
    std::fs::create_dir_all(set.join("bin")).map_err(io)?;
    let built = src.join("ctx/target/release");
    for b in ["ctx", "ctx-launch"] {
        std::fs::copy(built.join(b), set.join("bin").join(b)).map_err(io)?;
    }
    run_quiet(
        Command::new("cp").arg("-R").arg(src.join("ctx/integrations/ctx-skills/skills")).arg(set.join("skills")),
    )?;
    let mut programs = vec![set.join("bin/ctx")];
    if commits.ctx_tui.is_some() {
        let tui = set.join("bin/ctx-tui");
        std::fs::copy(src.join("ctx-tui/target/release/ctx-tui"), &tui).map_err(io)?;
        programs.push(tui);
    }
    if commits.ctx_app.is_some() {
        let app = set.join("CTX.app");
        run_quiet(Command::new("/usr/bin/ditto").arg(src.join("ctx-app/target/CTX.app")).arg(&app))?;
        run_quiet(Command::new("/usr/bin/codesign").args(["--verify", "--deep", "--strict"]).arg(&app))?;
        programs.push(app.join("Contents/Resources/bin/ctx"));
        programs.push(app_program(&app));
    }
    if let Some(commit) = &commits.fence {
        // What goes where, and how the helper is signed, is fence's to say (`dist/macos/prepare.sh`).
        let (from, to) = (src.join("ctx-fence"), set.join("fence"));
        run_quiet(Command::new("cp").arg("-R").arg(from.join("dist/macos")).arg(&to))?;
        std::fs::copy(from.join("target/release/fence"), to.join("fence")).map_err(io)?;
        let f = fence_of(&to.join("fence")).ok_or("the new fence doesn't run")?;
        if !same(f.commit(), commit) {
            return Err(format!("the new fence is {}, not {commit}", f.version));
        }
    }
    if let Some(commit) = &commits.chat_sessions {
        let to = set.join("bin/ctx-chat-sessions");
        std::fs::copy(src.join("ctx-chat-sessions/target/release/ctx-chat-sessions"), &to).map_err(io)?;
        let v = chat_sessions_of(&to).ok_or("the new ctx-chat-sessions doesn't run")?;
        if !same(commit_in(&v), commit) {
            return Err(format!("the new ctx-chat-sessions is {v}, not {commit}"));
        }
    }
    let mut protocols = Vec::new();
    for p in &programs {
        let b = build_of(p).ok_or(format!("the new {} doesn't say what it is", p.display()))?;
        if !same(&b.ctx, &commits.ctx) {
            return Err(format!("the new {} is from ctx {}, not {}", p.display(), b.ctx, commits.ctx));
        }
        protocols.push(b.protocol);
    }
    if protocols.iter().any(|p| *p != protocols[0]) {
        return Err(format!("the new pieces speak different protocols: {protocols:?}"));
    }
    try_out(&set.join("bin/ctx"))?;
    std::fs::write(set.join("set.json"), serde_json::to_vec_pretty(&Set::of(commits)).map_err(|e| e.to_string())?)
        .map_err(io)
}

/// Start the new server in a folder of its own, open a tab in it, and stop it.
fn try_out(ctx: &Path) -> Result<(), String> {
    let home = std::env::temp_dir().join(format!("ctx-try-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
    let command = |args: &[&str]| {
        let mut c = Command::new(ctx);
        c.args(args).env("CTX_HOME", &home).env_remove("CTX_TAB");
        c.stdin(Stdio::null());
        c
    };
    let log = std::fs::File::create(home.join("log")).map_err(|e| e.to_string())?;
    let mut server =
        command(&["server"]).stdout(Stdio::null()).stderr(log).spawn().map_err(|e| format!("the new server: {e}"))?;
    let start = Instant::now();
    let result = loop {
        match run_quiet(&mut command(&["open", "tab", "named", "Try", "at", "/"])) {
            Ok(_) => break run_quiet(&mut command(&["status"])).map(|_| ()),
            Err(e) if start.elapsed() > Duration::from_secs(10) || !matches!(server.try_wait(), Ok(None)) => {
                let said = std::fs::read_to_string(home.join("log")).unwrap_or_default();
                break Err(format!("the new server doesn't work: {e} {}", said.trim()));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    ctx_server::sys::kill(server.id() as i32, libc::SIGTERM);
    let start = Instant::now();
    while matches!(server.try_wait(), Ok(None)) && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = server.kill();
    let _ = server.wait();
    let _ = std::fs::remove_dir_all(&home);
    result
}

/// What `ctx status` adds to the server's own answer: the installed pieces.
pub fn add_to_status(mut out: Out, format: Format) -> Out {
    if !pieces::applies() {
        return out;
    }
    let now = pieces::installed(&Places::new(), Path::new(&ctx_server::sys::home()));
    match format {
        Format::Text => pieces::lines(&now).iter().for_each(|l| out.line(l)),
        // The answer, or the error, is one object: the pieces go in it.
        Format::Json | Format::Toon => {
            let parsed = if format == Format::Json { serde_json::from_str(&out.stdout).ok() } else { None };
            let v: Option<serde_json::Value> = parsed;
            if let Some(serde_json::Value::Object(mut m)) = v {
                m.insert("installed".into(), json!(now));
                out.stdout.clear();
                message_value(&mut out, serde_json::Value::Object(m), format);
            } else {
                out.stdout.push_str(&ctx_protocol::toon::encode(&json!({ "installed": now })));
                out.stdout.push('\n');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_commit_counts_as_passed() {
        let sha = "7797c961665c0bc7171de9d72f6151e1b6e13338";
        assert_eq!(passed_commit(&format!(r#"{{"workflow_runs":[{{"head_sha":"{sha}"}}]}}"#)).as_deref(), Some(sha));
        assert_eq!(passed_commit(r#"{"total_count":0,"workflow_runs":[]}"#), None);
        assert_eq!(passed_commit(r#"{"workflow_runs":[{"head_sha":"--upload-pack=x"}]}"#), None);
        assert_eq!(passed_commit("rate limited"), None);
    }

    #[test]
    fn a_set_an_older_ctx_gathered_is_told_from_ours() {
        // As c4a32e8 writes it.
        let old: Set = serde_json::from_str(r#"{"ctx": "a", "ctx_app": "b", "bro": "c", "ctx_tui": null}"#).unwrap();
        assert!(old.older() && old.commits.ctx == "a");
        let ours = Set::of(&old.commits);
        let back: Set = serde_json::from_slice(&serde_json::to_vec(&ours).unwrap()).unwrap();
        assert!(!back.older() && back == ours);
    }

    #[test]
    fn short_commits_match_their_whole_one() {
        assert!(same("7797c961665c", "7797c961665c0bc7171de9d72f6151e1b6e13338"));
        assert!(!same("", "7797c961665c0bc7171de9d72f6151e1b6e13338"));
        assert!(!same("unknown", "7797c961665c0bc7171de9d72f6151e1b6e13338"));
    }
}
