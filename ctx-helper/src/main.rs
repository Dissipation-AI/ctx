//! `ctx-helper`: starts an agent's tab as the agent's own account, and makes and removes agents'
//! accounts and spaces. See `ctx-protocol/src/helper.rs` for the rules and the wire format.
//!
//! Installed as a launchd daemon (root). It listens on one socket, answers only the account in
//! its root-owned `helper.toml`, and for each request to start a tab: checks that the agent is an
//! agent's account (in ctx-agents, standard, not the owner), forks, and in the child takes the
//! attached terminal, becomes the account (groups, gid, uid, in that order, checked) and runs the
//! program. The parent replies with the pid and goes back to listening.
//!
//! Usage: `ctx-helper` (by launchd or systemd). `CTX_HELPER_SOCKET` and `CTX_HELPER_CONFIG` move
//! its socket and rules (tests).

use ctx_accounts::{accounts, acl};
use ctx_protocol::helper::{
    EntryFor, Grant, HELPER_VERSION, HelperConfig, HelperReply, HelperRequest, SpawnReply, SpawnRequest, StarterFile,
    config_path, socket,
};
use std::ffi::{CStr, CString};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn sandbox_check(pid: libc::pid_t, operation: *const libc::c_char, filter: libc::c_int, ...) -> libc::c_int;
    fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
}

#[derive(Debug)]
struct Account {
    name: CString,
    uid: libc::uid_t,
    gid: libc::gid_t,
    home: String,
    shell: String,
}

fn account(name: &str) -> Option<Account> {
    let n = CString::new(name).ok()?;
    // SAFETY: getpwnam returns static storage or null; copied out at once.
    unsafe {
        let pw = libc::getpwnam(n.as_ptr());
        if pw.is_null() {
            return None;
        }
        let s = |p: *const libc::c_char| {
            if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
        };
        Some(Account { name: n, uid: (*pw).pw_uid, gid: (*pw).pw_gid, home: s((*pw).pw_dir), shell: s((*pw).pw_shell) })
    }
}

#[cfg(test)]
fn account_name(uid: libc::uid_t) -> Option<String> {
    // SAFETY: getpwuid returns static storage or null; copied out at once.
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() { None } else { Some(CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned()) }
    }
}

/// One JSON line and the descriptor attached to it, if any.
fn receive(stream: &UnixStream) -> Option<(Vec<u8>, Option<OwnedFd>)> {
    let mut buf = vec![0u8; 1 << 20];
    let mut cmsg = [0u8; 64];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    // SAFETY: msghdr points at live buffers for the duration of recvmsg.
    let (len, fd) = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg.as_mut_ptr().cast();
        msg.msg_controllen = cmsg.len() as _;
        let n = libc::recvmsg(stream.as_raw_fd(), &mut msg, 0);
        if n <= 0 {
            return None;
        }
        let c = libc::CMSG_FIRSTHDR(&msg);
        let fd = if !c.is_null() && (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
            Some(OwnedFd::from_raw_fd(*(libc::CMSG_DATA(c) as *const RawFd)))
        } else {
            None
        };
        (n as usize, fd)
    };
    buf.truncate(len);
    // The rest of the line, if it didn't come in one piece.
    let mut reader = BufReader::new(stream);
    if !buf.ends_with(b"\n") {
        let mut more = Vec::new();
        reader.read_until(b'\n', &mut more).ok()?;
        buf.extend(more);
    }
    Some((buf, fd))
}

fn answer(mut stream: &UnixStream, r: &HelperReply) {
    if let Ok(mut s) = serde_json::to_vec(r) {
        s.push(b'\n');
        let _ = stream.write_all(&s);
    }
}

fn reply(mut stream: &UnixStream, r: &SpawnReply) {
    if let Ok(mut s) = serde_json::to_vec(r) {
        s.push(b'\n');
        let _ = stream.write_all(&s);
    }
}

