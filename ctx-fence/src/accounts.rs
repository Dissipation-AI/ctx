//! Making, removing and changing accounts and spaces: change the record, commit, apply, run the
//! hooks. Called by you (sudo, or a machine's root tools) and by PMs (through the helper,
//! attenuated to their namespaces).

use crate::apply::{self, Options};
use crate::caller::{self, Authority};
use crate::config::{self, Account, Desired, Grant, GrantAccess, Kind, Limits, State};
use crate::plan::{self, in_namespace};
use crate::sys::{self, Fail, Machine, Observe, Res, Who};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct MakeArgs {
    pub name: String,
    pub like: Option<String>,
    pub full_name: String,
    pub kind: Option<Kind>,
}

/// The lowest uid in range that no file and no account has.
pub fn free_uid(d: &Desired, os: &dyn Observe) -> Option<u32> {
    let [lo, hi] = d.machine.uid_range;
    let taken: BTreeSet<u32> = d.accounts.values().map(|a| a.uid).chain(os.users().iter().map(|u| u.uid)).collect();
    // Its own group's gid is its uid, so that must be free too.
    (lo..=hi).find(|u| !taken.contains(u) && os.group_by_gid(*u).is_none())
}

/// Whether the account `who` may read (or write) `path`, as the OS decides: a child that
/// becomes `who` (with its groups) and asks `access(2)`.
pub fn may_access(who: &sys::User, path: &Path, write: bool) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(p) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    let Ok(n) = std::ffi::CString::new(who.name.clone()) else { return false };
    // SAFETY: fork in a single-threaded process; the child makes system calls and exits.
    unsafe {
        let pid = libc::fork();
        if pid == 0 {
            let ok = libc::initgroups(n.as_ptr(), who.gid as _) == 0
                && libc::setgid(who.gid) == 0
                && libc::setuid(who.uid) == 0
                && libc::access(p.as_ptr(), if write { libc::R_OK | libc::W_OK } else { libc::R_OK }) == 0;
            libc::_exit(if ok { 0 } else { 1 });
        }
        let mut status = 0;
        pid > 0
            && libc::waitpid(pid, &mut status, 0) == pid
            && libc::WIFEXITED(status)
            && libc::WEXITSTATUS(status) == 0
    }
}

/// Whether `who` may read (or write) `path` and everything in it, as the OS decides: a child
/// that becomes `who` walks the tree without following links. A grant is applied to the whole
/// tree, so a PM may grant only what it can reach all of. `Err` names the first path it can't.
pub fn may_access_tree(who: &sys::User, path: &Path, write: bool) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let n = std::ffi::CString::new(who.name.clone()).map_err(|e| e.to_string())?;
    let mut fds = [0; 2];
    // SAFETY: a pipe for the child's answer.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: fork in a single-threaded process; the child walks, writes one answer, exits.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        unsafe { libc::close(fds[0]) };
        let mut out = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        let became = unsafe {
            libc::initgroups(n.as_ptr(), who.gid as _) == 0 && libc::setgid(who.gid) == 0 && libc::setuid(who.uid) == 0
        };
        let first_denied = if !became {
            Some(path.to_path_buf())
        } else {
            let mode = if write { libc::R_OK | libc::W_OK } else { libc::R_OK };
            let ok = |p: &Path, dir: bool| {
                let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return false };
                let m = if dir { mode | libc::X_OK } else { mode };
                // SAFETY: a NUL-terminated path.
                unsafe { libc::faccessat(libc::AT_FDCWD, c.as_ptr(), m, libc::AT_SYMLINK_NOFOLLOW) == 0 }
            };
            let mut stack = vec![path.to_path_buf()];
            let mut bad = None;
            while let Some(p) = stack.pop() {
                let Ok(md) = std::fs::symlink_metadata(&p) else {
                    bad = Some(p);
                    break;
                };
                if md.file_type().is_symlink() {
                    continue; // a link's target isn't granted
                }
                if !ok(&p, md.is_dir()) {
                    bad = Some(p);
                    break;
                }
                if md.is_dir() {
                    match std::fs::read_dir(&p) {
                        Ok(rd) => {
                            for e in rd {
                                match e {
                                    Ok(e) => stack.push(e.path()),
                                    Err(_) => {
                                        bad = Some(p.clone());
                                        break;
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            bad = Some(p);
                            break;
                        }
                    }
                    if bad.is_some() {
                        break;
                    }
                }
            }
            bad
        };
        let _ = out.write_all(first_denied.map(|p| p.as_os_str().as_bytes().to_vec()).unwrap_or_default().as_slice());
        let _ = out.write_all(b"\0");
        unsafe { libc::_exit(0) };
    }
    unsafe { libc::close(fds[1]) };
    let mut answer = Vec::new();
    let _ = unsafe { std::fs::File::from_raw_fd(fds[0]) }.read_to_end(&mut answer);
    let mut status = 0;
    // SAFETY: waiting for our own child.
    let waited = pid > 0 && unsafe { libc::waitpid(pid, &mut status, 0) } == pid;
    if !waited || !libc::WIFEXITED(status) || answer.last() != Some(&0) {
        return Err(format!("couldn't check {} as {}", path.display(), who.name));
    }
    answer.pop();
    if answer.is_empty() { Ok(()) } else { Err(String::from_utf8_lossy(&answer).into_owned()) }
}

