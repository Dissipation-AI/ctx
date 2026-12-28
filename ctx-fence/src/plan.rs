//! What `apply` would change: the desired state compared with the machine, as a list of steps.
//! Pure (it only reads through [`Observe`]), so `--check` and `--dry-run` are the same code as
//! `apply`, and it is tested without a machine.

use crate::config::{
    Account, Desired, GrantAccess, Kind, Space, State, project_group, project_write_group, space_group,
    space_write_group,
};
use crate::sys::{Access, Observe, Who};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

pub const AGENTS_GROUP: &str = "ctx-agents";
pub const HUMANS_GROUP: &str = "ctx-humans";
pub const SLICES: &str = "/etc/systemd/system";
/// Held around "lock marker + close" (lock) and "no marker + reopen" (apply).
pub fn opening() -> PathBuf {
    crate::config::run_path("opening.lock")
}
/// Where ctx keeps an account's tabs and recordings, inside its home (ctx-protocol's `Paths`).
pub const CTX_DATA: &str = "Library/Application Support/ctx";
/// The folders in it that a server makes its sockets for other accounts in (ctx-protocol's
/// `Paths::drive_socket` and `view_socket`).
pub const DRIVE: &str = "drive";
pub const VIEW: &str = "view";

pub fn slice_path(uid: u32) -> PathBuf {
    Path::new(SLICES).join(format!("user-{uid}.slice.d/95-ctx-fence.conf"))
}
/// The lock marker: local state, not in the record's history.
pub fn lock_path(name: &str) -> PathBuf {
    Path::new(crate::config::ETC).join("lock.d").join(name)
}

/// One change, or one thing to report.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Run a program (argument vector).
    Run { why: String, argv: Vec<String> },
    /// Make a space's or project's folder if missing, set its owner, group and mode, and its
    /// groups' access list entries (`deep`: on everything inside too). Groups are looked up
    /// when it runs (they may be made by an earlier step).
    Folder(Folder),
    /// Make a folder owned by `uid`:`gid` with `mode`; `skel`: filled from /etc/skel.
    Mkdir { path: PathBuf, uid: u32, gid: u32, mode: u32, skel: bool },
    /// Set an existing folder's owner and mode (never through a link).
    Fix { path: PathBuf, uid: u32, gid: u32, mode: u32 },
    /// Set (or with `None` remove) `who`'s access to `path` and what's inside, as the owner.
    Grant { path: PathBuf, who: Who, access: Option<Access> },
    /// Root's file with this content (checked first if it's sudoers), or removed.
    File { path: PathBuf, content: Option<String>, mode: u32 },
    /// Let `who` read `owner`'s ctx tabs and recordings: the folder (made as `owner` if
    /// missing), with passing through the folders above it in the home.
    Observe { owner: u32, home: PathBuf, who: Who },
    /// Exactly who may connect to `owner`'s ctx server: `drive` for everything, `view` for
    /// looking. Entries on the two folders its sockets are made in (made as `owner` if missing),
    /// with passing through the folders above.
    Connect { owner: u32, home: PathBuf, drive: Vec<Who>, view: Vec<Who> },
    /// Something `apply` won't fix; the run fails.
    Problem(String),
    /// Something not in the desired state; reported, never removed.
    Drift(String),
}

impl Step {
    /// Whether it changes the machine.
    pub fn changes(&self) -> bool {
        !matches!(self, Step::Problem(_) | Step::Drift(_))
    }
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Step::Run { why, argv } => {
                let shown: Vec<String> = argv
                    .iter()
                    .map(|a| if a.is_empty() || a.contains(' ') { format!("\"{a}\"") } else { a.clone() })
                    .collect();
                write!(f, "{why}: {}", shown.join(" "))
            }
            Step::Folder(x) => {
                let list: Vec<String> = x
                    .entries
                    .iter()
                    .map(|(g, r)| format!("{g} {r:?}"))
                    .chain(x.remove.iter().map(|g| format!("{g} none")))
                    .collect();
                write!(
                    f,
                    "set the folder {} to {}:{}, {:04o}{}",
                    x.path.display(),
                    x.uid,
                    x.group,
                    x.mode,
                    if list.is_empty() { String::new() } else { format!(" ({})", list.join(", ")) }
                )
            }
            Step::Mkdir { path, uid, gid, mode, skel } => {
                write!(
                    f,
                    "make {} ({uid}:{gid}, {mode:04o}{})",
                    path.display(),
                    if *skel { ", from /etc/skel" } else { "" }
                )
            }
            Step::Fix { path, uid, gid, mode } => write!(f, "set {} to {uid}:{gid}, {mode:04o}", path.display()),
            Step::Grant { path, who, access } => match access {
                Some(a) => write!(f, "give {who:?} {a:?} on {}", path.display()),
                None => write!(f, "take {who:?} off {}", path.display()),
            },
            Step::File { path, content, .. } => match content {
                Some(_) => write!(f, "write {}", path.display()),
                None => write!(f, "remove {}", path.display()),
            },
            Step::Observe { home, who, .. } => write!(f, "let {who:?} read {}", home.join(CTX_DATA).display()),
            Step::Connect { home, drive, view, .. } => {
                write!(f, "let {drive:?} drive and {view:?} view the ctx server of {}", home.display())
            }
            Step::Problem(m) => write!(f, "problem: {m}"),
            Step::Drift(m) => write!(f, "drift: {m}"),
        }
    }
}

/// A group's reach in a space's folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// Search only: on the way to a project, nothing listed.
    Pass,
    Read,
    Write,
}

impl Reach {
    /// The permission bits the entry has on a folder.
    fn bits(self) -> u32 {
        match self {
            Reach::Pass => 1,
            Reach::Read => 5,
            Reach::Write => 7,
        }
    }
}

/// One folder of a space, as it should be.
#[derive(Debug, Clone, PartialEq)]
pub struct Folder {
    pub path: PathBuf,
    pub uid: u32,
    pub group: String,
    pub mode: u32,
    pub entries: Vec<(String, Reach)>,
    /// Accounts (uids) that may pass through, nothing listed: the repo owner on its way to
    /// `…/repo`, without being in any of the space's groups.
    pub pass_users: Vec<u32>,
    /// The space's other groups: no entry for them here, nor inside when `deep`. Anyone else
    /// named on the folder itself is taken off it too.
    pub remove: Vec<String>,
    pub deep: bool,
}

/// Every folder of every space, in the order they must be made (SPEC "Spaces and projects").
pub fn space_folders(d: &Desired, os: &dyn Observe) -> Vec<Folder> {
    let root = Folder {
        path: d.machine.spaces_root.clone(),
        uid: 0,
        // gid 0's name: macOS calls it wheel.
        group: if os.mac() { "wheel" } else { "root" }.into(),
        mode: 0o711,
        entries: Vec::new(),
        pass_users: Vec::new(),
        remove: Vec::new(),
        deep: false,
    };
    let merger = os.user(&d.machine.repo_owner).map(|u| u.uid).unwrap_or(0);
    let mut out = vec![root];
    for s in d.spaces.values() {
        out.extend(folders_of(d, s, merger));
    }
    // An account granted a path inside a space passes through the space's folders above it, as
    // the repo owner does on its way to `repo`; without that its grant couldn't be reached (the
    // folders are closed to everyone outside the space's groups).
    for a in d.accounts.values() {
        for g in &a.grants {
            for f in out.iter_mut() {
                let open = f.mode & 0o001 != 0;
                if !open && g.path != f.path && g.path.starts_with(&f.path) && !f.pass_users.contains(&a.uid) {
                    f.pass_users.push(a.uid);
                }
            }
        }
    }
    out
}

fn folders_of(d: &Desired, s: &Space, merger: u32) -> Vec<Folder> {
    let n = s.name.as_str();
    let (sg, sw) = (space_group(n), space_write_group(n));
    let mut all = vec![sg.clone(), sw.clone()];
    for p in s.projects.keys() {
        all.push(project_group(n, p));
        all.push(project_write_group(n, p));
    }
    // Everything of this space that isn't the owner or an entry gets no entry.
    let make = |path: PathBuf, uid: u32, group: String, mode: u32, entries: Vec<(String, Reach)>, deep: bool| {
        let remove = all.iter().filter(|g| **g != group && !entries.iter().any(|(e, _)| e == *g)).cloned().collect();
        Folder { path, uid, group, mode, entries, pass_users: Vec::new(), remove, deep }
    };
    let dir = d.machine.spaces_root.join(n);
    // The repo owner (merger) passes through the space's and each project's folder to `repo`.
    let passing = |mut f: Folder| {
        if merger != 0 && !s.projects.is_empty() {
            f.pass_users.push(merger);
        }
        f
    };
    let mut out = vec![
        passing(make(
            dir.clone(),
            0,
            sg.clone(),
            0o750,
            s.projects.keys().map(|p| (project_group(n, p), Reach::Pass)).collect(),
            false,
        )),
        make(dir.join("shared"), 0, sg.clone(), 0o2750, vec![(sw.clone(), Reach::Write)], true),
    ];
    for (p, proj) in &s.projects {
        let (pg, pw) = (project_group(n, p), project_write_group(n, p));
        let pdir = dir.join(p);
        let open = !proj.scoped;
        let space_reads: Vec<(String, Reach)> = if open { vec![(sg.clone(), Reach::Read)] } else { Vec::new() };
        out.push(passing(make(pdir.clone(), 0, pg.clone(), 0o750, space_reads.clone(), false)));
        let mut shared = vec![(pw.clone(), Reach::Write)];
        if open {
            shared.push((sg.clone(), Reach::Read));
            shared.push((sw.clone(), Reach::Write));
        }
        out.push(make(pdir.join("shared"), 0, pg.clone(), 0o2750, shared, true));
        out.push(make(pdir.join("repo"), merger, pg.clone(), 0o2750, space_reads, true));
    }
    out
}