/// Check a request to start a tab. `Ok` gives the account to become: the agent's, which is in
/// ctx-agents, standard, and not the owner's.
fn check(req: &SpawnRequest, owner: libc::uid_t) -> Result<Account, String> {
    agent(&req.agent, owner)?;
    match accounts::is_locked(&req.agent) {
        Some(false) => {}
        Some(true) => {
            return Err(format!(
                "\"{}\" is locked; `ctx unlock agent \"{}\"` lets it start again.",
                req.agent, req.agent
            ));
        }
        // Root can always tell for an account ctx made; if it can't, nothing starts.
        None => return Err(format!("couldn't tell whether \"{}\" is locked, so it doesn't start.", req.agent)),
    }
    let a = account(&req.agent).ok_or_else(|| format!("There's no account \"{}\".", req.agent))?;
    if req.program.is_empty() || req.argv.is_empty() {
        return Err("No program to start.".into());
    }
    Ok(a)
}

/// The child: take the terminal, become the account, run the program.
/// Only returns (with a message) if something failed; the caller exits.
fn become_and_exec(req: &SpawnRequest, a: &Account, tty: RawFd) -> String {
    // SAFETY: plain system calls in a freshly forked, single-threaded child.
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
        // (Already that account: an unprivileged test run.)
        if libc::getuid() != a.uid
            && (libc::initgroups(a.name.as_ptr(), a.gid as _) != 0
                || libc::setgid(a.gid) != 0
                || libc::setuid(a.uid) != 0)
        {
            return format!("couldn't become {}", a.name.to_string_lossy());
        }
        // Limits, set right after the switch: an account may lower its own hard limits but
        // never raise them again, so these hold.
        // A limit that can't be set stops the start, unless the one in place is already as tight.
        if req.limits.processes > 0 {
            let want = req.limits.processes as libc::rlim_t;
            let l = libc::rlimit { rlim_cur: want, rlim_max: want };
            let mut now = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            if libc::setrlimit(libc::RLIMIT_NPROC, &l) != 0
                && !(libc::getrlimit(libc::RLIMIT_NPROC, &mut now) == 0 && now.rlim_max <= want)
            {
                return format!("couldn't limit {} to {want} processes", a.name.to_string_lossy());
            }
        }
        if req.limits.low_priority {
            if libc::setpriority(libc::PRIO_PROCESS, 0, 10) != 0 {
                return "couldn't lower the program's priority".into();
            }
            #[cfg(target_os = "macos")]
            // IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_THROTTLE.
            setiopolicy_np(0, 0, 3);
        }
        // Group-writable new files, so access-list masks on Linux keep write for shared folders.
        #[cfg(not(target_os = "macos"))]
        libc::umask(0o002);
        // No way back: a uid that could return to ours would be no boundary.
        if libc::getuid() != a.uid || libc::geteuid() != a.uid || (a.uid != 0 && libc::setuid(0) == 0) {
            return "the account switch didn't hold".into();
        }
    }
    let mut env: Vec<(String, String)> = req
        .env
        .iter()
        .filter(|(k, _)| {
            !k.starts_with("DYLD_") && !matches!(k.as_str(), "HOME" | "USER" | "LOGNAME" | "SHELL" | "TMPDIR")
        })
        .cloned()
        .collect();
    let user = a.name.to_string_lossy().into_owned();
    env.push(("HOME".into(), a.home.clone()));
    env.push(("USER".into(), user.clone()));
    env.push(("LOGNAME".into(), user));
    env.push(("SHELL".into(), if a.shell.is_empty() { "/bin/zsh".into() } else { a.shell.clone() }));
    env.push(("TMPDIR".into(), user_temp()));
    let folder = CString::new(req.folder.clone()).unwrap_or_default();
    let home = CString::new(a.home.clone()).unwrap_or_default();
    // SAFETY: valid C strings.
    unsafe {
        if libc::chdir(folder.as_ptr()) != 0 {
            libc::chdir(home.as_ptr());
        }
    }
    use std::os::unix::process::CommandExt;
    let e =
        std::process::Command::new(&req.program).arg0(&req.argv[0]).args(&req.argv[1..]).env_clear().envs(env).exec();
    format!("couldn't start {}: {e}", req.program)
}

