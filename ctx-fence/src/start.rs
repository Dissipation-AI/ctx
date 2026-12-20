//! Starting a program as another account, with a terminal: how ctx opens a tab as an agent or a
//! service. The asker (ctx's server, running as you) sends one [`Start`] to the helper with the
//! tab's terminal attached (`SCM_RIGHTS`). The helper checks the asker may start that account,
//! opens a login session for it (PAM service `ctx-fence`: its slice, private /tmp, whatever the
//! machine adds, as for an SSH login), and in a child takes the terminal, becomes the account,
//! fences it (the door) and runs the program. It answers with the pid at once, then waits for the
//! program to end and closes the session.
//!
//! Who may start whom: the machine's owner any agent or service; an account that manages a
//! namespace the agents in it (an executive services too); a maintainer its service. Never a
//! person, never a locked or removed account.

use crate::config::{Account, Desired, Kind, State};
use crate::sys::{self, Observe};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

/// One request: the account, where to start, the program and its arguments (`argv[0]`
/// included), and the environment (the helper sets HOME, USER, LOGNAME, SHELL and the door's own).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Start {
    pub account: String,
    pub folder: String,
    pub program: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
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

/// The asker's side: send `s` with `tty` attached; the pid of the started program.
pub fn request(s: &Start, tty: RawFd) -> Result<i32, String> {
    let path = crate::helper::socket();
    let stream = UnixStream::connect(&path)
        .map_err(|e| format!("ctx-fence's helper isn't running ({}: {e}); is ctx-fence installed?", path.display()))?;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(30)));
    let mut line = serde_json::to_vec(&Envelope { start: s.clone() }).map_err(|e| e.to_string())?;
    line.push(b'\n');
    let mut cmsg = [0u8; 64];
    let mut iov = libc::iovec { iov_base: line.as_mut_ptr().cast(), iov_len: line.len() };
    // SAFETY: msghdr and its control buffer stay alive for sendmsg; one descriptor is attached.
    let sent = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
        *(libc::CMSG_DATA(c) as *mut RawFd) = tty;
        libc::sendmsg(stream.as_raw_fd(), &msg, 0)
    };
    if sent < 0 || sent as usize != line.len() {
        return Err(format!("couldn't send the request to ctx-fence's helper: {}", std::io::Error::last_os_error()));
    }
    let mut answer = String::new();
    BufReader::new(&stream).read_line(&mut answer).map_err(|e| format!("ctx-fence's helper didn't answer: {e}"))?;
    match serde_json::from_str::<Started>(&answer) {
        Ok(Started::Pid(pid)) => Ok(pid),
        Ok(Started::Refused(m)) => Err(m),
        Err(_) => Err(format!("ctx-fence's helper answered: {}", answer.trim())),
    }
}

/// The first line on the helper's connection and the descriptor attached to it, if any.
pub fn receive(fd: RawFd) -> Option<(Vec<u8>, Option<OwnedFd>)> {
    use std::os::fd::FromRawFd;
    let mut buf = vec![0u8; 256 * 1024];
    let mut cmsg = [0u8; 64];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    // SAFETY: msghdr points at live buffers for the duration of recvmsg.
    let (len, tty) = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg.as_mut_ptr().cast();
        msg.msg_controllen = cmsg.len() as _;
        let n = libc::recvmsg(fd, &mut msg, 0);
        if n <= 0 {
            return None;
        }
        let c = libc::CMSG_FIRSTHDR(&msg);
        let tty = if !c.is_null() && (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
            Some(OwnedFd::from_raw_fd(*(libc::CMSG_DATA(c) as *const RawFd)))
        } else {
            None
        };
        (n as usize, tty)
    };
    buf.truncate(len);
    // The rest of the line, if it didn't come in one piece (no descriptor rides on the rest).
    while !buf.ends_with(b"\n") && buf.len() < 1 << 20 {
        let mut more = [0u8; 4096];
        // SAFETY: read into a live buffer.
        let n = unsafe { libc::read(fd, more.as_mut_ptr().cast(), more.len()) };
        if n <= 0 {
            break;
        }
        buf.extend_from_slice(&more[..n as usize]);
    }
    Some((buf, tty))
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
    let a = d.accounts.get(who).ok_or_else(|| format!("{who} isn't in the record"))?;
    if a.state != State::Active || crate::plan::lock_path(&a.name).exists() {
        return Err(format!("{} is locked or removed", a.name));
    }
    let manages = a.manages_name(&target.name)
        && !a.manages.contains(&target.name)
        && (target.kind == Kind::Agent || a.is_executive());
    let maintains = target.kind == Kind::Service && a.maintains.contains(&target.name);
    if manages || maintains {
        Ok(())
    } else {
        Err(format!("{who} may not start {}: it neither manages nor maintains it", target.name))
    }
}

