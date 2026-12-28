//! The operating system as `ctx-fence` sees it: running programs (always an argument vector, never a
//! shell), the journal, and reading accounts, groups and files.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Exit codes (SPEC "Subcommands").
pub mod exit {
    pub const FAILED: i32 = 1;
    pub const USAGE: i32 = 2;
    pub const DRIFT: i32 = 3;
    pub const NOPERM: i32 = 77;
    pub const CONFIG: i32 = 78;
}

/// A failure with the exit code it maps to.
#[derive(Debug)]
pub struct Fail {
    pub code: i32,
    pub msg: String,
}

impl Fail {
    pub fn new(code: i32, msg: impl Into<String>) -> Fail {
        Fail { code, msg: msg.into() }
    }
    pub fn failed(msg: impl Into<String>) -> Fail {
        Fail::new(exit::FAILED, msg)
    }
    pub fn usage(msg: impl Into<String>) -> Fail {
        Fail::new(exit::USAGE, msg)
    }
    pub fn noperm(msg: impl Into<String>) -> Fail {
        Fail::new(exit::NOPERM, msg)
    }
    pub fn config(msg: impl Into<String>) -> Fail {
        Fail::new(exit::CONFIG, msg)
    }
}

impl From<String> for Fail {
    fn from(msg: String) -> Fail {
        Fail::failed(msg)
    }
}

pub type Res<T> = Result<T, Fail>;

/// Run `argv`, wait, and return its standard output; a failure carries its standard error.
pub fn run(argv: &[&str]) -> Result<String, String> {
    run_with_input(argv, None)
}

/// [`run`], writing `input` to its standard input (secrets go this way, never in argv).
pub fn run_with_input(argv: &[&str], input: Option<&[u8]>) -> Result<String, String> {
    let (prog, args) = argv.split_first().ok_or("nothing to run")?;
    let mut child = Command::new(prog)
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("couldn't run {prog}: {e}"))?;
    if let Some(bytes) = input {
        let mut stdin = child.stdin.take().expect("piped");
        // A program that exits early closes its end; its exit status tells what happened.
        let _ = stdin.write_all(bytes);
    }
    let out = child.wait_with_output().map_err(|e| format!("{prog}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!("{} failed ({}): {}", argv.join(" "), out.status, err.trim()))
    }
}

/// One line in the journal, as `ctx-fence` (SYSLOG_IDENTIFIER=ctx-fence). Never a secret value.
pub fn log(line: &str) {
    static OPEN: std::sync::Once = std::sync::Once::new();
    OPEN.call_once(|| {
        // SAFETY: a static identifier, kept for the process's life.
        unsafe { libc::openlog(c"ctx-fence".as_ptr(), libc::LOG_PID, libc::LOG_AUTHPRIV) };
    });
    let Ok(c) = CString::new(line.replace('\0', " ")) else { return };
    // SAFETY: a "%s" format with one C string.
    unsafe { libc::syslog(libc::LOG_INFO, c"%s".as_ptr(), c.as_ptr()) };
}

pub fn is_root() -> bool {
    // SAFETY: geteuid.
    unsafe { libc::geteuid() == 0 }
}

/// An account as the user database has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub gecos: String,
    pub home: PathBuf,
    pub shell: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub name: String,
    pub gid: u32,
    pub members: BTreeSet<String>,
}

/// What a path is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stat {
    pub uid: u32,
    pub gid: u32,
    /// Permission bits, including setuid, setgid and sticky.
    pub mode: u32,
    pub dir: bool,
    pub link: bool,
}

/// Reading the machine's current state. A trait so the plan can be tested without a machine.
pub trait Observe {
    fn user(&self, name: &str) -> Option<User>;
    fn user_by_uid(&self, uid: u32) -> Option<User>;
    fn group(&self, name: &str) -> Option<Group>;
    /// The group with this gid, if any.
    fn group_by_gid(&self, gid: u32) -> Option<Group> {
        self.group_names().into_iter().filter_map(|n| self.group(&n)).find(|g| g.gid == gid)
    }
    /// Every account in the user database.
    fn users(&self) -> Vec<User>;
    /// Supplementary groups `name` is a member of.
    fn groups_of(&self, name: &str) -> BTreeSet<String>;
    /// `lstat`.
    fn stat(&self, path: &Path) -> Option<Stat>;
    fn read(&self, path: &Path) -> Option<Vec<u8>>;
    /// Where a link points.
    fn read_link(&self, path: &Path) -> Option<PathBuf>;
    fn list(&self, dir: &Path) -> Vec<String>;
    /// Whether the account's expiry date has passed (`None`: can't tell).
    fn expired(&self, name: &str) -> Option<bool>;
    /// The access list entry for `who` on `path`, as read now.
    fn grant_of(&self, path: &Path, who: Who) -> Option<Access>;
    /// Whether `who` has a search-only entry on the folder `path` (passing through, no listing).
    fn passes(&self, path: &Path, who: Who) -> bool;
    /// Every group's name.
    fn group_names(&self) -> Vec<String>;
    /// Who may connect to the sockets made in the folder `path`.
    fn connectors(&self, path: &Path) -> Vec<Who>;
    /// Everyone the access list of `path` names (its default list too).
    fn named(&self, path: &Path) -> Vec<Who>;
    /// The mount point of the file system holding `path`.
    fn mount_of(&self, path: &Path) -> Option<PathBuf>;
    /// User block limits on a mount, uid to hard limit in KiB (0: none). `None`: quotas are off.
    fn quotas(&self, mount: &Path) -> Option<BTreeMap<u32, u64>>;
    /// Whether the accounts are macOS's directory (dscl) rather than Linux's files.
    fn mac(&self) -> bool {
        cfg!(target_os = "macos")
    }
}