/// Every limit of `want` no larger than `own`'s (unset in `own` means unlimited).
fn within(want: &Limits, own: &Limits) -> Result<(), String> {
    let size = |s: &Option<String>| s.as_deref().and_then(config::bytes);
    for (k, w, o) in [
        ("memory", size(&want.memory), size(&own.memory)),
        ("memory_high", size(&want.memory_high), size(&own.memory_high)),
        ("swap", size(&want.swap), size(&own.swap)),
        ("disk", size(&want.disk), size(&own.disk)),
    ] {
        if let Some(o) = o
            && w.is_none_or(|w| w > o)
        {
            return Err(format!("{k} must be set and at most the PM's own"));
        }
    }
    for (k, w, o) in [("cpu_weight", want.cpu_weight, own.cpu_weight), ("tasks", want.tasks, own.tasks)] {
        if let Some(o) = o
            && w.is_none_or(|w| w > o)
        {
            return Err(format!("{k} must be set and at most the PM's own"));
        }
    }
    Ok(())
}

/// The PM rules for a new or changed account (SPEC "hire" step 3): it gets nothing the PM
/// doesn't hold itself. The first rule broken.
pub fn pm_allows(d: &Desired, pm: &Account, a: &Account, template: Option<&Account>) -> Result<(), String> {
    let ns = &pm.manages;
    if ns.is_empty() {
        return Err(format!("{} isn't a PM (its file manages no namespace)", pm.name));
    }
    // An account's name is <namespace>-<something>; a space may be the namespace itself.
    let named_inside = |n: &str| pm.is_executive() || ns.iter().any(|x| n != x && in_namespace(n, x));
    if !named_inside(&a.name) {
        return Err(format!("the name must start with one of {}'s namespaces ({}), then '-'", pm.name, ns.join(", ")));
    }
    if let Some(t) = template
        && !named_inside(&t.name)
    {
        return Err(format!("the template {} isn't in {}'s namespaces", t.name, pm.name));
    }
    for (s, acc) in &a.spaces {
        if pm.space_access(s) < Some(*acc) {
            return Err(format!("{} can't {} the space {s} itself", pm.name, acc.word()));
        }
    }
    for (p, acc) in &a.projects {
        let (s, pr) = config::split_project(p).ok_or_else(|| format!("\"{p}\" isn't <space>/<project>"))?;
        if pm.project_access(&d.spaces, s, pr) < Some(*acc) {
            return Err(format!("{} can't {} the project {p} itself", pm.name, acc.word()));
        }
    }
    for g in &a.groups {
        if !d.machine.delegable_groups.contains(g) {
            return Err(format!("the group {g} isn't in machine.toml's delegable_groups"));
        }
        if !pm.groups.contains(g) {
            return Err(format!("{} isn't in the group {g} itself", pm.name));
        }
    }
    let pm_user = Machine.user(&pm.name).ok_or("the PM has no account")?;
    for g in &a.grants {
        if let Err(denied) = may_access_tree(&pm_user, &g.path, g.access == GrantAccess::Write) {
            return Err(format!(
                "{} can't {} {} itself (a grant covers everything in it)",
                pm.name,
                if g.access == GrantAccess::Write { "write" } else { "read" },
                denied
            ));
        }
    }
    if !a.manages.is_empty() {
        if !pm.is_executive() {
            return Err(format!("only an executive (manages = [\"*\"]) gives namespaces, and {} isn't one", pm.name));
        }
        if a.manages.iter().any(|n| n == config::ALL) {
            return Err("only you make an executive".into());
        }
    }
    for o in a.observes.iter().chain(&a.maintains) {
        let target = o.strip_suffix("/*").unwrap_or(o);
        if !pm.manages_name(target) {
            return Err(format!("{target} isn't in {}'s namespaces", pm.name));
        }
    }
    let defaults = &d.machine.defaults.limits;
    within(&a.limits.or(defaults), &pm.limits.or(defaults)).map_err(|e| format!("limits: {e}"))?;
    // Services (software that runs as its own account) are the executive's to make.
    if a.kind == Kind::Human || (a.kind == Kind::Service && !pm.is_executive()) {
        return Err(format!("{} makes agents only{}", pm.name, if pm.is_executive() { " and services" } else { "" }));
    }
    Ok(())
}

