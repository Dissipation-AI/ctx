//! Starting an account's own ctx server: how a tab opens in an agent's or a service's account. The
//! asker (`ctx switch`, running as you) sends one [`Start`] to the helper. The helper checks the
//! asker may start that account, opens a login session for it (PAM service `ctx-fence`: its
//! slice, private /tmp, whatever the machine adds, as for an SSH login), and in a child becomes
//! the account, fences it (the door) and runs `ctx server`, on no terminal and as its own
//! program in the eyes of macOS's privacy checks: it has neither this helper's permissions nor
//! the asker's. It answers with the pid at once, then waits for the server to end and closes the
//! session.
//!
//! Nothing of the asker's gets a hold in the account: it gives the path of the ctx to run and its
//! language settings, never a terminal or its other variables.
//!
//! Who may start whom: the machine's owner (and root) any agent or service. No agent starts another,
//! whatever groups it is in: it asks the other for work in a ticket. Never a
//! person, never a locked or removed account.

use crate::config::{Account, Desired, Kind};
use crate::sys::{self, Observe};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

/// One request: the account, the `ctx` to run as its server, and the asker's PATH and language
/// (anything else is left out, whatever the asker sends; the helper sets the rest).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Start {
    pub account: String,
    pub ctx: String,
    pub env: Vec<(String, String)>,
}

/// Whether a variable of the asker's is passed on.
pub fn passed_on(name: &str) -> bool {
    matches!(name, "PATH" | "LANG") || name.starts_with("LC_")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Started {
    Pid(i32),
    Refused(String),
}

/// On the wire, a start is an object (`{"start": …}`); a sentence is an array of words.
#[derive(Serialize, Deserialize)]
struct Envelope {
    start: Start,
}

/// The asker's side: send `s`; the pid of the started server.
pub fn request(s: &Start) -> Result<i32, String> {
    let path = crate::helper::socket();
    let mut stream = UnixStream::connect(&path)
        .map_err(|e| format!("ctx-fence's helper isn't running ({}: {e}); is ctx-fence installed?", path.display()))?;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(30)));
    let mut line = serde_json::to_vec(&Envelope { start: s.clone() }).map_err(|e| e.to_string())?;
    line.push(b'\n');
    stream.write_all(&line).map_err(|e| format!("couldn't send the request to ctx-fence's helper: {e}"))?;
    let mut answer = String::new();
    BufReader::new(&stream).read_line(&mut answer).map_err(|e| format!("ctx-fence's helper didn't answer: {e}"))?;
    match serde_json::from_str::<Started>(&answer) {
        Ok(Started::Pid(pid)) => Ok(pid),
        Ok(Started::Refused(m)) => Err(m),
        Err(_) => Err(format!("ctx-fence's helper answered: {}", answer.trim())),
    }
}

/// Whether `line` is a start request rather than a sentence.
pub fn parse(line: &[u8]) -> Option<Start> {
    serde_json::from_slice::<Envelope>(line).ok().map(|e| e.start)
}

/// May the account named `who` (root, uid 0, may always) start `target`?
pub fn may_ask(d: &Desired, who: &str, root: bool, target: &Account) -> Result<(), String> {
    if who == target.name {
        return Err("you are that account already: start it yourself".into());
    }
    if target.kind == Kind::Human {
        return Err(format!("{} is a person; only agents and services are started for someone", target.name));
    }
    if who == d.machine.owner || root {
        return Ok(());
    }
    Err(format!("{who} may not start {}: only {} starts other accounts", target.name, d.machine.owner))
}