/// The account's own temporary folder (the helper has already become the account).
fn user_temp() -> String {
    #[cfg(target_os = "macos")]
    {
        let mut tmp = [0u8; 1024];
        // SAFETY: confstr writes at most the buffer's length.
        let n = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, tmp.as_mut_ptr().cast(), tmp.len()) };
        if n > 0 && n <= tmp.len() {
            return String::from_utf8_lossy(&tmp[..n - 1]).into_owned();
        }
    }
    "/tmp".into()
}

/// The process on the other end of the socket (as it was when it connected).
#[cfg(target_os = "macos")]
fn peer_pid(fd: RawFd) -> Option<libc::pid_t> {
    const SOL_LOCAL: libc::c_int = 0;
    const LOCAL_PEERPID: libc::c_int = 2;
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: getsockopt with a pid-sized out-buffer.
    let r = unsafe { libc::getsockopt(fd, SOL_LOCAL, LOCAL_PEERPID, (&mut pid as *mut libc::pid_t).cast(), &mut len) };
    (r == 0 && pid > 0).then_some(pid)
}

/// Whether the caller is inside a Seatbelt sandbox (a program of the owner's that something
/// fenced in, such as a coding agent's own sandbox): it gets no root help to step outside it.
/// Unknown counts as sandboxed.
#[cfg(target_os = "macos")]
fn caller_sandboxed(fd: RawFd) -> bool {
    let Some(pid) = peer_pid(fd) else { return true };
    // SAFETY: a null operation asks only whether the process is sandboxed.
    unsafe { sandbox_check(pid, std::ptr::null(), 0) != 0 }
}

#[cfg(not(target_os = "macos"))]
fn caller_sandboxed(_fd: RawFd) -> bool {
    false
}

/// The account on the other end of the socket.
fn peer_uid(fd: RawFd) -> Option<libc::uid_t> {
    #[cfg(target_os = "macos")]
    {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: getpeereid with valid out-pointers.
        (unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } == 0).then_some(uid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: SO_PEERCRED fills a ucred.
        let r = unsafe {
            libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len)
        };
        (r == 0).then_some(cred.uid)
    }
}

fn serve_one(stream: UnixStream, owner_uid: libc::uid_t) {
    if peer_uid(stream.as_raw_fd()) != Some(owner_uid) {
        return reply(&stream, &SpawnReply::Refused { message: "Only the ctx server's account may ask.".into() });
    }
    if caller_sandboxed(stream.as_raw_fd()) {
        return reply(
            &stream,
            &SpawnReply::Refused {
                message: "Sandboxed processes can't use the helper; the ctx server asks it.".into(),
            },
        );
    }
    let Some((line, fd)) = receive(&stream) else { return };
    if let Ok(req) = serde_json::from_slice::<HelperRequest>(&line) {
        return answer(&stream, &handle(req, owner_uid));
    }
    let Some(tty) = fd else {
        return reply(
            &stream,
            &SpawnReply::Refused { message: "The request needs the tab's terminal attached.".into() },
        );
    };
    let req: SpawnRequest = match serde_json::from_slice(&line) {
        Ok(r) => r,
        Err(e) => {
            return reply(
                &stream,
                &SpawnReply::Refused { message: format!("The helper couldn't read that request: {e}") },
            );
        }
    };
    let a = match check(&req, owner_uid) {
        Ok(a) => a,
        Err(message) => return reply(&stream, &SpawnReply::Refused { message }),
    };
    // SAFETY: fork in this single-threaded program; the child execs or exits.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return reply(&stream, &SpawnReply::Refused { message: "couldn't start a process (fork failed)".into() });
    }
    if pid == 0 {
        drop(stream);
        let msg = become_and_exec(&req, &a, tty.as_raw_fd());
        let _ = writeln!(std::io::stderr(), "ctx-helper: {msg}");
        // SAFETY: leave the child without running the parent's destructors.
        unsafe { libc::_exit(127) };
    }
    drop(tty);
    reply(&stream, &SpawnReply::Started { pid });
}