fn write_account(a: &Account) -> Res<()> {
    let text = toml::to_string(a).map_err(|e| Fail::failed(e.to_string()))?;
    // What's written must read back the same.
    let back = config::parse_account(&a.name, &text).map_err(Fail::failed)?;
    if &back != a {
        return Err(Fail::failed("the account file doesn't read back the same"));
    }
    sys::write_atomic(&config::etc().join("agents.d").join(format!("{}.toml", a.name)), text.as_bytes(), 0o644)?;
    Ok(())
}

fn rel(name: &str) -> String {
    format!("agents.d/{name}.toml")
}

fn apply_one(name: &str, who: &Authority) -> Res<i32> {
    apply::apply(&Options {
        check: false,
        dry_run: false,
        json: false,
        only: vec![name.to_string()],
        caller: who.name(),
    })
}

/// Make an account under `who`'s authority. Returns it.
pub fn make(args: &MakeArgs, who: &Authority) -> Res<Account> {
    apply::require_clean()?;
    let mut d = Desired::load(&config::etc()).map_err(Fail::config)?;
    if !config::valid_name(&args.name) {
        return Err(Fail::usage(format!("\"{}\" isn't a valid account name", args.name)));
    }
    if let Some(old) = d.accounts.get(&args.name) {
        let why = if old.state == config::State::Fired {
            "it was removed, and removed names stay taken; choose another"
        } else {
            "choose another name"
        };
        return Err(Fail::failed(format!("{} is in the record already: {why}", args.name)));
    }
    if Machine.user(&args.name).is_some() {
        return Err(Fail::failed(format!("an account named {} exists already", args.name)));
    }
    let template = match &args.like {
        Some(t) => Some(d.accounts.get(t).cloned().ok_or_else(|| Fail::usage(format!("there's no {t} to copy")))?),
        None => None,
    };
    let kind = args.kind.unwrap_or(Kind::Agent);
    let uid = free_uid(&d, &Machine).ok_or_else(|| Fail::failed("no free uid left in uid_range"))?;
    let a = Account {
        name: args.name.clone(),
        kind,
        uid,
        full_name: args.full_name.clone(),
        state: State::Active,
        colour: None,
        groups: template.as_ref().map(|t| t.groups.clone()).unwrap_or_default(),
        spaces: template.as_ref().map(|t| t.spaces.clone()).unwrap_or_default(),
        projects: template.as_ref().map(|t| t.projects.clone()).unwrap_or_default(),
        manages: Vec::new(),
        maintains: Vec::new(),
        observes: Vec::new(),
        limits: template.as_ref().map(|t| t.limits.clone()).unwrap_or_default(),
        grants: template.as_ref().map(|t| t.grants.clone()).unwrap_or_default(),
    };
    if let Authority::Account(pm) = who {
        pm_allows(&d, pm, &a, template.as_ref())
            .map_err(|e| Fail::noperm(format!("{} may not make {}: {e}", pm.name, a.name)))?;
    }
    d.accounts.insert(a.name.clone(), a.clone());
    d.check().map_err(Fail::config)?;
    write_account(&a)?;
    apply::commit(&[&rel(&a.name)], &who.name(), &format!("make {}", a.name))?;
    sys::log(&format!("make {} (uid {uid}) by {}", a.name, who.name()));
    apply_one(&a.name, who)?;
    for n in crate::hooks::run("make", &a.name) {
        println!("{n}");
    }
    Ok(a)
}

/// Remove: lock, take its grants off, archive its home, delete the account, record it. Its
/// name and uid stay taken.
pub fn remove(name: &str) -> Res<i32> {
    let who = caller::authority()?;
    who.may_manage(name)?;
    remove_as(name, &who)
}