/// The system's git config, where `safe.directory` names repositories owned by someone else
/// that git may read.
pub const SYSTEM_GITCONFIG: &str = "/etc/gitconfig";

/// The `safe.directory` values in a git config file.
fn safe_directories(text: &str) -> Vec<String> {
    let mut in_safe = false;
    let mut out = Vec::new();
    for l in text.lines().map(str::trim) {
        if l.starts_with('[') {
            in_safe = l.trim_start_matches('[').trim_end_matches(']').trim().eq_ignore_ascii_case("safe");
        } else if in_safe
            && let Some((k, v)) = l.split_once('=')
            && k.trim().eq_ignore_ascii_case("directory")
        {
            out.push(v.trim().trim_matches('"').to_string());
        }
    }
    out
}

/// Whether `f` is on the machine as it should be.
fn folder_holds(os: &dyn Observe, f: &Folder) -> Result<bool, String> {
    let Some(st) = os.stat(&f.path) else { return Ok(false) };
    if st.link || !st.dir {
        return Err(format!("{} isn't a folder", f.path.display()));
    }
    let gid = |g: &str| os.group(g).map(|g| g.gid);
    let Some(own) = gid(&f.group) else { return Ok(false) };
    if st.uid != f.uid || st.gid != own || st.mode & 0o7707 != f.mode & 0o7707 {
        return Ok(false);
    }
    // With entries, the group bits show the mask (the union of the group class).
    let want_group = f.entries.iter().fold((f.mode >> 3) & 7, |m, (_, r)| m | r.bits())
        | if f.pass_users.is_empty() { 0 } else { Reach::Pass.bits() };
    let group_bits = (st.mode >> 3) & 7;
    if if f.entries.is_empty() { group_bits != want_group } else { group_bits & want_group != want_group } {
        return Ok(false);
    }
    for (g, r) in &f.entries {
        let Some(id) = gid(g) else { return Ok(false) };
        let who = Who::Group(id);
        let ok = match r {
            Reach::Pass => os.passes(&f.path, who),
            Reach::Read => os.grant_of(&f.path, who) == Some(Access::Read),
            Reach::Write => os.grant_of(&f.path, who) == Some(Access::Write),
        };
        if !ok {
            return Ok(false);
        }
    }
    // A space's folders' lists are ctx-fence's alone: anyone else named there (an old group, a
    // hand-made entry) could write where only root or merger should.
    for u in &f.pass_users {
        if !os.passes(&f.path, Who::User(*u)) {
            return Ok(false);
        }
    }
    let mut wanted: Vec<Who> = f.entries.iter().filter_map(|(g, _)| gid(g)).map(Who::Group).collect();
    wanted.extend(f.pass_users.iter().map(|u| Who::User(*u)));
    if os.named(&f.path).iter().any(|w| !wanted.contains(w)) {
        return Ok(false);
    }
    Ok(true)
}

fn run(why: impl Into<String>, argv: &[&str]) -> Step {
    Step::Run { why: why.into(), argv: argv.iter().map(|s| s.to_string()).collect() }
}

/// `name`'s subordinate id ranges in `file` (`/etc/subuid` or `/etc/subgid`), as `first-last`.
fn subordinate(os: &dyn Observe, file: &str, name: &str) -> Vec<String> {
    let text = os.read(Path::new(file)).unwrap_or_default();
    String::from_utf8_lossy(&text)
        .lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            let (who, start, count) = (f.next()?, f.next()?.parse::<u64>().ok()?, f.next()?.parse::<u64>().ok()?);
            (who == name && count > 0).then(|| format!("{start}-{}", start + count - 1))
        })
        .collect()
}

/// The slice drop-in for `a` (limits with machine.toml's defaults for agents), or none.
pub fn slice_content(a: &Account, d: &Desired) -> Option<String> {
    let l = if a.kind == Kind::Agent { a.limits.or(&d.machine.defaults.limits) } else { a.limits.clone() };
    let mut lines = Vec::new();
    if let Some(m) = &l.memory {
        lines.push(format!("MemoryMax={m}"));
    }
    if let Some(m) = &l.memory_high {
        lines.push(format!("MemoryHigh={m}"));
    }
    // The swap (zram) is the machine's: without this one agent's hog fills all of it before
    // anything is killed (seen: 2.9 of 2.9 GiB). With it, a hog that reaches MemoryMax plus this
    // is killed by the kernel in its own cgroup.
    if let Some(s) = &l.swap {
        lines.push(format!("MemorySwapMax={s}"));
    }
    if let Some(w) = l.cpu_weight {
        lines.push(format!("CPUWeight={w}"));
    }
    if let Some(t) = l.tasks {
        lines.push(format!("TasksMax={t}"));
    }
    // systemd-oomd kills the agent's cgroup under the most pressure once pressure stays high
    // (thrashing below MemoryMax, or a process throttled at MemoryHigh while it can still reclaim:
    // once its swap is full oomd sees no reclaim and doesn't act, SPEC "OS settings").
    if a.kind == Kind::Agent && (l.memory.is_some() || l.memory_high.is_some()) {
        lines.push("ManagedOOMMemoryPressure=kill".into());
        lines.push("ManagedOOMMemoryPressureLimit=50%".into());
    }
    if lines.is_empty() {
        return None;
    }
    // systemd-oomd watches only slices that are loaded, and isn't told again when an unloaded
    // one comes back at the next login (seen with systemd 255): an agent's slice stays loaded.
    let unit = if a.kind == Kind::Agent { "[Unit]\nStopWhenUnneeded=no\n\n" } else { "" };
    Some(format!(
        "# Made by ctx-fence apply from {}/agents.d/{}.toml; edits are overwritten.\n{unit}[Slice]\n{}\n",
        crate::config::ETC,
        a.name,
        lines.join("\n")
    ))
}

fn access_of(g: GrantAccess) -> Access {
    match g {
        GrantAccess::Read => Access::Read,
        GrantAccess::Write => Access::Write,
    }
}

/// The supplementary groups `a` should have. Its namespaces give it every space and project in
/// them, to write.
pub fn wanted_groups(a: &Account, spaces: &BTreeMap<String, Space>) -> BTreeSet<String> {
    let mut g: BTreeSet<String> = a.groups.iter().cloned().collect();
    if a.state == State::Active {
        for s in spaces.values() {
            if let Some(acc) = a.space_access(&s.name) {
                g.insert(space_group(&s.name));
                if acc == GrantAccess::Write {
                    g.insert(space_write_group(&s.name));
                }
            }
            for p in s.projects.keys() {
                let acc = if a.manages_name(&s.name) {
                    Some(GrantAccess::Write)
                } else {
                    a.projects.get(&format!("{}/{p}", s.name)).copied()
                };
                if let Some(acc) = acc {
                    g.insert(project_group(&s.name, p));
                    if acc == GrantAccess::Write {
                        g.insert(project_write_group(&s.name, p));
                    }
                }
            }
        }
    }
    match a.kind {
        Kind::Agent => {
            g.insert(AGENTS_GROUP.into());
        }
        Kind::Human => {
            g.insert(HUMANS_GROUP.into());
        }
        Kind::Service => {}
    }
    g
}

/// Whether the space `space` is in the namespace `ns`.
pub fn in_namespace(name: &str, ns: &str) -> bool {
    name == ns || name.strip_prefix(ns).is_some_and(|r| r.starts_with('-'))
}