// ---------------------------------------------------------------------------------------------
// Accounts
// ---------------------------------------------------------------------------------------------

fn handle(req: HelperRequest, owner: libc::uid_t) -> HelperReply {
    let r = match req {
        HelperRequest::Version => return HelperReply::Version { version: HELPER_VERSION },
        HelperRequest::MakeAccount { name, full_name, files } => make_account(&name, &full_name, &files, owner),
        HelperRequest::MakeSpace { name } => make_space(&name, owner),
        HelperRequest::RemoveSpace { name, trash_folder } => remove_space(&name, trash_folder, owner),
        HelperRequest::SetSpaceMember { space, agent: who, member } => agent(&who, owner).and_then(|_| {
            let s = accounts::space(&space).ok_or_else(|| format!("There's no space \"{space}\"."))?;
            accounts::set_space_member(&space, &who, member)?;
            Ok(if member {
                format!("\"{who}\" is in the space \"{space}\" ({}). Its new tabs can use it.", s.folder)
            } else {
                format!("\"{who}\" is out of the space \"{space}\". Tabs it has open keep it until they close.")
            })
        }),
        HelperRequest::RemoveAccount { name, trash_home } => remove_account(&name, trash_home, owner),
        HelperRequest::SetFullName { name, full_name } => agent(&name, owner)
            .and_then(|_| accounts::set_full_name(&name, &full_name))
            .map(|_| format!("\"{name}\" is called \"{full_name}\" now.")),
        HelperRequest::Share { path, entry, grant } => share(Path::new(&path), entry, grant, owner),
        HelperRequest::SetLocked { name, locked } => set_locked(&name, locked, owner),
        HelperRequest::Locked { name } => {
            return match agent(&name, owner) {
                Ok(_) => match accounts::is_locked(&name) {
                    Some(yes) => HelperReply::Answer { yes },
                    None => HelperReply::Refused { message: format!("couldn't tell whether \"{name}\" is locked") },
                },
                Err(message) => HelperReply::Refused { message },
            };
        }
        HelperRequest::MayAccess { account, path, write } => {
            return match agent(&account, owner) {
                Ok(a) => HelperReply::Answer { yes: may_access(&a, &path, write) },
                Err(message) => HelperReply::Refused { message },
            };
        }
    };
    match r {
        Ok(message) => HelperReply::Done { message },
        Err(message) => HelperReply::Refused { message },
    }
}

/// An agent's account (in ctx-agents, standard, not the owner).
fn agent(name: &str, owner: libc::uid_t) -> Result<accounts::Account, String> {
    let a = accounts::by_name(name).ok_or_else(|| format!("There's no account \"{name}\"."))?;
    if !accounts::is_agent(&a) || a.uid == 0 || a.uid == owner || accounts::is_admin(name) {
        return Err(format!("\"{name}\" isn't an agent's account."));
    }
    Ok(a)
}

fn lstat(p: &Path) -> Option<std::fs::Metadata> {
    std::fs::symlink_metadata(p).ok()
}

/// A real folder (not a link) owned by `uid`.
fn owned_folder(p: &Path, uid: libc::uid_t) -> bool {
    use std::os::unix::fs::MetadataExt;
    lstat(p).is_some_and(|m| m.is_dir() && m.uid() == uid)
}

fn chown(p: &Path, uid: u32, gid: u32) -> std::io::Result<()> {
    std::os::unix::fs::lchown(p, Some(uid), Some(gid))
}