/// The helper's side, in its own process for this connection (root). Answers on `sock`.
pub fn serve(sock: &UnixStream, asker: u32, s: Start) {
    let mut out = sock;
    let mut answer = |a: &Started| {
        if let Ok(mut v) = serde_json::to_vec(a) {
            v.push(b'\n');
            let _ = out.write_all(&v);
        }
    };
    let refuse = |m: String| {
        sys::log(&format!("start {} for uid {asker} refused: {m}", s.account));
        Started::Refused(m)
    };
    if !std::path::Path::new(&s.ctx).is_absolute() {
        return answer(&refuse("no ctx to start".into()));
    }
    let (d, a) = match crate::door::may_start(&s.account) {
        Ok(x) => x,
        Err(f) => return answer(&refuse(f.msg)),
    };
    let Some(asker_name) = sys::Machine.user_by_uid(asker).map(|u| u.name) else {
        return answer(&refuse(format!("uid {asker} has no account")));
    };
    if let Err(m) = may_ask(&d, &asker_name, asker == 0, &a) {
        return answer(&refuse(m));
    }
    let Some(user) = sys::Machine.user(&a.name) else { return answer(&refuse(format!("{} has no account", a.name))) };
    // Linux: a PAM login session (the account's slice, private /tmp). macOS's PAM sessions add
    // nothing a tab needs, and its limits are set below instead.
    let session = if cfg!(target_os = "linux") {
        match crate::pam::Session::open("ctx-fence", &a.name, &asker_name) {
            Ok(p) => Some(p),
            Err(m) => return answer(&refuse(format!("{}'s login session didn't open: {m}", a.name))),
        }
    } else {
        None
    };
    let mut env: Vec<(String, String)> = s.env.iter().filter(|(k, _)| passed_on(k)).cloned().collect();
    // The asker's PATH, without folders in its own home (the account can't reach them).
    let asker_home = sys::Machine.user(&asker_name).map(|u| u.home);
    let path = env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| {
            v.split(':')
                .filter(|p| asker_home.as_ref().is_none_or(|h| !std::path::Path::new(p).starts_with(h)))
                .collect::<Vec<_>>()
                .join(":")
        })
        .unwrap_or_default();
    env.retain(|(k, _)| k != "PATH");
    env.extend(environment(&d, &a, &user, session.as_ref(), &path));
    // SAFETY: fork in a single-threaded process; the child only makes system calls and execs.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return answer(&refuse("couldn't fork".into()));
    }
    if pid == 0 {
        let why = child(&d, &a, &user, &s.ctx, &env);
        sys::log(&format!("start {} for {asker_name}: {why}", a.name));
        // SAFETY: leave the child without running the parent's destructors (the PAM session).
        unsafe { libc::_exit(1) };
    }
    sys::log(&format!("start {}'s ctx server for {asker_name}: pid {pid}, {}", a.name, s.ctx));
    answer(&Started::Pid(pid));
    // macOS: the account's memory limit is held here while the server lives (no slice to hold it).
    #[cfg(target_os = "macos")]
    crate::memwatch::until_exit(pid, &a.name, user.uid);
    #[cfg(not(target_os = "macos"))]
    wait_for(pid);
    drop(session);
}

/// The child: become the account, fence it, run its server. Returns only with a message, when
/// something failed.
fn child(d: &Desired, a: &Account, user: &sys::User, ctx: &str, env: &[(String, String)]) -> String {
    if let Err(m) = become_account(d, a, user).and_then(|()| crate::door::confine(d, a).map_err(|f| f.msg)) {
        return m;
    }
    // Its output goes to the server's log in the account's own ctx folder, opened as the account.
    if let Err(e) = output_to_log(&user.home.join(crate::plan::CTX_DATA)) {
        return format!("couldn't open the server's log: {e}");
    }
    #[cfg(target_os = "macos")]
    let env = &with_mac_temp(env);
    format!("couldn't start {ctx}: {}", exec_server(ctx, env))
}

/// Become `a` for good, in a session of its own and in its home; not fenced yet
/// ([`crate::door::confine`]). For a freshly forked child of a root process.
pub fn become_account(d: &Desired, a: &Account, user: &sys::User) -> Result<(), String> {
    use std::ffi::CString;
    let name = CString::new(a.name.clone()).map_err(|_| "bad name")?;
    let home = CString::new(user.home.as_os_str().as_encoded_bytes()).unwrap_or_default();
    // SAFETY: system calls in a freshly forked, single-threaded child.
    unsafe {
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        // Its own session, without a terminal: it outlives whoever asked.
        libc::setsid();
        if libc::initgroups(name.as_ptr(), user.gid as _) != 0
            || libc::setgid(user.gid) != 0
            || libc::setuid(user.uid) != 0
        {
            return Err(format!("couldn't become {}", a.name));
        }
        // No way back: a uid that could return to root would be no boundary.
        if libc::getuid() != user.uid || libc::geteuid() != user.uid || libc::setuid(0) == 0 {
            return Err("the account switch didn't hold".into());
        }
        // Group-writable new files, so access-list masks keep write in shared folders (Linux;
        // macOS's access lists have no mask).
        #[cfg(target_os = "linux")]
        libc::umask(0o002);
        #[cfg(target_os = "macos")]
        mac_limits(d, a)?;
        if libc::chdir(home.as_ptr()) != 0 {
            libc::chdir(c"/".as_ptr());
        }
    }
    let _ = d;
    Ok(())
}