/// The plan. `only`: just these accounts (and the shared things they need). `previous`: the
/// grants each account had at the last applied commit, so removed ones are taken off.
pub fn plan(
    d: &Desired,
    os: &dyn Observe,
    only: Option<&[String]>,
    previous: &dyn Fn(&str) -> Vec<(PathBuf, GrantAccess)>,
) -> Vec<Step> {
    let mut steps = Vec::new();
    let mac = os.mac();
    let wanted = |n: &str| only.is_none_or(|o| o.iter().any(|x| x == n));
    let accounts: Vec<&Account> = d.accounts.values().filter(|a| wanted(&a.name)).collect();
    // Read once: repquota per account would make a no-op apply of 100 accounts 5x slower.
    let mut quotas: Vec<(PathBuf, Option<BTreeMap<u32, u64>>)> = Vec::new();
    for p in std::iter::once(&d.machine.home_root).chain(d.machine.scratch_root.as_ref()) {
        if let Some(m) = os.mount_of(p).filter(|m| !quotas.iter().any(|(q, _)| q == m)) {
            let q = os.quotas(&m);
            quotas.push((m, q));
        }
    }

    // The scratch root (root's, 0711: each account's folder in it is its own). Not on a file
    // system that fstab names but that isn't mounted: made there, the folder would be on the
    // disk below and hidden once the right one is mounted.
    let scratch_root_made = if let Some(scratch_root) = &d.machine.scratch_root {
        os.stat(scratch_root).is_none()
            && match unmounted_mount_over(os, scratch_root) {
                Some(m) => {
                    steps.push(Step::Problem(format!(
                        "scratch_root {} is on {}, which fstab names but isn't mounted",
                        scratch_root.display(),
                        m.display()
                    )));
                    false
                }
                None if scratch_root.parent().is_some_and(|p| os.stat(p).is_some_and(|st| st.dir && !st.link)) => {
                    steps.push(Step::Mkdir {
                        path: scratch_root.to_path_buf(),
                        uid: 0,
                        gid: 0,
                        mode: 0o711,
                        skel: false,
                    });
                    true
                }
                None => false,
            }
    } else {
        false
    };

    // Shared groups first: ctx-agents, ctx-humans, and every space's and project's.
    let mut shared: BTreeSet<String> = BTreeSet::new();
    for a in accounts.iter().filter(|a| a.state == State::Active) {
        shared.extend(wanted_groups(a, &d.spaces).into_iter().filter(|g| g == AGENTS_GROUP || g == HUMANS_GROUP));
    }
    for s in d.spaces.values() {
        shared.insert(space_group(&s.name));
        shared.insert(space_write_group(&s.name));
        for p in s.projects.keys() {
            shared.insert(project_group(&s.name, p));
            shared.insert(project_write_group(&s.name, p));
        }
    }
    for g in &shared {
        if os.group(g).is_none() {
            steps.push(if os.mac() {
                run(format!("make the group {g}"), &["dseditgroup", "-o", "create", "-r", g, g])
            } else {
                run(format!("make the group {g}"), &["groupadd", "--system", g])
            });
        }
    }
    for a in accounts.iter().filter(|a| a.state == State::Active) {
        for g in &a.groups {
            if os.group(g).is_none() {
                steps.push(Step::Problem(format!(
                    "{}: the group {g} doesn't exist (apply makes only spaces' and projects' groups)",
                    a.name
                )));
            }
        }
    }
    // Spaces' folders: all of them on every run (a handful, and an account's apply may need any).
    for f in space_folders(d, os) {
        match folder_holds(os, &f) {
            Ok(true) => {}
            Ok(false) => steps.push(Step::Folder(f)),
            Err(e) => steps.push(Step::Problem(e)),
        }
    }

    // Git reads a repository someone else owns only if the system config names it: each
    // project's shared copy (merger's) by its exact path, never a pattern, so a repository
    // planted in a writable `shared/` folder is never trusted (its hooks would run as the reader).
    if !os.mac() {
        let have =
            safe_directories(&String::from_utf8_lossy(&os.read(Path::new(SYSTEM_GITCONFIG)).unwrap_or_default()));
        let want: Vec<String> = d
            .spaces
            .values()
            .flat_map(|s| s.projects.keys().map(move |p| d.machine.spaces_root.join(&s.name).join(p).join("repo")))
            .map(|p| p.display().to_string())
            .collect();
        for w in want.iter().filter(|w| !have.contains(w)) {
            steps.push(run(format!("let git read {w}"), &["git", "config", "--system", "--add", "safe.directory", w]));
        }
        let ours = |h: &str| Path::new(h).starts_with(&d.machine.spaces_root) && h.ends_with("/repo");
        for h in have.iter().filter(|h| ours(h) && !want.contains(h)) {
            steps.push(run(
                format!("stop git reading {h}"),
                &["git", "config", "--system", "--fixed-value", "--unset-all", "safe.directory", h],
            ));
        }
    }

    // On a Mac only the groups ctx-fence keeps are touched: macOS puts every account in
    // groups of its own (everyone, localaccounts…).
    let mut managed: BTreeSet<String> = shared.clone();
    managed.extend([AGENTS_GROUP.to_string(), HUMANS_GROUP.to_string()]);
    managed.extend(d.machine.delegable_groups.iter().cloned());
    managed.extend(d.accounts.values().flat_map(|a| a.groups.iter().cloned()));
    let shared = Shared { quotas, scratch_root_made, managed };
    for a in &accounts {
        account_steps(d, os, a, previous, &shared, &mut steps);
    }
    // macOS's directory answers from a cache: later lookups (and the hooks) see the change only
    // once it's flushed.
    if mac && steps.iter().any(|s| matches!(s, Step::Run { argv, .. } if argv[0] == "dscl" || argv[0] == "dseditgroup"))
    {
        steps.push(run("flush macOS's directory cache", &["dscacheutil", "-flushcache"]));
    }
    observers(d, os, only, &mut steps);
    if only.is_none() {
        drift(d, os, &mut steps);
    }
    steps
}

/// The mount point fstab gives for `path` (the longest that holds it, not `/`), if nothing is
/// mounted there now.
fn unmounted_mount_over(os: &dyn Observe, path: &Path) -> Option<PathBuf> {
    let fstab = String::from_utf8(os.read(Path::new("/etc/fstab"))?).ok()?;
    let point = fstab
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_whitespace().nth(1))
        .map(|m| PathBuf::from(m.replace("\\040", " ")))
        .filter(|m| m != Path::new("/") && path.starts_with(m))
        .max_by_key(|m| m.as_os_str().len())?;
    (os.mount_of(&point).as_deref() != Some(point.as_path())).then_some(point)
}

/// What every account's steps share, read once per plan.
struct Shared {
    quotas: Vec<(PathBuf, Option<BTreeMap<u32, u64>>)>,
    scratch_root_made: bool,
    /// The groups ctx-fence keeps (on a Mac it touches no others).
    managed: BTreeSet<String>,
}