fn make_account(name: &str, full_name: &str, files: &[StarterFile], owner: libc::uid_t) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt;
    let home = accounts::home_of(name);
    let home_path = PathBuf::from(&home);
    if lstat(&home_path).is_some() {
        return Err(format!("{home} exists already; move it away or choose another name."));
    }
    let a = accounts::make(name, full_name)?;
    let undo = |e: String| {
        let _ = accounts::remove(name);
        e
    };
    // Made here, as root: the agent's from the start, private to it.
    std::fs::create_dir(&home_path).map_err(|e| undo(format!("couldn't make {home}: {e}")))?;
    chown(&home_path, a.uid, a.gid).map_err(|e| undo(format!("couldn't give {home} to the agent: {e}")))?;
    let _ = std::fs::set_permissions(&home_path, std::fs::Permissions::from_mode(0o700));
    for f in files {
        let rel = Path::new(&f.path);
        if rel.is_absolute() || rel.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            continue;
        }
        let p = home_path.join(rel);
        if let Some(dir) = p.parent()
            && lstat(dir).is_none()
        {
            let _ = std::fs::create_dir_all(dir);
            let _ = chown(dir, a.uid, a.gid);
        }
        if std::fs::write(&p, &f.text).is_ok() {
            let (u, g) =
                if f.yours { (owner, accounts::by_uid(owner).map(|o| o.gid).unwrap_or(0)) } else { (a.uid, a.gid) };
            let _ = chown(&p, u, g);
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644));
        }
    }
    // You keep full access to everything in it, now and later.
    acl::Node::open(&home_path)
        .and_then(|n| acl::apply_node(&n, acl::Who::User(owner), Some(acl::Access::Write), &mut |_| {}))
        .map_err(|e| undo(format!("couldn't give you access to {home}: {e}")))?;
    Ok(format!("Made the agent \"{name}\" (account {}, uid {}) with its home at {home}.", a.name, a.uid))
}

/// A space: its group, and its folder in the spaces folder (root's), yours, closed to everyone
/// but the group, which may read and write everything in it. You may too, whoever made a file.
fn make_space(name: &str, owner: libc::uid_t) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt;
    let root = accounts::spaces_dir();
    if lstat(&root).is_none() {
        std::fs::create_dir_all(&root).map_err(|e| format!("couldn't make {}: {e}", root.display()))?;
        let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755));
    }
    let dir = root.join(name);
    if lstat(&dir).is_some() {
        return Err(format!("{} exists already; move it away or choose another name.", dir.display()));
    }
    let gid = accounts::make_space_group(name)?;
    let undo = |e: String| {
        let _ = accounts::remove_space_group(name);
        e
    };
    std::fs::create_dir(&dir).map_err(|e| undo(format!("couldn't make {}: {e}", dir.display())))?;
    chown(&dir, owner, gid).map_err(|e| undo(format!("couldn't give {} to you: {e}", dir.display())))?;
    // New files keep the space's group (setgid: Linux needs it, macOS does it anyway).
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o2770));
    for who in [acl::Who::Group(gid), acl::Who::User(owner)] {
        acl::Node::open(&dir)
            .and_then(|n| acl::apply_node(&n, who, Some(acl::Access::Write), &mut |_| {}))
            .map_err(|e| undo(format!("couldn't open {} to the space: {e}", dir.display())))?;
    }
    Ok(format!(
        "Made the space \"{name}\" at {}. Add agents to it: ctx add agent \"<name>\" to space \"{name}\"",
        dir.display()
    ))
}

fn remove_space(name: &str, trash_folder: bool, owner: libc::uid_t) -> Result<String, String> {
    let s = accounts::space(name).ok_or_else(|| format!("There's no space \"{name}\"."))?;
    let mut msg = String::new();
    let dir = PathBuf::from(&s.folder);
    if trash_folder && owned_folder(&dir, owner) {
        let to = to_trash(&dir, name, owner, None)?;
        msg = format!(" Its folder is in your Trash ({}).", to.display());
    }
    accounts::remove_space_group(name)?;
    Ok(format!("Removed the space \"{name}\".{msg}"))
}