pub use ctx_accounts::acl::{Access, Who};

/// The machine itself.
pub struct Machine;

fn cstr(s: &str) -> Option<CString> {
    CString::new(s).ok()
}

/// SAFETY: `pw` is a valid passwd entry from getpw*; fields are copied at once.
unsafe fn user_from(pw: *const libc::passwd) -> Option<User> {
    if pw.is_null() {
        return None;
    }
    let s = |p: *const libc::c_char| {
        if p.is_null() { String::new() } else { unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().into_owned() }
    };
    let pw = unsafe { &*pw };
    Some(User {
        name: s(pw.pw_name),
        uid: pw.pw_uid,
        gid: pw.pw_gid,
        gecos: s(pw.pw_gecos),
        home: PathBuf::from(s(pw.pw_dir)),
        shell: s(pw.pw_shell),
    })
}

/// SAFETY: `gr` is a valid group entry from getgr*; fields are copied at once.
unsafe fn group_from(gr: *const libc::group) -> Option<Group> {
    if gr.is_null() {
        return None;
    }
    let gr = unsafe { &*gr };
    let name = unsafe { std::ffi::CStr::from_ptr(gr.gr_name) }.to_string_lossy().into_owned();
    let mut members = BTreeSet::new();
    let mut p = gr.gr_mem;
    while !p.is_null() && !unsafe { *p }.is_null() {
        members.insert(unsafe { std::ffi::CStr::from_ptr(*p) }.to_string_lossy().into_owned());
        p = unsafe { p.add(1) };
    }
    Some(Group { name, gid: gr.gr_gid, members })
}