fn account_steps(
    d: &Desired,
    os: &dyn Observe,
    a: &Account,
    previous: &dyn Fn(&str) -> Vec<(PathBuf, GrantAccess)>,
    shared: &Shared,
    steps: &mut Vec<Step>,
) {
    let Shared { quotas, scratch_root_made, managed } = shared;
    let scratch_root_made = *scratch_root_made;
    let mac = os.mac();
    let name = a.name.as_str();
    let uid = a.uid.to_string();
    let user = os.user(name);
    if a.state == State::Fired {
        if user.is_some() {
            steps.push(Step::Problem(format!(
                "{name} is fired in its file but its account exists: run `ctx-fence remove agent {name}`"
            )));
        }
        return;
    }
    let locked = os.stat(&lock_path(name)).is_some();
    let managed_home = a.kind != Kind::Human;
    // A person's existing account keeps the home its passwd entry names.
    let home = match &user {
        Some(u) if !managed_home => u.home.clone(),
        _ => d.machine.home_root.join(name),
    };

    // 1. Group, user, name, groups, expiry. A person's existing account keeps its own primary
    // group (installers often number it apart from the uid).
    let own_group = if a.kind == Kind::Human && user.is_some() { None } else { Some(os.group(name)) };
    match own_group {
        None => {}
        Some(None) if let Some(other) = os.group_by_gid(a.uid) => {
            steps.push(Step::Problem(format!(
                "{name}'s own group needs gid {} (its uid), which the group {} has",
                a.uid, other.name
            )));
            return;
        }
        Some(None) if mac => steps
            .push(run(format!("make {name}'s group"), &["dseditgroup", "-o", "create", "-i", &uid, "-r", name, name])),
        Some(None) => steps.push(run(format!("make {name}'s group"), &["groupadd", "-g", &uid, name])),
        Some(Some(g)) if g.gid != a.uid => {
            steps.push(Step::Problem(format!("the group {name} has gid {} but {name}.toml says {}", g.gid, a.uid)));
            return;
        }
        _ => {}
    }
    match &user {
        None => {
            if let Some(other) = os.user_by_uid(a.uid) {
                steps.push(Step::Problem(format!("uid {} belongs to {} already", a.uid, other.name)));
                return;
            }
            let home_s = home.display().to_string();
            if mac {
                // dscl makes the record with its first attribute; hidden from the login window,
                // and no password (nobody logs in as an agent with one).
                let rec = format!("/Users/{name}");
                let full = if a.full_name.is_empty() { name } else { a.full_name.as_str() };
                let mut attrs: Vec<(&str, &str)> = vec![
                    ("UniqueID", &uid),
                    ("PrimaryGroupID", &uid),
                    ("NFSHomeDirectory", &home_s),
                    ("UserShell", "/bin/zsh"),
                    ("RealName", full),
                ];
                if a.kind != Kind::Human {
                    attrs.extend([("IsHidden", "1"), ("Password", "*")]);
                }
                for (i, (k, v)) in attrs.into_iter().enumerate() {
                    let why = if i == 0 { format!("make the account {name}") } else { format!("set {name}'s {k}") };
                    steps.push(run(why, &["dscl", ".", "-create", &rec, k, v]));
                }
            } else {
                let mut argv = vec!["useradd", "-u", &uid, "-g", &uid, "-M", "-d", &home_s, "-s", "/bin/bash"];
                // No subordinate ids for agents: they'd let an account map other uids (rootless
                // containers), and on a busy machine useradd fails when the ranges run out.
                if a.kind != Kind::Human {
                    argv.extend(["-K", "SUB_UID_COUNT=0", "-K", "SUB_GID_COUNT=0"]);
                }
                argv.extend(["-c", &a.full_name, name]);
                steps.push(run(format!("make the account {name}"), &argv));
            }
        }
        Some(u) if u.uid != a.uid => {
            steps.push(Step::Problem(format!("{name} has uid {} but {name}.toml says {}", u.uid, a.uid)));
            return;
        }
        Some(u) => {
            let rec = format!("/Users/{name}");
            if mac && a.kind != Kind::Human {
                // Agents ctx made before ctx-fence have staff (20) or ctx-agents as their group.
                if u.gid != a.uid {
                    steps.push(run(
                        format!("give {name} its own group"),
                        &["dscl", ".", "-create", &rec, "PrimaryGroupID", &uid],
                    ));
                }
                if u.home != home {
                    let h = home.display().to_string();
                    steps.push(run(
                        format!("set {name}'s home"),
                        &["dscl", ".", "-create", &rec, "NFSHomeDirectory", &h],
                    ));
                }
            }
            if a.kind == Kind::Agent && !mac {
                for (file, flag) in [("/etc/subuid", "--del-subuids"), ("/etc/subgid", "--del-subgids")] {
                    for range in subordinate(os, file, name) {
                        steps.push(run(
                            format!("take {name}'s subordinate ids {range} away"),
                            &["usermod", flag, &range, name],
                        ));
                    }
                }
            }
            // An empty full_name in a person's file leaves the name they have.
            let keep = a.kind == Kind::Human && a.full_name.is_empty();
            if !keep && u.gecos.split(',').next().unwrap_or("") != a.full_name {
                steps.push(if mac {
                    run(format!("set {name}'s full name"), &["dscl", ".", "-create", &rec, "RealName", &a.full_name])
                } else {
                    run(format!("set {name}'s full name"), &["usermod", "-c", &a.full_name, name])
                });
            }
        }
    }
    let want = wanted_groups(a, &d.spaces);
    let have = if user.is_some() { os.groups_of(name) } else { BTreeSet::new() };
    if mac {
        for g in want.difference(&have) {
            steps.push(run(format!("add {name} to {g}"), &["dseditgroup", "-o", "edit", "-a", name, "-t", "user", g]));
        }
        if a.kind != Kind::Human {
            for g in have.iter().filter(|g| managed.contains(*g) && !want.contains(*g)) {
                steps.push(run(
                    format!("take {name} out of {g}"),
                    &["dseditgroup", "-o", "edit", "-d", name, "-t", "user", g],
                ));
            }
        }
    } else if a.kind == Kind::Human {
        // A person's other groups (sudo, adm…) predate ctx-fence: only add.
        let missing: Vec<String> = want.difference(&have).cloned().collect();
        if !missing.is_empty() {
            steps.push(run(format!("add {name} to groups"), &["usermod", "-a", "-G", &missing.join(","), name]));
        }
    } else if want != have {
        steps.push(run(
            format!("set {name}'s groups"),
            &["usermod", "-G", &want.iter().cloned().collect::<Vec<_>>().join(","), name],
        ));
    }
    let expired = if user.is_some() { os.expired(name) } else { Some(false) };
    let disable = format!("/Users/{name}");
    match (locked, expired) {
        // macOS: the account disabled, as `pwpolicy -disableuser` does it.
        (true, Some(false)) if mac => steps.push(run(
            format!("{name} is locked: disable it"),
            &["dscl", ".", "-append", &disable, "AuthenticationAuthority", ";DisabledUser;"],
        )),
        (false, Some(true)) if mac => steps.push(run(
            format!("enable {name} again"),
            &["dscl", ".", "-delete", &disable, "AuthenticationAuthority", ";DisabledUser;"],
        )),
        (true, Some(false)) => {
            steps.push(run(format!("{name} is locked: expire it"), &["usermod", "--expiredate", "1", name]))
        }
        (false, Some(true)) => {
            steps.push(run(format!("clear {name}'s expiry"), &["usermod", "--expiredate", "", name]))
        }
        (_, None) => steps.push(Step::Problem(format!("couldn't read {name}'s expiry (run as root)"))),
        _ => {}
    }

    // 2. Home and scratch.
    match os.stat(&home) {
        None => steps.push(Step::Mkdir { path: home.clone(), uid: a.uid, gid: a.uid, mode: 0o700, skel: true }),
        Some(st) if st.link || !st.dir => steps.push(Step::Problem(format!("{} isn't a folder", home.display()))),
        // On Linux an entry that lets an account pass (its observer's, say) shows as 0710: the
        // group bits are then the list's mask, and a chmod would take the entry away again.
        Some(st)
            if managed_home && (st.uid != a.uid || st.gid != a.uid || !matches!(st.mode & 0o7777, 0o700 | 0o710)) =>
        {
            steps.push(Step::Fix { path: home.clone(), uid: a.uid, gid: a.uid, mode: 0o700 })
        }
        _ => {}
    }
    // On a Mac you may read and clean up whatever your agents write. (Not on CTXOS: a program of
    // yours working in a home someone else writes can be led astray by links planted there.)
    if mac
        && managed_home
        && a.kind != Kind::Human
        && let Some(owner) = os.user(&d.machine.owner).map(|u| Who::User(u.uid))
        && os.grant_of(&home, owner) != Some(Access::Write)
    {
        steps.push(Step::Grant { path: home.clone(), who: owner, access: Some(Access::Write) });
    }
    if managed_home && let Some(root) = &d.machine.scratch_root {
        let scratch = root.join(name);
        match os.stat(root) {
            None if scratch_root_made => {
                steps.push(Step::Mkdir { path: scratch, uid: a.uid, gid: a.uid, mode: 0o700, skel: false })
            }
            Some(st) if st.dir && !st.link => match os.stat(&scratch) {
                None => steps.push(Step::Mkdir { path: scratch, uid: a.uid, gid: a.uid, mode: 0o700, skel: false }),
                Some(st) if st.link || !st.dir => {
                    steps.push(Step::Problem(format!("{} isn't a folder", scratch.display())))
                }
                Some(st) if st.uid != a.uid || st.gid != a.uid || st.mode & 0o7777 != 0o700 => {
                    steps.push(Step::Fix { path: scratch, uid: a.uid, gid: a.uid, mode: 0o700 })
                }
                _ => {}
            },
            _ => steps.push(Step::Problem(format!("scratch_root {} isn't a folder", root.display()))),
        }
    }

    // 5. Grants (removed ones too).
    let who = Who::User(a.uid);
    for g in &a.grants {
        let want = access_of(g.access);
        if user.is_none() || os.grant_of(&g.path, who) != Some(want) {
            steps.push(Step::Grant { path: g.path.clone(), who, access: Some(want) });
        }
    }
    for (path, _) in previous(name) {
        if !a.grants.iter().any(|g| g.path == path) && os.grant_of(&path, who).is_some() {
            steps.push(Step::Grant { path, who, access: None });
        }
    }

    // 5b. Disk: a user quota on the file systems of its home and scratch (SPEC: usrquota on
    // both). Quotas off where a limit is wanted is drift: the limit wouldn't hold.
    if a.kind != Kind::Human {
        let l = if a.kind == Kind::Agent { a.limits.or(&d.machine.defaults.limits) } else { a.limits.clone() };
        let want = l.disk.as_deref().and_then(crate::config::bytes).map(|b| b.div_ceil(1024)).unwrap_or(0);
        for (m, q) in quotas {
            match q {
                Some(q) => {
                    let have = if user.is_some() { q.get(&a.uid).copied().unwrap_or(0) } else { 0 };
                    if have != want || (user.is_none() && want > 0) {
                        let kib = want.to_string();
                        steps.push(run(
                            format!(
                                "set {name}'s disk limit on {} to {}",
                                m.display(),
                                l.disk.as_deref().unwrap_or("none")
                            ),
                            &["setquota", "-u", name, "0", &kib, "0", "0", &m.display().to_string()],
                        ));
                    }
                }
                None if want > 0 => steps.push(Step::Drift(format!(
                    "{name}'s disk limit can't hold on {}: user quotas are off there",
                    m.display()
                ))),
                None => {}
            }
        }
    }

    // 6. Limits. macOS has no per-account limits to write down: the door sets the process
    // limit and priority when it starts something, and ctx's server watches memory.
    if mac {
        if a.kind != Kind::Human {
            let l = if a.kind == Kind::Agent { a.limits.or(&d.machine.defaults.limits) } else { a.limits.clone() };
            for (what, set) in
                [("disk", l.disk.is_some()), ("memory_high", l.memory_high.is_some()), ("swap", l.swap.is_some())]
            {
                if set {
                    steps.push(Step::Drift(format!("{name}'s {what} limit can't hold on macOS")));
                }
            }
        }
        return;
    }
    let (path, content) = (slice_path(a.uid), slice_content(a, d));
    if os.read(&path).map(|b| String::from_utf8_lossy(&b).into_owned()) != content {
        steps.push(Step::File { path, content, mode: 0o644 });
    }
}