/// [`remove`] for a caller already checked.
pub fn remove_as(name: &str, who: &Authority) -> Res<i32> {
    apply::require_clean()?;
    let d = Desired::load(&config::etc()).map_err(Fail::config)?;
    let mut a = d.accounts.get(name).cloned().ok_or_else(|| Fail::usage(format!("there's no {name}")))?;
    if a.state == State::Fired {
        return Err(Fail::failed(format!("{name} is removed already")));
    }
    if d.accounts.values().any(|o| o.state == State::Active && o.maintains.iter().any(|m| m == name)) {
        return Err(Fail::failed(format!("{name} has a maintainer; take that away first")));
    }
    // Locked first; if something still runs, userdel would refuse it, so stop there.
    if Machine.user(name).is_some() {
        crate::lock::lock_as(name, "removed", who)?;
    }
    // The machine's own steps while the account still exists.
    let mut notes = crate::hooks::run("remove", name);
    for g in &a.grants {
        if let Err(e) = apply::grant(&g.path, Who::User(a.uid), None) {
            notes.push(format!("{}: {e}", g.path.display()));
        }
    }
    // Homes are never deleted: archived, root's only. Archived before the account goes, so a
    // failure here stops with the account locked and its file still saying active.
    let date = sys::run(&["date", "+%F"]).unwrap_or_default();
    let archive = d.machine.home_root.join(".ctx-fence-archive");
    std::fs::create_dir_all(&archive).map_err(|e| Fail::failed(e.to_string()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o700));
    }
    let home = Machine.user(name).map(|u| u.home).unwrap_or_else(|| d.machine.home_root.join(name));
    let scratch = d.machine.scratch_root.as_ref().map(|s| s.join(name));
    for (from, suffix) in std::iter::once((home, "")).chain(scratch.map(|s| (s, "-scratch"))) {
        if std::fs::symlink_metadata(&from).is_ok_and(|m| m.is_dir()) {
            let base = format!("{name}-{}{suffix}", date.trim());
            let to = (1..)
                .map(|n| archive.join(if n == 1 { base.clone() } else { format!("{base}-{n}") }))
                .find(|p| std::fs::symlink_metadata(p).is_err())
                .unwrap();
            move_tree(&from, &to).map_err(|e| Fail::failed(format!("archiving {}: {e}", from.display())))?;
        }
    }
    // Its disk quotas go while the name still resolves.
    let mut mounts: Vec<PathBuf> = std::iter::once(&d.machine.home_root)
        .chain(d.machine.scratch_root.as_ref())
        .filter_map(|p| Machine.mount_of(p))
        .collect();
    mounts.dedup();
    for m in mounts {
        if Machine.quotas(&m).is_some_and(|q| q.get(&a.uid).is_some_and(|k| *k > 0)) {
            let _ = sys::run(&["setquota", "-u", name, "0", "0", "0", "0", &m.display().to_string()]);
        }
    }
    if cfg!(target_os = "macos") {
        if Machine.user(name).is_some() {
            sys::run(&["dscl", ".", "-delete", &format!("/Users/{name}")])?;
        }
        let _ = sys::run(&["dseditgroup", "-o", "delete", name]);
        let _ = std::fs::remove_file(plan::lock_path(name));
        let _ = sys::run(&["dscacheutil", "-flushcache"]);
    } else {
        if Machine.user(name).is_some() {
            sys::run(&["userdel", name])?;
        }
        let _ = sys::run(&["groupdel", name]);
        for p in [plan::slice_path(a.uid), plan::lock_path(name)] {
            let _ = std::fs::remove_file(p);
        }
        let _ = sys::run(&["systemctl", "daemon-reload"]);
        // Agents' slices stay loaded between logins (StopWhenUnneeded=no); a removed one goes now.
        let _ = sys::run(&["systemctl", "stop", &format!("user-{}.slice", a.uid)]);
    }
    a.state = State::Fired;
    write_account(&a)?;
    apply::commit(&[&rel(name)], &who.name(), &format!("remove {name}"))?;
    sys::log(&format!("remove {name} by {}", who.name()));
    println!("Removed {name}. Its files are in {}.", archive.display());
    for n in notes {
        println!("{n}");
    }
    Ok(0)
}

/// `rename`, or for another file system `cp -a` then `rm` (root's tree, account stopped).
fn move_tree(from: &Path, to: &Path) -> Result<(), String> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    sys::run(&["cp", "-a", "--", &from.display().to_string(), &to.display().to_string()])?;
    let one_fs = if cfg!(target_os = "macos") { "-x" } else { "--one-file-system" };
    sys::run(&["rm", "-rf", one_fs, "--", &from.display().to_string()]).map(|_| ())
}