/// Move `path` to your Trash as `<name>-<time>`; what agents made in it (and what `gone`, an
/// agent's account just deleted, owned) becomes yours. When macOS won't move the folder itself
/// (newer macOS keeps a home where it is), its contents go into that Trash folder instead and
/// the emptied folder is removed.
/// An error macOS gives even root when the helper lacks Full Disk Access, with how to grant it.
fn with_full_disk_access(e: String, sign: &str) -> String {
    if !cfg!(target_os = "macos") || !e.contains(sign) {
        return e;
    }
    let me = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "ctx-helper".into());
    format!(
        "{e}. macOS lets only programs with Full Disk Access delete accounts and their homes: in System Settings > \
         Privacy & Security > Full Disk Access, press +, press Cmd-Shift-G, enter {me}, and turn it on; then run \
         this again"
    )
}

fn to_trash(path: &Path, name: &str, owner: libc::uid_t, gone: Option<libc::uid_t>) -> Result<PathBuf, String> {
    let you = accounts::by_uid(owner).ok_or("There's no owner account.")?;
    let trash = PathBuf::from(&you.home).join(".Trash");
    let _ = std::fs::create_dir_all(&trash);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let to = trash.join(format!("{name}-{stamp}"));
    if std::fs::rename(path, &to).is_err() {
        let fail = |e: std::io::Error| format!("couldn't move {} to the Trash: {e}", path.display());
        std::fs::create_dir(&to).map_err(fail)?;
        let _ = chown(&to, owner, you.gid);
        for entry in std::fs::read_dir(path).map_err(fail)? {
            let entry = entry.map_err(fail)?;
            std::fs::rename(entry.path(), to.join(entry.file_name())).map_err(fail)?;
        }
        let _ = std::fs::remove_dir(path);
    }
    // Through descriptors, never following a link: an agent's link inside can't turn this
    // into a chown of some other file.
    let take = |n: &acl::Node| {
        if (n.is_dir() || n.nlink() == 1)
            && (Some(n.uid()) == gone || accounts::by_uid(n.uid()).is_some_and(|a| accounts::is_agent(&a)))
        {
            let _ = n.chown(owner, you.gid);
        }
    };
    let top =
        acl::Node::open(&to).map_err(|e| format!("{} is in the Trash, but still the agent's: {e}", to.display()))?;
    take(&top);
    top.walk(&mut |e| {
        if let acl::Entry::Node(n) = e {
            take(n);
        }
    })
    .map_err(|e| format!("{} is in the Trash, but not all of it is yours yet: {e}", to.display()))?;
    Ok(to)
}