/// Where an account is, or will be once the steps before have made it.
fn uid_and_home(d: &Desired, os: &dyn Observe, a: &Account) -> Option<(u32, PathBuf)> {
    match os.user(&a.name) {
        Some(u) => Some((u.uid, u.home)),
        None if a.kind != Kind::Human => Some((a.uid, d.machine.home_root.join(&a.name))),
        None => None,
    }
}

/// Who reaches an account's ctx tabs. Its observers read its ctx folder and connect to its
/// server's `view` socket. Its `drive` socket is for whoever may work as it anyway: the machine's
/// owner, who may start it (its manager, its maintainer), and who may write its home. Nobody else
/// is named on that folder (it is ctx-fence's alone, as a space's folders are).
fn observers(d: &Desired, os: &dyn Observe, only: Option<&[String]>, steps: &mut Vec<Step>) {
    let active: Vec<&Account> = d.accounts.values().filter(|a| a.state == State::Active).collect();
    let who = |a: &Account| uid_and_home(d, os, a).map(|(uid, _)| Who::User(uid));
    for b in &active {
        let Some((uid, home)) = uid_and_home(d, os, b) else { continue };
        let others = || active.iter().filter(|a| a.name != b.name);
        let granted = |a: &Account, want: GrantAccess| {
            a.grants.iter().any(|g| home.starts_with(&g.path) && (g.access == want || g.access == GrantAccess::Write))
        };
        let person = b.kind == Kind::Human;
        let drivers: Vec<&&Account> = others()
            .filter(|a| {
                !person
                    && a.name != d.machine.owner
                    && (crate::start::may_ask(d, &a.name, false, b).is_ok() || granted(a, GrantAccess::Write))
            })
            .collect();
        let readers: Vec<&&Account> = others().filter(|a| a.observes_name(&b.name)).collect();
        let viewers: Vec<&&Account> = others()
            .filter(|a| a.name != d.machine.owner && !drivers.iter().any(|x| x.name == a.name))
            .filter(|a| a.observes_name(&b.name) || granted(a, GrantAccess::Read))
            .collect();
        let touched = |n: &str| only.is_none_or(|o| o.iter().any(|x| x == n));
        if !touched(&b.name) && !drivers.iter().chain(&readers).chain(&viewers).any(|a| touched(&a.name)) {
            continue;
        }
        let data = home.join(CTX_DATA);
        let readers: Vec<Who> = readers.iter().filter_map(|a| who(a)).collect();
        for w in &readers {
            if os.grant_of(&data, *w) != Some(Access::Read) {
                steps.push(Step::Observe { owner: uid, home: home.clone(), who: *w });
            }
        }
        let mut drive: Vec<Who> = Vec::new();
        if !person {
            drive.extend(os.user(&d.machine.owner).map(|u| Who::User(u.uid)));
        }
        drive.extend(drivers.iter().filter_map(|a| who(a)));
        let view: Vec<Who> = viewers.iter().filter_map(|a| who(a)).collect();
        if os.stat(&data).is_some() {
            for w in os.named(&data) {
                if !readers.contains(&w) && !drive.contains(&w) && !view.contains(&w) {
                    steps.push(Step::Grant { path: data.clone(), who: w, access: None });
                }
            }
        }
        let same = |folder: &str, want: &[Who]| {
            let have = os.connectors(&data.join(folder));
            have.len() == want.len() && want.iter().all(|w| have.contains(w))
        };
        let passes = drive.iter().chain(&view).all(|w| {
            ways_in(&home).iter().all(|p| os.passes(p, *w) || os.grant_of(p, *w).is_some_and(|a| a != Access::Nothing))
        });
        if !same(DRIVE, &drive) || !same(VIEW, &view) || !passes {
            steps.push(Step::Connect { owner: uid, home: home.clone(), drive, view });
        }
    }
}

/// The folders from an account's home to its ctx folder, both included.
pub fn ways_in(home: &Path) -> Vec<PathBuf> {
    let mut at = home.to_path_buf();
    let mut out = vec![at.clone()];
    for c in Path::new(CTX_DATA).components() {
        at.push(c);
        out.push(at.clone());
    }
    out
}