/// One change to an account's file.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// A path (`/…`), a space, or a project (`<space>/<project>`): read, write or nothing.
    Reach {
        target: String,
        access: Option<GrantAccess>,
    },
    /// A supplementary group (one of machine.toml's delegable_groups for PMs).
    Group {
        group: String,
        on: bool,
    },
    /// A namespace it manages (only you give these).
    Manages {
        namespace: String,
        on: bool,
    },
    /// A service account it maintains.
    Maintains {
        service: String,
        on: bool,
    },
    /// An account (or `<namespace>/*`) it observes.
    Observes {
        target: String,
        on: bool,
    },
    Limits(Limits),
    FullName(String),
    Colour(Option<String>),
}

/// Change `name`'s file under the caller's authority, commit, apply, run the hooks.
pub fn change(name: &str, c: &Change) -> Res<i32> {
    let who = caller::authority()?;
    change_as(name, c, &who)
}

/// [`change`] under `who`'s authority (checked here).
pub fn change_as(name: &str, c: &Change, who: &Authority) -> Res<i32> {
    who.may_manage(name)?;
    apply::require_clean()?;
    let d = Desired::load(&config::etc()).map_err(Fail::config)?;
    let mut a = d.accounts.get(name).cloned().ok_or_else(|| Fail::usage(format!("there's no {name}")))?;
    if a.state != State::Active {
        return Err(Fail::failed(format!("{name} is removed")));
    }
    let toggle = |list: &mut Vec<String>, v: &str, on: bool| {
        list.retain(|x| x != v);
        if on {
            list.push(v.to_string());
        }
    };
    let message = match c {
        Change::Reach { target, access } => {
            let word = access.map(GrantAccess::word).unwrap_or("nothing");
            if target.starts_with('/') {
                // The plain spelling: /data/./x and /data/x// are /data/x.
                let p: PathBuf = Path::new(target).components().collect();
                // No link that anyone but root could change, anywhere in it.
                ctx_accounts::acl::Node::open(&p).map_err(|e| Fail::usage(format!("{}: {e}", p.display())))?;
                a.grants.retain(|g| g.path != p);
                if let Some(acc) = access {
                    a.grants.push(Grant { path: p.clone(), access: *acc });
                }
                format!("{name} may {word} {}", p.display())
            } else if target.contains('/') {
                if config::split_project(target).is_none() {
                    return Err(Fail::usage(format!("\"{target}\" isn't <space>/<project>")));
                }
                a.projects.remove(target);
                if let Some(acc) = access {
                    a.projects.insert(target.clone(), *acc);
                }
                format!("{name} may {word} the project {target}")
            } else if config::valid_name(target) {
                a.spaces.remove(target);
                if let Some(acc) = access {
                    a.spaces.insert(target.clone(), *acc);
                }
                format!("{name} may {word} the space {target}")
            } else {
                return Err(Fail::usage(format!("\"{target}\" isn't a path, space or project")));
            }
        }
        Change::Group { group, on } => {
            toggle(&mut a.groups, group, *on);
            format!("{name} {} the group {group}", if *on { "joins" } else { "leaves" })
        }
        Change::Manages { namespace, on } => {
            // An executive gives namespaces too; pm_allows below checks that.
            toggle(&mut a.manages, namespace, *on);
            format!("{name} {} {namespace}", if *on { "manages" } else { "no longer manages" })
        }
        Change::Maintains { service, on } => {
            toggle(&mut a.maintains, service, *on);
            format!("{name} {} {service}", if *on { "maintains" } else { "no longer maintains" })
        }
        Change::Observes { target, on } => {
            toggle(&mut a.observes, target, *on);
            format!("{name} {} {target}", if *on { "observes" } else { "no longer observes" })
        }
        Change::Limits(l) => {
            a.limits = l.clone();
            format!("limits of {name}")
        }
        Change::FullName(f) => {
            a.full_name = f.clone();
            format!("full name of {name}")
        }
        Change::Colour(col) => {
            a.colour = col.clone();
            format!("colour of {name}")
        }
    };
    if let Authority::Account(pm) = &who {
        pm_allows(&d, pm, &a, None)
            .map_err(|e| Fail::noperm(format!("{} may not change {name} that way: {e}", pm.name)))?;
    }
    let mut d2 = d.clone();
    d2.accounts.insert(a.name.clone(), a.clone());
    d2.check().map_err(Fail::config)?;
    write_account(&a)?;
    apply::commit(&[&rel(name)], &who.name(), &message)?;
    // Observing and maintaining change the other account's folder too: apply both.
    let mut only = vec![name.to_string()];
    if let Change::Maintains { service: t, .. } | Change::Observes { target: t, .. } = c
        && d2.accounts.contains_key(t)
    {
        only.push(t.clone());
    }
    apply::apply(&Options { check: false, dry_run: false, json: false, only, caller: who.name() })?;
    for n in crate::hooks::run("change", name) {
        println!("{n}");
    }
    Ok(0)
}