/// The helper's side, in its own process for this connection (root). Answers on `sock`.
pub fn serve(sock: &UnixStream, asker: u32, s: Start, tty: Option<OwnedFd>) {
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
    let Some(tty) = tty else { return answer(&refuse("no terminal came with the request".into())) };
    if s.program.is_empty() || s.argv.is_empty() {
        return answer(&refuse("no program to start".into()));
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
    let tty_name = tty_name(tty.as_raw_fd());
    // Linux: a PAM login session (the account's slice, private /tmp). macOS's PAM sessions add
    // nothing a tab needs, and its limits are set below instead.
    let session = if cfg!(target_os = "linux") {
        match crate::pam::Session::open("ctx-fence", &a.name, tty_name.as_deref(), &asker_name) {
            Ok(p) => Some(p),
            Err(m) => return answer(&refuse(format!("{}'s login session didn't open: {m}", a.name))),
        }
    } else {
        None
    };
    let mut env: Vec<(String, String)> = s
        .env
        .iter()
        .filter(|(k, _)| {
            !k.starts_with("DYLD_")
                && !k.starts_with("LD_")
                && !matches!(k.as_str(), "HOME" | "USER" | "LOGNAME" | "SHELL" | "TMPDIR" | "XDG_RUNTIME_DIR")
        })
        .cloned()
        .collect();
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
    env.extend(session.as_ref().map(|s| s.env()).unwrap_or_default());
    env.extend(crate::door::environment(&d, &a.name, &path));
    env.push(("HOME".into(), user.home.display().to_string()));
    env.push(("USER".into(), a.name.clone()));
    env.push(("LOGNAME".into(), a.name.clone()));
    env.push(("SHELL".into(), if user.shell.is_empty() { "/bin/sh".into() } else { user.shell.clone() }));
    // SAFETY: fork in a single-threaded process; the child only makes system calls and execs.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return answer(&refuse("couldn't fork".into()));
    }
    if pid == 0 {
        let why = child(&d, &a, &user, &s, &env, tty.as_raw_fd());
        let _ = writeln!(std::io::stderr(), "ctx-fence: {why}");
        sys::log(&format!("start {} for {asker_name}: {why}", a.name));
        // SAFETY: leave the child without running the parent's destructors (the PAM session).
        unsafe { libc::_exit(1) };
    }
    drop(tty);
    sys::log(&format!("start {} for {asker_name}: pid {pid}, {}", a.name, s.program));
    answer(&Started::Pid(pid));
    // macOS: the account's memory limit is held here while the tab lives (no slice to hold it).
    #[cfg(target_os = "macos")]
    crate::memwatch::until_exit(pid, &a.name, user.uid);
    #[cfg(not(target_os = "macos"))]
    {
        let mut status = 0;
        // SAFETY: waits for our own child.
        while unsafe { libc::waitpid(pid, &mut status, 0) } < 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
        {}
    }
    drop(session);
}