/// End every process of the account: as the account, signal everything it may signal (only its
/// own processes), politely and then not; wait for them to be gone.
fn stop_everything_of(a: &accounts::Account) {
    // On macOS an account's programs start services of its own under launchd (cfprefsd,
    // distnoted…), which launchd would start again when killed: end its launchd session first.
    if cfg!(target_os = "macos") {
        for domain in [format!("gui/{}", a.uid), format!("user/{}", a.uid)] {
            let _ = std::process::Command::new("/bin/launchctl")
                .args(["bootout", &domain])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    for (sig, settle) in [(libc::SIGHUP, 500), (libc::SIGKILL, 1500)] {
        // SAFETY: fork; the child only makes system calls and exits.
        unsafe {
            let pid = libc::fork();
            if pid == 0 {
                if libc::setgid(a.gid) == 0 && libc::setuid(a.uid) == 0 {
                    libc::kill(-1, sig);
                }
                libc::_exit(0);
            }
            if pid > 0 {
                let mut status = 0;
                libc::waitpid(pid, &mut status, 0);
            }
        }
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_millis(settle) {
            // Its tabs are the helper's children: ended ones stay (as zombies, which still
            // count as its processes) until reaped.
            reap_ended_tabs();
            if !runs_anything(a.uid) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

/// Whether any process runs as `uid`.
fn runs_anything(uid: libc::uid_t) -> bool {
    !accounts::processes_of(uid).is_empty()
}

/// Lock: the OS refuses every way in first, so nothing new starts, then every process it runs
/// is stopped. Unlock: only the first part, undone.
fn set_locked(name: &str, locked: bool, owner: libc::uid_t) -> Result<String, String> {
    let a = agent(name, owner)?;
    accounts::set_locked(name, locked)?;
    if !locked {
        return Ok(format!("\"{name}\" is unlocked: its tabs and programs may start again."));
    }
    if let Some(ps) = still_running(&a) {
        return Err(format!("\"{name}\" is locked, but some of its processes are still running:\n{ps}"));
    }
    Ok(format!("\"{name}\" is locked: nothing of it runs, and nothing can start as it until it's unlocked."))
}

/// Stop everything `a` runs; `ps` lines for what's still running after that, if anything.
fn still_running(a: &accounts::Account) -> Option<String> {
    stop_everything_of(a);
    let pids: Vec<String> = accounts::processes_of(a.uid).iter().map(|p| p.to_string()).collect();
    if pids.is_empty() {
        return None;
    }
    let ps = std::process::Command::new("ps")
        .args(["-o", "pid=,stat=,command=", "-p", &pids.join(",")])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    Some(if ps.is_empty() { format!("processes {}", pids.join(", ")) } else { ps })
}

fn remove_account(name: &str, trash_home: bool, owner: libc::uid_t) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    let a = agent(name, owner)?;
    // Its programs stop first: Linux won't delete an account that still runs any, and on
    // macOS a program left running could still change the home while it moves to the Trash.
    if let Some(ps) = still_running(&a) {
        return Err(format!("\"{name}\" wasn't removed: some of its processes are still running:\n{ps}"));
    }
    let home = PathBuf::from(&a.home);
    // Only the home ctx made for it, where every home is.
    let trash =
        trash_home && a.home == accounts::home_of(name) && lstat(&home).is_some_and(|m| m.is_dir() && m.uid() == a.uid);
    for s in accounts::spaces_of(name) {
        let _ = accounts::set_space_member(&s.name, name, false);
    }
    // The account goes first: macOS may keep an existing account's home in place.
    accounts::remove(name).map_err(|e| with_full_disk_access(e, "eDSPermissionError"))?;
    let msg = if !trash {
        String::new()
    } else {
        match to_trash(&home, name, owner, Some(a.uid)) {
            Ok(to) => format!(" Its home is in your Trash ({}).", to.display()),
            Err(e) => format!(" Its home stays at {} ({}).", home.display(), with_full_disk_access(e, "not permitted")),
        }
    };
    Ok(format!("Removed the agent \"{name}\".{msg}"))
}

fn share(path: &Path, entry: EntryFor, grant: Option<Grant>, owner: libc::uid_t) -> Result<String, String> {
    // Opened once, with no link anywhere in the path (root following a link could reach any
    // file); every change below goes through descriptors, never through the path again.
    let top = acl::Node::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("There's no {}.", path.display()),
        _ => format!("ctx won't share {}: {e}.", path.display()),
    })?;
    // The same accounts `agent` accepts: never root, you, or an administrator.
    let agents: Vec<u32> = accounts::agents()
        .iter()
        .filter(|a| a.uid != 0 && a.uid != owner && !accounts::is_admin(&a.name))
        .map(|a| a.uid)
        .collect();
    // Yours, or an agent's (you have full access to every agent's home): never anyone else's.
    let ours = |n: &acl::Node| n.uid() != 0 && (n.uid() == owner || agents.contains(&n.uid()));
    if !ours(&top) {
        return Err(format!("{} isn't yours or an agent's, so ctx won't share it.", path.display()));
    }
    let who = match entry {
        EntryFor::User(u) => acl::Who::User(u),
        EntryFor::Group(g) => acl::Who::Group(g),
    };
    let access = grant.map(|g| match g {
        Grant::Read => acl::Access::Read,
        Grant::Write => acl::Access::Write,
        Grant::ReadOnly => acl::Access::ReadOnly,
        Grant::Nothing => acl::Access::Nothing,
    });
    // Each change is made as the file's owner (acl::Node::set does that for root), so the OS
    // itself refuses anything that owner couldn't change.
    let one =
        |n: &acl::Node, inside: bool| ours(n) && (n.is_dir() || n.nlink() == 1) && n.set(who, access, inside).is_ok();
    let (mut changed, mut skipped) = (0, 0);
    if one(&top, false) {
        changed += 1;
    } else {
        skipped += 1;
    }
    // Folders that aren't yours or an agent's are left whole: root could open them, you couldn't.
    top.walk_where(&mut |e| match e {
        acl::Entry::Node(n) if one(n, true) => {
            changed += 1;
            true
        }
        _ => {
            skipped += 1;
            false
        }
    })
    .map_err(|e| format!("ctx stopped partway through {} ({changed} changed): {e}.", path.display()))?;
    Ok(format!("{changed} changed, {skipped} left alone (not yours or an agent's, links, or files with other links)."))
}

/// Ask the OS as the account: fork, become it, `access(2)`.
fn may_access(a: &accounts::Account, path: &str, write: bool) -> bool {
    let Ok(p) = CString::new(path) else { return false };
    let Ok(n) = CString::new(a.name.clone()) else { return false };
    // SAFETY: fork; the child only makes system calls and exits.
    unsafe {
        let pid = libc::fork();
        if pid == 0 {
            let ok = libc::initgroups(n.as_ptr(), a.gid as _) == 0
                && libc::setgid(a.gid) == 0
                && libc::setuid(a.uid) == 0
                && libc::access(p.as_ptr(), if write { libc::W_OK } else { libc::R_OK }) == 0;
            libc::_exit(if ok { 0 } else { 1 });
        }
        let mut status = 0;
        let waited = pid > 0
            && loop {
                if libc::waitpid(pid, &mut status, 0) >= 0 {
                    break true;
                }
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break false;
                }
            };
        waited && libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    }
}

/// Collect the exit status of tabs that have ended (so they don't stay as zombies).
fn reap_ended_tabs() {
    let mut status = 0;
    // SAFETY: a non-blocking wait for any child.
    while unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } > 0 {}
}