impl Observe for Machine {
    fn user(&self, name: &str) -> Option<User> {
        let c = cstr(name)?;
        // SAFETY: getpwnam with a valid name.
        unsafe { user_from(libc::getpwnam(c.as_ptr())) }
    }
    fn user_by_uid(&self, uid: u32) -> Option<User> {
        // SAFETY: getpwuid.
        unsafe { user_from(libc::getpwuid(uid)) }
    }
    // Through NSS only (getgrnam, getgrouplist, getpwent), never by parsing /etc files, so a
    // directory client later just works (SPEC "Growing past one machine", rule 2).
    fn group_by_gid(&self, gid: u32) -> Option<Group> {
        // SAFETY: getgrgid; copied at once.
        unsafe { group_from(libc::getgrgid(gid as _)) }
    }
    fn group(&self, name: &str) -> Option<Group> {
        let c = cstr(name)?;
        // SAFETY: getgrnam with a valid name; copied at once.
        unsafe { group_from(libc::getgrnam(c.as_ptr())) }
    }
    fn users(&self) -> Vec<User> {
        let mut out = Vec::new();
        // SAFETY: the getpwent iteration in a single-threaded process; entries copied at once.
        unsafe {
            libc::setpwent();
            loop {
                let pw = libc::getpwent();
                if pw.is_null() {
                    break;
                }
                if let Some(u) = user_from(pw) {
                    out.push(u);
                }
            }
            libc::endpwent();
        }
        out
    }
    fn groups_of(&self, name: &str) -> BTreeSet<String> {
        let Some(u) = self.user(name) else { return BTreeSet::new() };
        let Some(c) = cstr(name) else { return BTreeSet::new() };
        let mut n: libc::c_int = 64;
        loop {
            let mut gids = vec![0 as libc::gid_t; n as usize];
            let cap = n;
            // SAFETY: a buffer of `n` gids; n is updated to the count needed.
            let r = unsafe { libc::getgrouplist(c.as_ptr(), u.gid as _, gids.as_mut_ptr().cast(), &mut n) };
            if r >= 0 {
                gids.truncate(n as usize);
                return gids
                    .into_iter()
                    .filter(|g| *g != u.gid)
                    // SAFETY: getgrgid; copied at once.
                    .filter_map(|g| unsafe { group_from(libc::getgrgid(g as _)) }.map(|g| g.name))
                    .collect();
            }
            if n <= cap {
                n = cap * 2;
            }
        }
    }
    fn stat(&self, path: &Path) -> Option<Stat> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path).ok()?;
        Some(Stat { uid: m.uid(), gid: m.gid(), mode: m.mode() & 0o7777, dir: m.is_dir(), link: m.is_symlink() })
    }
    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        std::fs::read(path).ok()
    }
    fn read_link(&self, path: &Path) -> Option<PathBuf> {
        std::fs::read_link(path).ok()
    }
    fn list(&self, dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }
    fn expired(&self, name: &str) -> Option<bool> {
        ctx_accounts::accounts::is_locked(name)
    }
    fn grant_of(&self, path: &Path, who: Who) -> Option<Access> {
        ctx_accounts::acl::access_of(path, who).ok().flatten()
    }
    fn mount_of(&self, path: &Path) -> Option<PathBuf> {
        // macOS (APFS) has no per-account disk limits: nothing to read.
        if cfg!(target_os = "macos") {
            return None;
        }
        let out = run(&["findmnt", "-n", "-o", "TARGET", "--target", &path.display().to_string()]).ok()?;
        out.lines().next().map(|l| PathBuf::from(l.trim()))
    }
    fn quotas(&self, mount: &Path) -> Option<BTreeMap<u32, u64>> {
        // repquota fails when user quotas are off there; -v lists users with limits but no use.
        let out = run(&["repquota", "-u", "-O", "csv", "-v", "-n", &mount.display().to_string()]).ok()?;
        let mut header = out.lines().next()?.split(',');
        let hard = header.position(|h| h == "BlockHardLimit")?;
        Some(
            out.lines()
                .skip(1)
                .filter_map(|l| {
                    let f: Vec<&str> = l.split(',').collect();
                    Some((f.first()?.strip_prefix('#')?.parse().ok()?, f.get(hard)?.parse().ok()?))
                })
                .collect(),
        )
    }
    fn passes(&self, path: &Path, who: Who) -> bool {
        // Named on the access list, but with no grant there: search alone.
        ctx_accounts::acl::Node::resolve(path)
            .is_ok_and(|n| n.named().is_ok_and(|w| w.contains(&who)) && n.access_of(who).is_ok_and(|a| a.is_none()))
    }
    fn connectors(&self, path: &Path) -> Vec<Who> {
        ctx_accounts::acl::Node::resolve(path).and_then(|n| n.connectors()).unwrap_or_default()
    }
    fn named(&self, path: &Path) -> Vec<Who> {
        ctx_accounts::acl::Node::resolve(path).and_then(|n| n.named()).unwrap_or_default()
    }
    fn group_names(&self) -> Vec<String> {
        run(&["getent", "group"])
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split(':').next().map(String::from))
            .collect()
    }
}

/// A fake machine for tests: everything in maps.
#[cfg(any(test, feature = "fake"))]
#[derive(Default, Clone)]
pub struct Fake {
    pub users: BTreeMap<String, User>,
    pub groups: BTreeMap<String, Group>,
    pub files: BTreeMap<PathBuf, (Stat, Vec<u8>)>,
    pub expired: BTreeSet<String>,
    pub grants: Vec<(PathBuf, Who, Access)>,
    pub passes: Vec<(PathBuf, Who)>,
    pub connectors: Vec<(PathBuf, Who)>,
    /// Mount point per path prefix (longest wins); none: "/".
    pub mounts: Vec<PathBuf>,
    pub quotas: BTreeMap<PathBuf, BTreeMap<u32, u64>>,
    /// A Mac's accounts (default: Linux's, whatever the host).
    pub mac: bool,
}