/// Wait for our own child; its exit status (128 and the signal's number if one ended it).
pub fn wait_for(pid: i32) -> i32 {
    let mut status = 0;
    // SAFETY: waits for our own child.
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return 1;
        }
    }
    if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { 128 + libc::WTERMSIG(status) }
}

/// The environment a session of `a`'s starts with: the PAM session's, the door's (with `path`), and
/// who it is.
pub fn environment(
    d: &Desired,
    a: &Account,
    user: &sys::User,
    session: Option<&crate::pam::Session>,
    path: &str,
) -> Vec<(String, String)> {
    let mut env = session.map(|s| s.env()).unwrap_or_default();
    env.extend(crate::door::environment(d, &a.name, path));
    env.push(("HOME".into(), user.home.display().to_string()));
    env.push(("USER".into(), a.name.clone()));
    env.push(("LOGNAME".into(), a.name.clone()));
    env.push(("SHELL".into(), if user.shell.is_empty() { "/bin/sh".into() } else { user.shell.clone() }));
    env
}

fn output_to_log(data: &std::path::Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(data)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(data.join("server.log"))?;
    let null = std::fs::File::open("/dev/null")?;
    // SAFETY: dup2 of descriptors we hold; the helper's connection (0) goes with it.
    unsafe {
        libc::dup2(null.as_raw_fd(), 0);
        libc::dup2(log.as_raw_fd(), 1);
        libc::dup2(log.as_raw_fd(), 2);
        // Nothing else of the helper's reaches the server.
        for fd in 3..256 {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    Ok(())
}

/// Become `ctx server`; returns only on failure.
#[cfg(not(target_os = "macos"))]
fn exec_server(ctx: &str, env: &[(String, String)]) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    std::process::Command::new(ctx).arg("server").env_clear().envs(env.iter().cloned()).exec()
}

/// Become `ctx server`; returns only on failure. macOS asks the "responsible process" when it
/// checks privacy permissions, and a child's is its parent's: this helper's, which has Full Disk
/// Access. The server becomes its own instead (`posix_spawn` in place, disclaiming ours), so it
/// has only what its account is given.
#[cfg(target_os = "macos")]
fn exec_server(ctx: &str, env: &[(String, String)]) -> std::io::Error {
    use std::ffi::CString;
    use std::io::Error;
    unsafe extern "C" {
        fn responsibility_spawnattrs_setdisclaim(
            attr: *mut libc::posix_spawnattr_t,
            disclaim: libc::c_int,
        ) -> libc::c_int;
    }
    let bad = || Error::other("a NUL in the path or environment");
    let Ok(program) = CString::new(ctx) else { return bad() };
    let Ok(env) = env.iter().map(|(k, v)| CString::new(format!("{k}={v}"))).collect::<Result<Vec<_>, _>>() else {
        return bad();
    };
    let argv = [program.as_ptr().cast_mut(), c"server".as_ptr().cast_mut(), std::ptr::null_mut()];
    let envp: Vec<*mut libc::c_char> =
        env.iter().map(|e| e.as_ptr().cast_mut()).chain([std::ptr::null_mut()]).collect();
    // SAFETY: an attribute object initialised before use, and NUL-terminated strings in
    // null-terminated vectors, all alive for the call.
    unsafe {
        let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
        let r = libc::posix_spawnattr_init(&mut attr);
        if r != 0 {
            return Error::from_raw_os_error(r);
        }
        let r = libc::posix_spawnattr_setflags(&mut attr, libc::POSIX_SPAWN_SETEXEC as libc::c_short);
        if r != 0 {
            return Error::from_raw_os_error(r);
        }
        // Never start it with the helper's permissions.
        if responsibility_spawnattrs_setdisclaim(&mut attr, 1) != 0 {
            return Error::other("macOS wouldn't separate it from the helper's permissions");
        }
        let mut pid = 0;
        let r = libc::posix_spawn(&mut pid, program.as_ptr(), std::ptr::null(), &attr, argv.as_ptr(), envp.as_ptr());
        Error::from_raw_os_error(r)
    }
}

/// macOS has no account slice: the limits it can hold are set on the process, right after the
/// switch (an account may lower its own hard limits, never raise them). Memory is watched by
/// this helper while the server lives (`memwatch`); disk and swap can't hold there (`apply` says so).
#[cfg(target_os = "macos")]
fn mac_limits(d: &Desired, a: &Account) -> Result<(), String> {
    let l =
        if a.kind == crate::config::Kind::Agent { a.limits.or(&d.machine.defaults.limits) } else { a.limits.clone() };
    // SAFETY: plain system calls on this process.
    unsafe {
        if let Some(n) = l.tasks {
            let want = n as libc::rlim_t;
            let r = libc::rlimit { rlim_cur: want, rlim_max: want };
            let mut now = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            if libc::setrlimit(libc::RLIMIT_NPROC, &r) != 0
                && !(libc::getrlimit(libc::RLIMIT_NPROC, &mut now) == 0 && now.rlim_max <= want)
            {
                return Err(format!("couldn't limit {} to {n} processes", a.name));
            }
        }
        // Below systemd's default weight of 100: low priority, CPU and disk.
        if l.cpu_weight.is_some_and(|w| w < 100) {
            if libc::setpriority(libc::PRIO_PROCESS, 0, 10) != 0 {
                return Err("couldn't lower the program's priority".into());
            }
            unsafe extern "C" {
                fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
            }
            // IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_THROTTLE.
            setiopolicy_np(0, 0, 3);
        }
    }
    Ok(())
}

/// The account's own temporary folder on macOS (asked for after the switch: it is per uid).
#[cfg(target_os = "macos")]
fn with_mac_temp(env: &[(String, String)]) -> Vec<(String, String)> {
    let mut buf = vec![0u8; 1024];
    // SAFETY: confstr writes at most buf.len() bytes, NUL included.
    let n = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, buf.as_mut_ptr().cast(), buf.len()) };
    let mut out: Vec<(String, String)> = env.iter().filter(|(k, _)| k != "TMPDIR").cloned().collect();
    if n > 1 && n <= buf.len() {
        buf.truncate(n - 1);
        out.push(("TMPDIR".into(), String::from_utf8_lossy(&buf).into_owned()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse_account, parse_machine};

    fn d(files: &[&str]) -> Desired {
        Desired {
            machine: parse_machine("owner = \"chuck\"\nuid_range = [20000, 59999]\n").unwrap(),
            accounts: files
                .iter()
                .map(|t| {
                    let name = t.split('"').nth(1).unwrap().to_string();
                    (name.clone(), parse_account(&name, t).unwrap())
                })
                .collect(),
            spaces: Default::default(),
        }
    }

    #[test]
    fn who_may_start_whom() {
        let d = d(&[
            "name = \"nng-a\"\nkind = \"agent\"\nuid = 20001\n",
            "name = \"nng-pm\"\nkind = \"agent\"\nuid = 20002\ngroups = [\"hire\"]\n",
            "name = \"bridge\"\nkind = \"service\"\nuid = 20003\n",
            "name = \"fixer\"\nkind = \"agent\"\nuid = 20004\n",
            "name = \"exec\"\nkind = \"agent\"\nuid = 20005\ngroups = [\"hire\", \"gpu\"]\n",
            "name = \"pat\"\nkind = \"human\"\nuid = 1001\n",
        ]);
        let t = |n: &str| d.accounts[n].clone();
        // The owner: any agent or service; never a person.
        assert!(may_ask(&d, "chuck", false, &t("nng-a")).is_ok());
        assert!(may_ask(&d, "chuck", false, &t("bridge")).is_ok());
        assert!(may_ask(&d, "chuck", false, &t("pat")).is_err());
        // No agent, whatever groups it is in, and nobody else.
        for (who, target) in [
            ("nng-pm", "nng-a"),
            ("nng-pm", "nng-pm"),
            ("fixer", "bridge"),
            ("exec", "bridge"),
            ("exec", "nng-a"),
            ("nng-a", "nng-pm"),
            ("pat", "nng-a"),
            ("stranger", "nng-a"),
        ] {
            assert!(may_ask(&d, who, false, &t(target)).is_err(), "{who} started {target}");
        }
        assert!(may_ask(&d, "root", true, &t("nng-a")).is_ok());
        // The request names its envelope, so a sentence can't be mistaken for one.
        assert!(parse(br#"["make","agent","x"]"#).is_none());
        let s = Start { account: "a".into(), ctx: "/usr/bin/ctx".into(), env: vec![] };
        assert_eq!(parse(&serde_json::to_vec(&Envelope { start: s.clone() }).unwrap()), Some(s));
        // Of the asker's environment, only where programs are and its language.
        assert!(passed_on("PATH") && passed_on("LC_ALL"));
        for no in ["AWS_SECRET_ACCESS_KEY", "SSH_AUTH_SOCK", "CTX_TAB", "DYLD_INSERT_LIBRARIES", "LD_PRELOAD"] {
            assert!(!passed_on(no), "{no}");
        }
    }
}