/// What's on the machine that no file accounts for.
fn drift(d: &Desired, os: &dyn Observe, steps: &mut Vec<Step>) {
    let [lo, hi] = d.machine.uid_range;
    let known = |n: &str| d.accounts.contains_key(n);
    let agents = os.group(AGENTS_GROUP).map(|g| g.members).unwrap_or_default();
    for u in os.users() {
        if known(&u.name) {
            continue;
        }
        if agents.contains(&u.name) {
            steps.push(Step::Drift(format!("{} is in {AGENTS_GROUP} but has no file in agents.d", u.name)));
        } else if (lo..=hi).contains(&u.uid) {
            steps.push(Step::Drift(format!("{} (uid {}) is in uid_range but has no file in agents.d", u.name, u.uid)));
        }
    }
    // Spaces and projects no file names any more: their folders and groups stay until you
    // remove them.
    let root = &d.machine.spaces_root;
    for f in os.list(root) {
        match d.spaces.get(&f) {
            None => steps.push(Step::Drift(format!("{} has no file in spaces.d", root.join(&f).display()))),
            Some(s) => {
                for p in os.list(&root.join(&f)) {
                    if p != "shared" && !s.projects.contains_key(&p) {
                        steps.push(Step::Drift(format!(
                            "{} is in no project of spaces.d/{f}.toml",
                            root.join(&f).join(&p).display()
                        )));
                    }
                }
            }
        }
    }
    let known: BTreeSet<String> = d
        .spaces
        .values()
        .flat_map(|s| {
            let mut v = vec![space_group(&s.name), space_write_group(&s.name)];
            for p in s.projects.keys() {
                v.push(project_group(&s.name, p));
                v.push(project_write_group(&s.name, p));
            }
            v
        })
        .collect();
    for g in os.group_names() {
        if (g.starts_with("s-") || g.starts_with("p-")) && !known.contains(&g) && !d.accounts.contains_key(&g) {
            steps.push(Step::Drift(format!("the group {g} belongs to no space or project in spaces.d")));
        }
    }
    if os.mac() {
        return;
    }
    let uids: BTreeSet<u32> = d.accounts.values().filter(|a| a.state == State::Active).map(|a| a.uid).collect();
    for f in os.list(Path::new(SLICES)) {
        if let Some(uid) = f.strip_prefix("user-").and_then(|r| r.strip_suffix(".slice.d")).and_then(|u| u.parse().ok())
            && !uids.contains(&uid)
            && os.stat(&slice_path(uid)).is_some()
        {
            steps.push(Step::Drift(format!("{} has no active account", slice_path(uid).display())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse_account, parse_machine, parse_space};
    use crate::sys::{Fake, Group, Stat, User};
    use std::collections::BTreeMap;

    const MACHINE: &str = r#"
owner = "chuck"
uid_range = [20000, 59999]
scratch_root = "/mnt/fast/agents"
delegable_groups = ["gpu"]
[defaults.limits]
memory = "8G"
tasks = 1024
"#;

    fn alpha(extra: &str) -> String {
        format!(
            r#"name = "nng-alpha"
kind = "agent"
uid = 20017
full_name = "worker"
groups = ["gpu"]
spaces = {{ nng = "write" }}
{extra}"#
        )
    }

    fn desired(files: &[(&str, String)]) -> Desired {
        Desired {
            machine: parse_machine(MACHINE).unwrap(),
            accounts: files.iter().map(|(n, t)| (n.to_string(), parse_account(n, t).unwrap())).collect(),
            spaces: [("nng".to_string(), parse_space("nng", "name = \"nng\"\n[projects.model]\n").unwrap())].into(),
        }
    }

    fn dir(uid: u32, gid: u32, mode: u32) -> (Stat, Vec<u8>) {
        (Stat { uid, gid, mode, dir: true, link: false }, Vec::new())
    }
    fn file(content: &str) -> (Stat, Vec<u8>) {
        (Stat { uid: 0, gid: 0, mode: 0o644, dir: false, link: false }, content.as_bytes().to_vec())
    }
    fn group(name: &str, gid: u32, members: &[&str]) -> (String, Group) {
        (name.into(), Group { name: name.into(), gid, members: members.iter().map(|m| m.to_string()).collect() })
    }

    /// A machine where nng-alpha is exactly as its file says.
    fn applied(d: &Desired) -> Fake {
        let a = &d.accounts["nng-alpha"];
        let mut f = Fake::default();
        f.users.insert(
            "nng-alpha".into(),
            User {
                name: "nng-alpha".into(),
                uid: 20017,
                gid: 20017,
                gecos: "worker".into(),
                home: "/home/nng-alpha".into(),
                shell: "/bin/bash".into(),
            },
        );
        f.groups.extend([
            group("root", 0, &[]),
            group("nng-alpha", 20017, &[]),
            group("gpu", 44, &["nng-alpha"]),
            group("ctx-agents", 990, &["nng-alpha"]),
            group("s-nng", 991, &["nng-alpha"]),
            group("s-nng-w", 992, &["nng-alpha"]),
            group("p-nng-model", 993, &[]),
            group("p-nng-model-w", 994, &[]),
        ]);
        f.files.insert("/home/nng-alpha".into(), dir(20017, 20017, 0o700));
        f.files.insert("/mnt/fast/agents".into(), dir(0, 0, 0o755));
        f.files.insert("/mnt/fast/agents/nng-alpha".into(), dir(20017, 20017, 0o700));
        folders_done(&mut f, d);
        f.files.insert(slice_path(20017), file(&slice_content(a, d).unwrap()));
        for g in &a.grants {
            f.grants.push((g.path.clone(), Who::User(20017), access_of(g.access)));
        }
        f
    }

    /// What executing every space folder step leaves on the machine.
    fn folders_done(f: &mut Fake, d: &Desired) {
        let mut git = String::from("[safe]\n");
        for s in d.spaces.values() {
            for p in s.projects.keys() {
                git.push_str(&format!(
                    "\tdirectory = {}\n",
                    d.machine.spaces_root.join(&s.name).join(p).join("repo").display()
                ));
            }
        }
        f.files.insert(SYSTEM_GITCONFIG.into(), file(&git));
        for x in space_folders(d, f) {
            let gid = |g: &str| f.groups[g].gid;
            let mask = x.entries.iter().fold((x.mode >> 3) & 7, |m, (_, r)| m | r.bits())
                | if x.pass_users.is_empty() { 0 } else { Reach::Pass.bits() };
            let mode = (x.mode & 0o7707) | (mask << 3);
            let own = gid(&x.group);
            let entries: Vec<(u32, Reach)> = x.entries.iter().map(|(g, r)| (gid(g), *r)).collect();
            f.grants.retain(|g| g.0 != x.path);
            f.passes.retain(|g| g.0 != x.path);
            for (id, r) in entries {
                match r {
                    Reach::Pass => f.passes.push((x.path.clone(), Who::Group(id))),
                    Reach::Read => f.grants.push((x.path.clone(), Who::Group(id), Access::Read)),
                    Reach::Write => f.grants.push((x.path.clone(), Who::Group(id), Access::Write)),
                }
            }
            for u in &x.pass_users {
                f.passes.push((x.path.clone(), Who::User(*u)));
            }
            f.files.insert(x.path.clone(), dir(x.uid, own, mode));
        }
    }

    fn none(_: &str) -> Vec<(PathBuf, GrantAccess)> {
        Vec::new()
    }

    #[test]
    fn a_machine_that_matches_needs_nothing() {
        let d = desired(&[("nng-alpha", alpha("[[grant]]\npath = \"/data\"\naccess = \"read\"\n"))]);
        let steps = plan(&d, &applied(&d), None, &none);
        assert!(steps.is_empty(), "{steps:#?}");
    }

    #[test]
    fn a_persons_existing_account_keeps_its_group_home_and_name() {
        let mut d = desired(&[("chuck", "name = \"chuck\"\nkind = \"human\"\nuid = 1000\n".into())]);
        d.spaces.clear();
        let mut f = Fake::default();
        f.users.insert(
            "chuck".into(),
            User {
                name: "chuck".into(),
                uid: 1000,
                gid: 100,
                gecos: "Charles".into(),
                home: "/home/chuck.guest".into(),
                shell: "/bin/zsh".into(),
            },
        );
        f.groups.extend([
            group("chuck", 1001, &[]),
            group("users", 100, &["chuck"]),
            group("ctx-humans", 985, &["chuck"]),
        ]);
        f.files.insert("/home/chuck.guest".into(), dir(1000, 100, 0o750));
        f.groups.extend([group("root", 0, &[])]);
        f.files.insert("/srv/spaces".into(), dir(0, 0, 0o711));
        let steps = plan(&d, &f, None, &none);
        assert!(steps.is_empty(), "{steps:#?}");
    }

    #[test]
    fn an_agents_swap_limit_is_memory_swap_max() {
        let d = desired(&[("nng-alpha", alpha("[limits]\nswap = \"512M\"\n"))]);
        let slice = slice_content(&d.accounts["nng-alpha"], &d).unwrap();
        assert!(slice.lines().any(|l| l == "MemorySwapMax=512M"), "{slice}");
        let d = desired(&[("nng-alpha", alpha(""))]);
        assert!(!slice_content(&d.accounts["nng-alpha"], &d).unwrap().contains("MemorySwapMax"));
    }

    #[test]
    fn the_scratch_root_is_made_unless_its_disk_is_missing() {
        let d = desired(&[("nng-alpha", alpha(""))]);
        let mut f = applied(&d);
        f.files.remove(Path::new("/mnt/fast/agents"));
        f.files.remove(Path::new("/mnt/fast/agents/nng-alpha"));
        f.files.insert("/mnt/fast".into(), dir(0, 0, 0o755));
        let text = |f: &Fake| plan(&d, f, None, &none).iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // No disk of its own: made, root's, then the account's folder in it.
        let t = text(&f);
        assert!(t[0].starts_with("make /mnt/fast/agents (0:0, 0711"), "{t:#?}");
        assert!(t.iter().any(|s| s.starts_with("make /mnt/fast/agents/nng-alpha (20017:20017, 0700")), "{t:#?}");
        // fstab gives /mnt/fast a disk that isn't mounted: nothing made there.
        f.files.insert("/etc/fstab".into(), file("UUID=1 / ext4 defaults 0 1\nUUID=2 /mnt/fast ext4 nofail 0 2\n"));
        let t = text(&f);
        assert!(t.iter().any(|s| s.contains("is on /mnt/fast, which fstab names but isn't mounted")), "{t:#?}");
        assert!(!t.iter().any(|s| s.starts_with("make /mnt/fast")), "{t:#?}");
        // Mounted: made.
        f.mounts = vec!["/mnt/fast".into()];
        assert!(text(&f)[0].starts_with("make /mnt/fast/agents (0:0, 0711"));
    }

    #[test]
    fn disk_limits_are_user_quotas() {
        let d = desired(&[("nng-alpha", alpha("[limits]\ndisk = \"100G\"\n"))]);
        let mut f = applied(&d);
        // Quotas off where a limit is wanted: drift, nothing run.
        let steps = plan(&d, &f, None, &none);
        assert!(steps.iter().any(|s| matches!(s, Step::Drift(m) if m.contains("quotas are off"))), "{steps:#?}");
        // On, and already right: nothing.
        f.quotas.insert("/".into(), [(20017, 100 * 1024 * 1024)].into());
        assert!(plan(&d, &f, None, &none).is_empty());
        // On, and different: one setquota per file system.
        f.quotas.insert("/".into(), [(20017, 5)].into());
        f.mounts = vec!["/mnt/fast".into()];
        f.quotas.insert("/mnt/fast".into(), BTreeMap::new());
        let text: Vec<String> = plan(&d, &f, None, &none).iter().map(|s| s.to_string()).collect();
        assert_eq!(text.iter().filter(|t| t.contains("setquota -u nng-alpha 0 104857600 0 0")).count(), 2, "{text:#?}");
    }

    #[test]
    fn agents_get_no_subordinate_ids() {
        let d = desired(&[("nng-alpha", alpha(""))]);
        let text: Vec<String> = plan(&d, &Fake::default(), None, &none).iter().map(|s| s.to_string()).collect();
        assert!(
            text.iter()
                .any(|t| t.contains("useradd") && t.contains("SUB_UID_COUNT=0") && t.contains("SUB_GID_COUNT=0"))
        );
        let mut f = applied(&d);
        f.files.insert("/etc/subuid".into(), file("c:100000:65536\nnng-alpha:165536:65536\n"));
        let steps = plan(&d, &f, None, &none);
        assert_eq!(
            steps,
            vec![run(
                "take nng-alpha's subordinate ids 165536-231071 away",
                &["usermod", "--del-subuids", "165536-231071", "nng-alpha"]
            )]
        );
    }

    #[test]
    fn a_new_account_gets_every_step_in_order() {
        let d = desired(&[("nng-alpha", alpha(""))]);
        let mut f = Fake::default();
        f.groups.extend([group("gpu", 44, &[]), group("root", 0, &[])]);
        f.files.insert("/mnt/fast/agents".into(), dir(0, 0, 0o755));
        let steps = plan(&d, &f, None, &none);
        let text: Vec<String> = steps.iter().map(|s| s.to_string()).collect();
        let pos = |needle: &str| {
            text.iter().position(|t| t.contains(needle)).unwrap_or_else(|| panic!("{needle} in {text:#?}"))
        };
        assert!(pos("groupadd --system ctx-agents") < pos("useradd -u 20017"));
        assert!(pos("groupadd -g 20017 nng-alpha") < pos("useradd -u 20017"));
        assert!(pos("groupadd --system s-nng-w") < pos("set the folder /srv/spaces/nng/shared"));
        assert!(pos("set the folder /srv/spaces to") < pos("set the folder /srv/spaces/nng to"));
        assert!(pos("useradd") < pos("usermod -G ctx-agents,gpu,s-nng,s-nng-w nng-alpha"));
        assert!(pos("make /home/nng-alpha (20017:20017, 0700, from /etc/skel)") > pos("useradd"));
        pos("write /etc/systemd/system/user-20017.slice.d/95-ctx-fence.conf");
        assert!(!text.iter().any(|t| t.contains("problem")), "{text:#?}");
    }

    #[test]
    fn a_mac_uses_its_directory_and_touches_only_its_groups() {
        let d = desired(&[("nng-alpha", alpha(""))]);
        let mut f = Fake { mac: true, ..Fake::default() };
        f.groups.extend([group("gpu", 44, &[]), group("root", 0, &[])]);
        let text: Vec<String> = plan(&d, &f, None, &none).iter().map(|s| s.to_string()).collect();
        let pos = |needle: &str| {
            text.iter().position(|t| t.contains(needle)).unwrap_or_else(|| panic!("{needle} in {text:#?}"))
        };
        assert!(
            pos("dseditgroup -o create -r ctx-agents ctx-agents")
                < pos("dscl . -create /Users/nng-alpha UniqueID 20017")
        );
        assert!(pos("dseditgroup -o create -i 20017 -r nng-alpha nng-alpha") < pos("UniqueID 20017"));
        pos("dscl . -create /Users/nng-alpha IsHidden 1");
        assert!(pos("dseditgroup -o edit -a nng-alpha -t user s-nng-w") > pos("UniqueID 20017"));
        // The cache is flushed once, after every directory change.
        assert_eq!(text.iter().filter(|t| t.contains("dscacheutil")).count(), 1);
        assert!(pos("dscacheutil") > pos("-a nng-alpha -t user s-nng-w"));
        // No Linux tools, no slices; disk limits are reported, not attempted.
        assert!(
            !text.iter().any(|t| t.contains("useradd") || t.contains("usermod") || t.contains("slice")),
            "{text:#?}"
        );

        // Made before ctx-fence: staff as its group, in macOS's own groups and one ctx no longer
        // wants. Only ctx-fence's groups change.
        let mut f = applied(&d);
        f.mac = true;
        f.users.get_mut("nng-alpha").unwrap().gid = 20;
        f.groups.extend([group("everyone", 12, &["nng-alpha"]), group("s-old", 900, &["nng-alpha"])]);
        let mut d2 = d.clone();
        d2.machine.delegable_groups.push("s-old".into());
        let text: Vec<String> = plan(&d2, &f, None, &none).iter().map(|s| s.to_string()).collect();
        assert!(text.iter().any(|t| t.contains("dscl . -create /Users/nng-alpha PrimaryGroupID 20017")), "{text:#?}");
        assert!(text.iter().any(|t| t.contains("-d nng-alpha -t user s-old")), "{text:#?}");
        assert!(!text.iter().any(|t| t.contains("everyone")), "{text:#?}");

        // ctx's agents share ctx-agents's gid range: an own group can't take a gid in use.
        let mut g = Fake { mac: true, ..Fake::default() };
        g.groups.extend([group("gpu", 44, &[]), group("ctx-agents", 20017, &[])]);
        let text: Vec<String> = plan(&d, &g, None, &none).iter().map(|s| s.to_string()).collect();
        assert!(
            text.iter().any(|t| t.contains("needs gid 20017 (its uid), which the group ctx-agents has")),
            "{text:#?}"
        );
        assert!(!text.iter().any(|t| t.contains("-i 20017")), "{text:#?}");

        // Locks disable the account.
        f.files.insert(lock_path("nng-alpha"), file("reason"));
        let text: Vec<String> = plan(&d2, &f, None, &none).iter().map(|s| s.to_string()).collect();
        assert!(text.iter().any(|t| t.contains("-append /Users/nng-alpha AuthenticationAuthority ;DisabledUser;")));
    }

    #[test]
    fn locks_hold_whatever_the_file_says() {
        let d = desired(&[("nng-alpha", alpha(""))]);
        let mut f = applied(&d);
        f.files.insert(lock_path("nng-alpha"), file("reason"));
        let steps = plan(&d, &f, None, &none);
        assert!(steps.contains(&run("nng-alpha is locked: expire it", &["usermod", "--expiredate", "1", "nng-alpha"])));
        // Expired already: nothing more.
        f.expired.insert("nng-alpha".into());
        assert!(plan(&d, &f, None, &none).is_empty());
        // Unlocked (marker gone): the expiry is cleared.
        f.files.remove(&lock_path("nng-alpha"));
        let steps = plan(&d, &f, None, &none);
        assert!(steps.contains(&run("clear nng-alpha's expiry", &["usermod", "--expiredate", "", "nng-alpha"])));
    }

    #[test]
    fn grants_and_limits_follow_the_file() {
        let d = desired(&[("nng-alpha", alpha("[[grant]]\npath = \"/data\"\naccess = \"write\"\n"))]);
        let mut f = applied(&d);
        f.grants.retain(|g| g.0 != Path::new("/data"));
        f.grants.push(("/old".into(), Who::User(20017), Access::Read));
        let prev =
            |_: &str| vec![(PathBuf::from("/old"), GrantAccess::Read), (PathBuf::from("/data"), GrantAccess::Read)];
        let steps = plan(&d, &f, None, &prev);
        assert!(steps.contains(&Step::Grant {
            path: "/data".into(),
            who: Who::User(20017),
            access: Some(Access::Write)
        }));
        assert!(steps.contains(&Step::Grant { path: "/old".into(), who: Who::User(20017), access: None }));
        // Limits: the file's own over the defaults.
        let d = desired(&[("nng-alpha", alpha("[limits]\nmemory = \"16G\"\n"))]);
        let c = slice_content(&d.accounts["nng-alpha"], &d).unwrap();
        assert!(c.contains("MemoryMax=16G\n") && c.contains("TasksMax=1024"), "{c}");
    }

    #[test]
    fn conflicts_and_drift_are_reported_not_fixed() {
        let d = desired(&[("nng-alpha", alpha(""))]);
        let mut f = applied(&d);
        f.users.get_mut("nng-alpha").unwrap().uid = 20018;
        assert!(plan(&d, &f, None, &none).iter().any(|s| matches!(s, Step::Problem(m) if m.contains("uid 20018"))));
        let mut f = applied(&d);
        f.users.insert(
            "stray".into(),
            User {
                name: "stray".into(),
                uid: 20050,
                gid: 20050,
                gecos: String::new(),
                home: "/home/stray".into(),
                shell: String::new(),
            },
        );
        let steps = plan(&d, &f, None, &none);
        assert!(steps.iter().any(|s| matches!(s, Step::Drift(m) if m.contains("stray"))), "{steps:#?}");
        assert!(steps.iter().all(|s| !s.changes()));
        // Only one account asked for: no drift report.
        assert!(plan(&d, &f, Some(&["nng-alpha".into()]), &none).is_empty());
    }

    #[test]
    fn pms_get_every_space_and_project_of_their_namespace() {
        let pm = r#"name = "nng-pm"
kind = "agent"
uid = 20001
manages = ["nng"]
"#;
        let d = desired(&[("nng-alpha", alpha("")), ("nng-pm", pm.into())]);
        let g = wanted_groups(&d.accounts["nng-pm"], &d.spaces);
        for want in ["s-nng", "s-nng-w", "p-nng-model", "p-nng-model-w", "ctx-agents"] {
            assert!(g.contains(want), "{want} in {g:?}");
        }
        assert!(in_namespace("nng-x", "nng") && in_namespace("nng", "nng") && !in_namespace("nngx", "nng"));
    }

    #[test]
    fn git_reads_each_shared_repo_by_its_exact_path() {
        assert_eq!(
            safe_directories("[core]\n\tdirectory = /x\n[safe]\n\tdirectory = /a/repo\n  directory = \"/b c\"\n"),
            vec!["/a/repo".to_string(), "/b c".to_string()]
        );
        let mut d = desired(&[]);
        d.spaces.insert("t".into(), parse_space("t", "name = \"t\"\n[projects.open]\n").unwrap());
        let mut f = Fake::default();
        f.files.insert(
            SYSTEM_GITCONFIG.into(),
            file("[safe]\n\tdirectory = /srv/spaces/t/gone/repo\n\tdirectory = /elsewhere\n"),
        );
        let steps = plan(&d, &f, None, &none);
        let runs: Vec<String> = steps
            .iter()
            .filter_map(|s| match s {
                Step::Run { argv, .. } if argv[0] == "git" => Some(argv.join(" ")),
                _ => None,
            })
            .collect();
        assert_eq!(
            runs,
            vec![
                "git config --system --add safe.directory /srv/spaces/nng/model/repo".to_string(),
                "git config --system --add safe.directory /srv/spaces/t/open/repo".to_string(),
                "git config --system --fixed-value --unset-all safe.directory /srv/spaces/t/gone/repo".to_string(),
            ]
        );
    }

    #[test]
    fn the_space_layout() {
        let mut d = desired(&[]);
        d.spaces.insert(
            "t".into(),
            parse_space("t", "name = \"t\"\n[projects.open]\n[projects.closed]\nscoped = true\n").unwrap(),
        );
        let mut f = Fake::default();
        f.users.insert(
            "merger".into(),
            User {
                name: "merger".into(),
                uid: 20100,
                gid: 20100,
                gecos: String::new(),
                home: "/home/merger".into(),
                shell: String::new(),
            },
        );
        let all = space_folders(&d, &f);
        let get = |p: &str| all.iter().find(|x| x.path == Path::new(p)).unwrap_or_else(|| panic!("{p}"));
        let e = |v: &[(&str, Reach)]| v.iter().map(|(g, r)| (g.to_string(), *r)).collect::<Vec<_>>();
        let root = get("/srv/spaces");
        assert_eq!((root.uid, root.group.as_str(), root.mode), (0, "root", 0o711));
        let t = get("/srv/spaces/t");
        assert_eq!((t.uid, t.group.as_str(), t.mode, t.deep), (0, "s-t", 0o750, false));
        assert_eq!(t.entries, e(&[("p-t-closed", Reach::Pass), ("p-t-open", Reach::Pass)]));
        assert!(t.remove.contains(&"s-t-w".to_string()));
        let sh = get("/srv/spaces/t/shared");
        assert_eq!((sh.group.as_str(), sh.mode, sh.deep), ("s-t", 0o2750, true));
        assert_eq!(sh.entries, e(&[("s-t-w", Reach::Write)]));
        let open = get("/srv/spaces/t/open");
        assert_eq!((open.group.as_str(), open.mode), ("p-t-open", 0o750));
        assert_eq!(open.entries, e(&[("s-t", Reach::Read)]));
        let closed = get("/srv/spaces/t/closed");
        assert!(closed.entries.is_empty());
        assert!(closed.remove.contains(&"s-t".to_string()) && closed.remove.contains(&"s-t-w".to_string()));
        let osh = get("/srv/spaces/t/open/shared");
        assert_eq!(osh.entries, e(&[("p-t-open-w", Reach::Write), ("s-t", Reach::Read), ("s-t-w", Reach::Write)]));
        let csh = get("/srv/spaces/t/closed/shared");
        assert_eq!(csh.entries, e(&[("p-t-closed-w", Reach::Write)]));
        // No group ever writes a shared copy; merger owns it.
        for r in ["/srv/spaces/t/open/repo", "/srv/spaces/t/closed/repo"] {
            let r = get(r);
            assert_eq!((r.uid, r.mode), (20100, 0o2750));
            assert!(r.entries.iter().all(|(_, x)| *x != Reach::Write), "{r:?}");
            assert!(r.remove.iter().any(|g| g.ends_with("-w")));
        }
        // Merger passes through to its repos (no group, nothing listed), and only there.
        for p in ["/srv/spaces/t", "/srv/spaces/t/open", "/srv/spaces/t/closed"] {
            assert_eq!(get(p).pass_users, vec![20100], "{p}");
        }
        assert!(get("/srv/spaces/t/open/shared").pass_users.is_empty() && root.pass_users.is_empty());
        // An account granted a folder inside a project passes through the folders above it (not
        // the spaces root, open to all already, nor the granted folder, which its grant covers).
        let mut d = d.clone();
        d.accounts.insert(
            "nng-alpha".into(),
            parse_account(
                "nng-alpha",
                &alpha("[[grant]]\npath = \"/srv/spaces/t/closed/shared/review\"\naccess = \"read\"\n"),
            )
            .unwrap(),
        );
        let uid = d.accounts["nng-alpha"].uid;
        let all2 = space_folders(&d, &f);
        let get2 = |p: &str| all2.iter().find(|x| x.path == Path::new(p)).unwrap();
        for p in ["/srv/spaces/t", "/srv/spaces/t/closed", "/srv/spaces/t/closed/shared"] {
            assert!(get2(p).pass_users.contains(&uid), "{p}");
        }
        assert!(
            !get2("/srv/spaces").pass_users.contains(&uid) && !get2("/srv/spaces/t/open").pass_users.contains(&uid)
        );
        // Parents before children.
        let pos = |p: &str| all.iter().position(|x| x.path == Path::new(p)).unwrap();
        assert!(pos("/srv/spaces") < pos("/srv/spaces/t") && pos("/srv/spaces/t") < pos("/srv/spaces/t/open/repo"));
    }

    #[test]
    fn space_folders_are_corrected_and_leftovers_reported() {
        let d = desired(&[("nng-alpha", alpha(""))]);
        let mut f = applied(&d);
        // Someone gave the space's readers write on a shared copy.
        f.grants.push(("/srv/spaces/nng/model/repo".into(), Who::Group(992), Access::Write));
        let steps = plan(&d, &f, None, &none);
        assert!(
            steps.iter().any(|s| matches!(s, Step::Folder(x) if x.path == Path::new("/srv/spaces/nng/model/repo"))),
            "{steps:#?}"
        );
        // A mode change on a space folder.
        let mut f = applied(&d);
        f.files.insert("/srv/spaces/nng".into(), dir(0, 991, 0o755));
        assert!(
            plan(&d, &f, None, &none)
                .iter()
                .any(|s| matches!(s, Step::Folder(x) if x.path == Path::new("/srv/spaces/nng")))
        );
        // Someone else named on a space folder (an old group): taken off.
        let mut f = applied(&d);
        f.grants.push(("/srv/spaces/nng".into(), Who::Group(5000), Access::Write));
        assert!(
            plan(&d, &f, None, &none)
                .iter()
                .any(|s| matches!(s, Step::Folder(x) if x.path == Path::new("/srv/spaces/nng")))
        );
        // A folder and a group no file names.
        let mut f = applied(&d);
        f.files.insert("/srv/spaces/old".into(), dir(0, 0, 0o750));
        f.files.insert("/srv/spaces/nng/gone".into(), dir(0, 0, 0o750));
        f.groups.extend([group("p-nng-gone", 995, &[])]);
        let steps = plan(&d, &f, None, &none);
        for m in ["/srv/spaces/old has no file", "/srv/spaces/nng/gone is in no project", "p-nng-gone belongs to no"] {
            assert!(steps.iter().any(|s| matches!(s, Step::Drift(x) if x.contains(m))), "{m}: {steps:#?}");
        }
        assert!(steps.iter().all(|s| !s.changes()), "{steps:#?}");
    }

    #[test]
    fn observers_read_the_ctx_folder_and_nobody_else_is_named_there() {
        let pm = "name = \"nng-pm\"\nkind = \"agent\"\nuid = 20001\nobserves = [\"nng/*\"]\n";
        let d = desired(&[("nng-alpha", alpha("")), ("nng-pm", pm.into())]);
        let mut f = applied(&d);
        f.users.insert(
            "nng-pm".into(),
            User {
                name: "nng-pm".into(),
                uid: 20001,
                gid: 20001,
                gecos: String::new(),
                home: "/home/nng-pm".into(),
                shell: "/bin/bash".into(),
            },
        );
        let person = &d.machine.owner;
        f.users.entry(person.clone()).or_insert_with(|| User {
            name: person.clone(),
            uid: 1000,
            gid: 1000,
            gecos: String::new(),
            home: format!("/home/{person}").into(),
            shell: "/bin/bash".into(),
        });
        let data = PathBuf::from("/home/nng-alpha").join(CTX_DATA);
        let steps = plan(&d, &f, Some(&["nng-alpha".into()]), &none);
        assert!(
            steps.contains(&Step::Observe { owner: 20017, home: "/home/nng-alpha".into(), who: Who::User(20001) }),
            "{steps:#?}"
        );
        // Given already: nothing. Someone else named there: taken off.
        f.files.insert(data.clone(), dir(20017, 20017, 0o700));
        f.grants.push((data.clone(), Who::User(20001), Access::Read));
        f.grants.push((data.clone(), Who::User(20099), Access::Read));
        let steps = plan(&d, &f, Some(&["nng-alpha".into()]), &none);
        // It may look at the tabs, and the machine's owner may do anything with them.
        let owner = f.users[&d.machine.owner].uid;
        let off = Step::Grant { path: data.clone(), who: Who::User(20099), access: None };
        let connect = Step::Connect {
            owner: 20017,
            home: "/home/nng-alpha".into(),
            drive: vec![Who::User(owner)],
            view: vec![Who::User(20001)],
        };
        assert_eq!(steps, vec![off, connect], "{steps:#?}");
        // In place already: nothing to do. Someone else let in by hand: put right.
        f.grants.pop();
        f.connectors.push((data.join(DRIVE), Who::User(owner)));
        f.connectors.push((data.join(VIEW), Who::User(20001)));
        for p in ways_in(Path::new("/home/nng-alpha")) {
            f.passes.push((p.clone(), Who::User(owner)));
            f.passes.push((p, Who::User(20001)));
        }
        assert_eq!(plan(&d, &f, Some(&["nng-alpha".into()]), &none), vec![]);
        f.connectors.push((data.join(DRIVE), Who::User(20099)));
        let steps = plan(&d, &f, Some(&["nng-alpha".into()]), &none);
        assert!(matches!(&steps[..], [Step::Connect { .. }]), "{steps:#?}");
        // An account outside the namespace isn't observed.
        assert!(!d.accounts["nng-pm"].observes_name("other-a"));
    }
}