#[cfg(any(test, feature = "fake"))]
impl Observe for Fake {
    fn mac(&self) -> bool {
        self.mac
    }
    fn user(&self, name: &str) -> Option<User> {
        self.users.get(name).cloned()
    }
    fn user_by_uid(&self, uid: u32) -> Option<User> {
        self.users.values().find(|u| u.uid == uid).cloned()
    }
    fn group(&self, name: &str) -> Option<Group> {
        self.groups.get(name).cloned()
    }
    fn users(&self) -> Vec<User> {
        self.users.values().cloned().collect()
    }
    fn groups_of(&self, name: &str) -> BTreeSet<String> {
        self.groups.values().filter(|g| g.members.contains(name)).map(|g| g.name.clone()).collect()
    }
    fn stat(&self, path: &Path) -> Option<Stat> {
        self.files.get(path).map(|f| f.0.clone())
    }
    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        self.files.get(path).map(|f| f.1.clone())
    }
    fn read_link(&self, path: &Path) -> Option<PathBuf> {
        self.files.get(path).filter(|f| f.0.link).map(|f| PathBuf::from(String::from_utf8_lossy(&f.1).into_owned()))
    }
    fn list(&self, dir: &Path) -> Vec<String> {
        self.files
            .keys()
            .filter(|p| p.parent() == Some(dir))
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect()
    }
    fn expired(&self, name: &str) -> Option<bool> {
        Some(self.expired.contains(name))
    }
    fn grant_of(&self, path: &Path, who: Who) -> Option<Access> {
        self.grants.iter().find(|g| g.0 == path && g.1 == who).map(|g| g.2)
    }
    fn mount_of(&self, path: &Path) -> Option<PathBuf> {
        Some(
            self.mounts
                .iter()
                .filter(|m| path.starts_with(m))
                .max_by_key(|m| m.as_os_str().len())
                .cloned()
                .unwrap_or("/".into()),
        )
    }
    fn quotas(&self, mount: &Path) -> Option<BTreeMap<u32, u64>> {
        self.quotas.get(mount).cloned()
    }
    fn passes(&self, path: &Path, who: Who) -> bool {
        self.passes.iter().any(|p| p.0 == path && p.1 == who)
    }
    fn group_names(&self) -> Vec<String> {
        self.groups.keys().cloned().collect()
    }
    fn connectors(&self, path: &Path) -> Vec<Who> {
        self.connectors.iter().filter(|g| g.0 == path).map(|g| g.1).collect()
    }
    fn named(&self, path: &Path) -> Vec<Who> {
        let mut v: Vec<Who> = self.grants.iter().filter(|g| g.0 == path).map(|g| g.1).collect();
        v.extend(self.passes.iter().filter(|g| g.0 == path).map(|g| g.1));
        v
    }
}

/// Run `f` in a child process that is the account `uid` (its own group, no others), so the OS
/// checks what it does as it would the account's own. Root only.
pub fn as_account(uid: u32, f: impl FnOnce() -> std::io::Result<()>) -> std::io::Result<()> {
    let gid = Machine.user_by_uid(uid).map(|u| u.gid).ok_or_else(|| std::io::Error::other("no such account"))?;
    // SAFETY: fork; the child only makes system calls and the file operations in `f`, then exits.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if pid == 0 {
        // SAFETY: drop root for good before `f`.
        let ok = unsafe {
            libc::setgroups(0, std::ptr::null()) == 0 && libc::setgid(gid as _) == 0 && libc::setuid(uid) == 0
        } && f().is_ok();
        // SAFETY: leave without running the parent's destructors.
        unsafe { libc::_exit(if ok { 0 } else { 1 }) };
    }
    let mut status = 0;
    // SAFETY: waits for our own child.
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return Err(std::io::Error::last_os_error());
        }
    }
    if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
        Ok(())
    } else {
        Err(std::io::Error::other("refused"))
    }
}

/// One machine-wide lock for sentences that change things: two makes can't take the same uid,
/// and an apply never runs beside a remove. `lock` doesn't wait for it: the kill switch is
/// never late. A machine's own tools take it too, and the hooks it runs don't (their
/// caller holds it).
pub fn exclusive() -> Res<std::fs::File> {
    use std::os::fd::AsRawFd;
    let _ = std::fs::create_dir_all(crate::config::RUN);
    let path = crate::config::run_path("ctx-fence.lock");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| Fail::failed(format!("{}: {e}", path.display())))?;
    // SAFETY: flock on a descriptor we hold; released when the file closes at exit.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(Fail::failed(format!("couldn't take {}", path.display())));
    }
    Ok(f)
}

/// Write `content` to `path` atomically: a temporary file beside it, then a rename. Root's
/// files in root's folders only.
/// Run `f` holding an exclusive flock on `path` (made if missing, 0600). Short critical
/// sections only: `lock` and `apply` use it so a lock never interleaves with apply reopening
/// the same account.
pub fn with_flock<T>(path: &Path, f: impl FnOnce() -> T) -> Result<T, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: flock on a descriptor we own; released when `file` closes.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!("{}: {}", path.display(), std::io::Error::last_os_error()));
    }
    let out = f();
    drop(file);
    Ok(out)
}

pub fn write_atomic(path: &Path, content: &[u8], mode: u32) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().ok_or("no folder")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // The pid keeps two writers (lock and apply) from using one temporary file.
    let tmp = dir.join(format!(
        ".{}.ctx-fence-new-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    f.write_all(content).and_then(|_| f.sync_all()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}