fn tty_name(fd: RawFd) -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: ttyname_r writes at most buf.len() bytes.
    let r = unsafe { libc::ttyname_r(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if r != 0 {
        return None;
    }
    let n = buf.iter().position(|b| *b == 0).unwrap_or(0);
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// The child: take the terminal, become the account, fence it, run the program. Returns only
/// with a message, when something failed.
fn child(d: &Desired, a: &Account, user: &sys::User, s: &Start, env: &[(String, String)], tty: RawFd) -> String {
    use std::ffi::CString;
    let Ok(name) = CString::new(a.name.clone()) else { return "bad name".into() };
    // SAFETY: system calls in a freshly forked, single-threaded child.
    unsafe {
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
        libc::setsid();
        if libc::ioctl(tty, libc::TIOCSCTTY as _, 0) != 0 {
            return "couldn't take the tab's terminal".into();
        }
        for target in 0..3 {
            libc::dup2(tty, target);
        }
        if tty > 2 {
            libc::close(tty);
        }
        if libc::initgroups(name.as_ptr(), user.gid as _) != 0
            || libc::setgid(user.gid) != 0
            || libc::setuid(user.uid) != 0
        {
            return format!("couldn't become {}", a.name);
        }
        // No way back: a uid that could return to root would be no boundary.
        if libc::getuid() != user.uid || libc::geteuid() != user.uid || libc::setuid(0) == 0 {
            return "the account switch didn't hold".into();
        }
        // Group-writable new files, so access-list masks keep write in shared folders (Linux;
        // macOS's access lists have no mask).
        #[cfg(target_os = "linux")]
        libc::umask(0o002);
        #[cfg(target_os = "macos")]
        if let Err(m) = mac_limits(d, a) {
            return m;
        }
        let folder = CString::new(s.folder.clone()).unwrap_or_default();
        let home = CString::new(user.home.as_os_str().as_encoded_bytes()).unwrap_or_default();
        if libc::chdir(folder.as_ptr()) != 0 {
            libc::chdir(home.as_ptr());
        }
    }
    if let Err(f) = crate::door::confine(d, a) {
        return f.msg;
    }
    #[cfg(target_os = "macos")]
    let env = &with_mac_temp(env);
    use std::os::unix::process::CommandExt;
    let e = std::process::Command::new(&s.program)
        .arg0(&s.argv[0])
        .args(&s.argv[1..])
        .env_clear()
        .envs(env.iter().cloned())
        .exec();
    format!("couldn't start {}: {e}", s.program)
}

/// macOS has no account slice: the limits it can hold are set on the process, right after the
/// switch (an account may lower its own hard limits, never raise them). Memory is watched by
/// this helper while the tab lives (`memwatch`); disk and swap can't hold there (`apply` says so).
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
            "name = \"nng-pm\"\nkind = \"agent\"\nuid = 20002\nmanages = [\"nng\"]\n",
            "name = \"bridge\"\nkind = \"service\"\nuid = 20003\n",
            "name = \"fixer\"\nkind = \"agent\"\nuid = 20004\nmaintains = [\"bridge\"]\n",
            "name = \"exec\"\nkind = \"agent\"\nuid = 20005\nmanages = [\"*\"]\n",
            "name = \"pat\"\nkind = \"human\"\nuid = 1001\n",
        ]);
        let t = |n: &str| d.accounts[n].clone();
        // The owner: any agent or service; never a person.
        assert!(may_ask(&d, "chuck", false, &t("nng-a")).is_ok());
        assert!(may_ask(&d, "chuck", false, &t("bridge")).is_ok());
        assert!(may_ask(&d, "chuck", false, &t("pat")).is_err());
        // A PM: agents in its namespace, not services, not itself.
        assert!(may_ask(&d, "nng-pm", false, &t("nng-a")).is_ok());
        assert!(may_ask(&d, "nng-pm", false, &t("bridge")).is_err());
        assert!(may_ask(&d, "nng-pm", false, &t("nng-pm")).is_err());
        // A maintainer: its service only.
        assert!(may_ask(&d, "fixer", false, &t("bridge")).is_ok());
        assert!(may_ask(&d, "fixer", false, &t("nng-a")).is_err());
        // The executive: services too.
        assert!(may_ask(&d, "exec", false, &t("bridge")).is_ok());
        // Anyone else: nothing.
        assert!(may_ask(&d, "nng-a", false, &t("nng-pm")).is_err());
        assert!(may_ask(&d, "stranger", false, &t("nng-a")).is_err());
        // The request names its envelope, so a sentence can't be mistaken for one.
        assert!(parse(br#"["make","agent","x"]"#).is_none());
        let s = Start {
            account: "a".into(),
            folder: "/".into(),
            program: "/bin/sh".into(),
            argv: vec!["-sh".into()],
            env: vec![],
        };
        assert_eq!(parse(&serde_json::to_vec(&Envelope { start: s.clone() }).unwrap()), Some(s));
    }
}