/// May `who` make or change the space `space`? You: any. A PM: those named in its namespaces.
fn may_make_space(who: &Authority, space: &str) -> Res<()> {
    match who {
        Authority::You(_) => Ok(()),
        Authority::Account(a) if a.manages_name(space) => Ok(()),
        Authority::Account(a) => Err(Fail::noperm(format!(
            "the space {space} isn't in {}'s namespaces ({})",
            a.name,
            if a.manages.is_empty() { "none".to_string() } else { a.manages.join(", ") }
        ))),
    }
}

fn write_space(s: &config::Space) -> Res<()> {
    let text = toml::to_string(s).map_err(|e| Fail::failed(e.to_string()))?;
    let back = config::parse_space(&s.name, &text).map_err(Fail::failed)?;
    if &back != s {
        return Err(Fail::failed("the space file doesn't read back the same"));
    }
    let dir = config::etc().join("spaces.d");
    std::fs::create_dir_all(&dir).map_err(|e| Fail::failed(format!("{}: {e}", dir.display())))?;
    sys::write_atomic(&dir.join(format!("{}.toml", s.name)), text.as_bytes(), 0o644)?;
    Ok(())
}

/// Commit a space file and apply everything (space folders and every member's groups).
fn commit_space(d: &Desired, s: &config::Space, who: &Authority, message: &str) -> Res<i32> {
    let mut d2 = d.clone();
    d2.spaces.insert(s.name.clone(), s.clone());
    d2.check().map_err(Fail::config)?;
    write_space(s)?;
    apply::commit(&[&format!("spaces.d/{}.toml", s.name)], &who.name(), message)?;
    sys::log(&format!("{message} by {}", who.name()));
    apply::apply(&Options { check: false, dry_run: false, json: false, only: Vec::new(), caller: who.name() })?;
    let notes = crate::hooks::run("space", &s.name);
    for n in notes {
        println!("{n}");
    }
    Ok(0)
}

/// `make space "<space>"`.
pub fn space_new(space: &str) -> Res<i32> {
    let who = caller::authority()?;
    may_make_space(&who, space)?;
    apply::require_clean()?;
    let d = Desired::load(&config::etc()).map_err(Fail::config)?;
    if d.spaces.contains_key(space) {
        return Err(Fail::failed(format!("the space {space} exists already")));
    }
    let s = config::Space { name: space.to_string(), projects: Default::default() };
    commit_space(&d, &s, &who, &format!("space new {space}"))
}

/// `make project "<space>/<project>" [from repo "<owner>/<name>"] [scoped]`.
pub fn project_new(target: &str, repo: Option<String>, scoped: bool) -> Res<i32> {
    let (space, project) =
        config::split_project(target).ok_or_else(|| Fail::usage(format!("\"{target}\" isn't <space>/<project>")))?;
    let who = caller::authority()?;
    may_make_space(&who, space)?;
    apply::require_clean()?;
    let d = Desired::load(&config::etc()).map_err(Fail::config)?;
    let mut s = d.spaces.get(space).cloned().ok_or_else(|| Fail::usage(format!("there's no space {space}")))?;
    if s.projects.contains_key(project) {
        return Err(Fail::failed(format!("the project {target} exists already")));
    }
    s.projects.insert(project.to_string(), config::Project { repo, scoped });
    commit_space(&d, &s, &who, &format!("project new {target}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_within_the_pms() {
        let l =
            |m: Option<&str>, t: Option<u32>| Limits { memory: m.map(String::from), tasks: t, ..Default::default() };
        within(&l(Some("8G"), Some(100)), &l(Some("16G"), Some(200))).unwrap();
        assert!(within(&l(Some("32G"), None), &l(Some("16G"), None)).unwrap_err().contains("memory"));
        assert!(within(&l(None, None), &l(Some("16G"), None)).is_err(), "unset is unlimited, more than the PM's");
        within(&l(None, None), &l(None, None)).unwrap();
        assert!(within(&l(None, Some(300)), &l(None, Some(200))).unwrap_err().contains("tasks"));
    }
}
