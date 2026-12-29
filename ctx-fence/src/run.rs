//! `ctx-fence run in agent "a" "command"`: root (a systemd unit) starts an account's work, as sshd
//! would: a login session of its own (PAM), the door's fences, and a piped tab of the account's ctx
//! server, so it is recorded and seen like any other. It ends with the command's exit status.
//!
//! When the command ends, or is stopped (SIGTERM, which systemd sends when its time is up), what it
//! left running ends too. What the account started in ctx tabs goes on: that is where work that
//! outlives a run belongs.

use crate::sys::{self, Fail, Observe, Res};

/// Every process of a run has this in its environment, with the run's own value.
const MARK: &str = "CTX_FENCE_RUN";

/// The signals that stop a run, as a set.
fn stops() -> libc::sigset_t {
    // SAFETY: fills in a set of our own.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, sig);
        }
        set
    }
}

pub fn run(name: &str, command: &str, given: Vec<(String, String)>) -> Res<i32> {
    if !sys::is_root() || std::env::var_os(crate::helper::CALLER_ENV).is_some() {
        return Err(Fail::noperm("only root starts an account's work; ask for it in a ticket"));
    }
    let (d, a) = crate::door::may_start(name)?;
    let user = sys::Machine.user(name).ok_or_else(|| Fail::noperm(format!("{name} has no account")))?;
    let session = if cfg!(target_os = "linux") {
        Some(crate::pam::Session::open("ctx-fence", name, "root").map_err(Fail::failed)?)
    } else {
        None
    };
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
    let mut env = crate::start::environment(&d, &a, &user, session.as_ref(), &path);
    env.extend(given);
    let mark = format!("{}-{}", std::process::id(), sys::run(&["date", "+%s%N"]).unwrap_or_default().trim());
    // Held from before the fork, so a stop that comes early isn't missed.
    let stops = stops();
    // SAFETY: fork in a single-threaded process; the child leaves by exec or _exit.
    let pid = unsafe {
        libc::pthread_sigmask(libc::SIG_BLOCK, &stops, std::ptr::null_mut());
        libc::fork()
    };
    if pid < 0 {
        return Err(Fail::failed("couldn't fork"));
    }
    if pid == 0 {
        // SAFETY: the command gets signals as usual.
        unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &stops, std::ptr::null_mut()) };
        let why = child(&d, &a, &user, command, &env, &mark);
        eprintln!("ctx-fence: {why}");
        // SAFETY: leave without running the parent's destructors (the PAM session).
        unsafe { libc::_exit(126) };
    }
    // A stop ends all of the run, not only the command: a child of the command's that lives on keeps
    // its output open, and the command's tab, which is what is waited for, stays for that.
    let (uid, marked) = (a.uid, mark.clone());
    std::thread::spawn(move || {
        let mut sig = 0;
        // SAFETY: waits for signals this process holds; then signals our own child.
        while unsafe { libc::sigwait(&stops, &mut sig) } == 0 {
            unsafe { libc::kill(pid, libc::SIGTERM) };
            end_marked(uid, &marked);
        }
    });
    sys::log(&format!("run in {name}: started"));
    let code = crate::start::wait_for(pid);
    let left = end_marked(a.uid, &mark);
    sys::log(&format!("run in {name}: ended with {code}; {left} process(es) it left were ended"));
    drop(session);
    Ok(code)
}

/// The child: become the account, fence it, run the command. Returns only when something failed.
fn child(
    d: &crate::config::Desired,
    a: &crate::config::Account,
    user: &sys::User,
    command: &str,
    env: &[(String, String)],
    mark: &str,
) -> String {
    if let Err(m) = crate::start::become_account(d, a, user) {
        return m;
    }
    let server = crate::door::restart_if_marked(&a.name, a.uid);
    if let Err(f) = crate::door::confine(d, a) {
        return f.msg;
    }
    // SAFETY: single-threaded; the environment is this run's from here on.
    unsafe {
        for (k, _) in std::env::vars_os() {
            std::env::remove_var(k);
        }
        for (k, v) in env {
            std::env::set_var(k, v);
        }
    }
    let shell = if user.shell.is_empty() { "/bin/sh" } else { user.shell.as_str() };
    let argv = crate::door::in_a_tab(shell, command, server);
    // The account's server first, if none runs: started by the command it would carry the run's
    // mark, and end with it.
    if argv[0] != *shell {
        let quiet = std::process::Stdio::null;
        let _ = std::process::Command::new(&argv[0])
            .args(["list", "tabs"])
            .stdin(quiet())
            .stdout(quiet())
            .stderr(quiet())
            .status();
    }
    // SAFETY: as above.
    unsafe { std::env::set_var(MARK, mark) };
    crate::door::exec(&argv).err().map(|f| f.msg).unwrap_or_default()
}

/// End every process of `uid` that carries `mark`, asking first; how many there were.
fn end_marked(uid: u32, mark: &str) -> usize {
    let want = format!("{MARK}={mark}").into_bytes();
    let marked = || -> Vec<i32> {
        ctx_accounts::accounts::processes_of(uid)
            .into_iter()
            .filter(|p| {
                std::fs::read(format!("/proc/{p}/environ")).is_ok_and(|e| e.split(|b| *b == 0).any(|v| v == want))
            })
            .collect()
    };
    let first = marked();
    for (sig, wait) in [(libc::SIGTERM, 2000), (libc::SIGKILL, 1000)] {
        for p in marked() {
            // SAFETY: kill by pid, just listed as this run's.
            unsafe { libc::kill(p, sig) };
        }
        let until = std::time::Instant::now() + std::time::Duration::from_millis(wait);
        while std::time::Instant::now() < until && !marked().is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    first.len()
}