fn main() {
    let rules =
        match std::fs::read_to_string(config_path()).map_err(|e| e.to_string()).and_then(|t| HelperConfig::parse(&t)) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("ctx-helper: {}: {e}", config_path().display());
                std::process::exit(1);
            }
        };
    let Some(owner) = account(&rules.owner) else {
        eprintln!("ctx-helper: there's no account \"{}\"", rules.owner);
        std::process::exit(1);
    };
    let path = socket();
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ctx-helper: couldn't listen on {}: {e}", path.display());
            std::process::exit(1);
        }
    };
    // Anyone may connect; only the owner gets an answer other than no.
    let _ = std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o666));
    // SIGCHLD stays at its default: ignoring it would have the system reap tabs' processes, but
    // also take the exit status of every program the helper runs itself (dscl, useradd, setfacl),
    // which then fail with ECHILD. Requests are served one at a time, so tabs that have ended are
    // reaped before each one, while none of the helper's own programs are running.
    for stream in listener.incoming().flatten() {
        reap_ended_tabs();
        serve_one(stream, owner.uid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_agents_accounts_start() {
        let me = unsafe { libc::getuid() };
        let req = |agent: &str| SpawnRequest {
            agent: agent.into(),
            folder: "/tmp".into(),
            program: "/bin/sh".into(),
            argv: vec!["-sh".into()],
            env: vec![],
            limits: Default::default(),
        };
        // Not in ctx-agents: the test's own account, root, and no account at all.
        let mine = account_name(me).unwrap();
        assert!(check(&req(&mine), me).is_err());
        assert!(check(&req("root"), me).is_err());
        assert!(check(&req("no-such-account-here"), me).is_err());
    }
}
