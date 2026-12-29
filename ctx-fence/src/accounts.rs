//! Making, removing and changing accounts and spaces: change the record, commit, apply, run the
//! hooks. Called by you (sudo, or a machine's root tools) and, through the helper, by accounts in
//! the group `hire`, which give only the groups they are in themselves.

use crate::apply::{self, Options};
use crate::caller::{self, Authority};
use crate::config::{self, Account, Desired, Grant, GrantAccess, Kind, Limits, State};
use crate::plan;
use crate::sys::{self, Fail, Machine, Observe, Res, Who};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct MakeArgs {
    pub name: String,
    pub like: Option<String>,
    pub full_name: String,
    pub kind: Option<Kind>,
    /// What it reaches, the groups it joins and its limits, over what `like` gives.
    pub changes: Vec<Change>,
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

/// A hirer's word on limits: what it named is at most its own (`own`; unset: unlimited), and what
/// it didn't name is the machine's default or its own, whichever is less.
fn limits_for_hire(named: &Limits, defaults: &Limits, own: &Limits) -> Result<Limits, String> {
    let size = |s: &String| config::bytes(s).unwrap_or(u64::MAX);
    let pick_size = |what: &str, n: &Option<String>, d: &Option<String>, o: &Option<String>| match (n, o) {
        (Some(n), Some(o)) if size(n) > size(o) => Err(format!("{what} {n} is more than its own {o}")),
        (Some(n), _) => Ok(Some(n.clone())),
        (None, Some(o)) if d.as_ref().is_none_or(|d| size(d) > size(o)) => Ok(Some(o.clone())),
        (None, _) => Ok(None),
    };
    let pick = |what: &str, n: Option<u32>, d: Option<u32>, o: Option<u32>| match (n, o) {
        (Some(n), Some(o)) if n > o => Err(format!("{what} {n} is more than its own {o}")),
        (Some(n), _) => Ok(Some(n)),
        (None, Some(o)) if d.is_none_or(|d| d > o) => Ok(Some(o)),
        (None, _) => Ok(None),
    };
    Ok(Limits {
        memory: pick_size("memory", &named.memory, &defaults.memory, &own.memory)?,
        memory_high: pick_size("memory_high", &named.memory_high, &defaults.memory_high, &own.memory_high)?,
        swap: pick_size("swap", &named.swap, &defaults.swap, &own.swap)?,
        disk: pick_size("disk", &named.disk, &defaults.disk, &own.disk)?,
        cpu_weight: pick("cpu weight", named.cpu_weight, defaults.cpu_weight, own.cpu_weight)?,
        tasks: pick("processes", named.tasks, defaults.tasks, own.tasks)?,
    })
}

/// May `by`, which is in the groups `holds` now, make the account `after`, or turn `before` into
/// it? The first rule broken: it is in `hire`; it makes and changes agents only, never itself; every group given or taken away
/// is one it is in, and never `hire`; paths are the owner's to give; limits, name and colour are
/// changed only on an agent it hired.
pub fn hirer_allows(
    d: &Desired,
    by: &Account,
    holds: &BTreeSet<String>,
    before: Option<&Account>,
    after: &Account,
) -> Result<(), String> {
    let owner = &d.machine.owner;
    if !holds.contains(config::HIRE) {
        return Err(format!("{} isn't in the group {}", by.name, config::HIRE));
    }
    if after.name == by.name {
        return Err(format!("{} can't change itself", by.name));
    }
    if after.kind != Kind::Agent {
        return Err(format!("only {owner} makes and changes services and people"));
    }
    let was = before.map(|b| plan::wanted_groups(b, d)).unwrap_or_default();
    let will = plan::wanted_groups(after, d);
    // Every agent is in these: nobody gives them.
    let everyones = |g: &str| g == plan::AGENTS_GROUP || d.machine.common_groups.iter().any(|c| c == g);
    for g in will.symmetric_difference(&was).filter(|g| !everyones(g)) {
        if g == config::HIRE {
            return Err(format!("only {owner} gives or takes away the group {}", config::HIRE));
        }
        if !holds.contains(g) {
            return Err(format!("{} isn't in the group {g} itself", by.name));
        }
    }
    let paths = |a: &Account| a.grants.iter().map(|g| (g.path.clone(), g.access)).collect::<Vec<_>>();
    if paths(after) != before.map(paths).unwrap_or_default() {
        return Err(format!("only {owner} gives access to a path; use a space or project"));
    }
    if let Some(b) = before
        && (b.limits != after.limits || b.full_name != after.full_name || b.colour != after.colour)
        && b.hired_by.as_ref() != Some(&by.name)
    {
        return Err(format!("{} didn't hire {}", by.name, b.name));
    }
    Ok(())
}

/// The limits an account hired or changed by `by` gets.
fn hired_limits(d: &Desired, by: &Account, named: &Limits) -> Result<Limits, String> {
    let defaults = &d.machine.defaults.limits;
    let own = if by.kind == Kind::Agent { by.limits.or(defaults) } else { by.limits.clone() };
    limits_for_hire(named, defaults, &own)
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
    let mut a = Account {
        name: args.name.clone(),
        kind,
        uid,
        full_name: args.full_name.clone(),
        state: State::Active,
        colour: None,
        groups: template.as_ref().map(|t| t.groups.clone()).unwrap_or_default(),
        spaces: template.as_ref().map(|t| t.spaces.clone()).unwrap_or_default(),
        projects: template.as_ref().map(|t| t.projects.clone()).unwrap_or_default(),
        hired_by: None,
        limits: template.as_ref().map(|t| t.limits.clone()).unwrap_or_default(),
        grants: template.as_ref().map(|t| t.grants.clone()).unwrap_or_default(),
    };
    for c in &args.changes {
        no_paths(&d, who, c)?;
        edit(&mut a, c)?;
    }
    if let Authority::Account(by) = who {
        let refused = |e: String| Fail::noperm(format!("{} may not make {}: {e}", by.name, a.name));
        hirer_allows(&d, by, &Machine.groups_of(&by.name), None, &a).map_err(refused)?;
        a.limits = hired_limits(&d, by, &a.limits).map_err(refused)?;
        a.hired_by = Some(by.name.clone());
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
    who.may_stop(name)?;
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
    delete_account(&d, &a)?;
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

/// Undo a `make` whose home couldn't be filled: the account, its home and its file go, and the
/// name is free again. Nothing of it was used yet.
pub fn unmake(name: &str, who: &Authority) -> Res<()> {
    let d = Desired::load(&config::etc()).map_err(Fail::config)?;
    let a = d.accounts.get(name).cloned().ok_or_else(|| Fail::usage(format!("there's no {name}")))?;
    let home = Machine.user(name).map(|u| u.home).unwrap_or_else(|| d.machine.home_root.join(name));
    crate::lock::lock_as(name, "its template didn't unpack", who)?;
    let _ = crate::hooks::run("remove", name);
    let one_fs = if cfg!(target_os = "macos") { "-x" } else { "--one-file-system" };
    for p in std::iter::once(home).chain(d.machine.scratch_root.as_ref().map(|s| s.join(name))) {
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
            sys::run(&["rm", "-rf", one_fs, "--", &p.display().to_string()])?;
        }
    }
    delete_account(&d, &a)?;
    std::fs::remove_file(config::etc().join(rel(name))).map_err(|e| Fail::failed(e.to_string()))?;
    apply::commit(&[&rel(name)], &who.name(), &format!("undo make {name}"))?;
    sys::log(&format!("undo make {name} by {}", who.name()));
    Ok(())
}

/// Take the account itself off the machine: its quotas, user, group, limits and lock.
fn delete_account(d: &Desired, a: &Account) -> Res<()> {
    let name = a.name.as_str();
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
    Ok(())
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
    /// A group: a broker's, `gpu`, `hire`, a project's merge group.
    Group {
        group: String,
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

/// Paths are the owner's to give. Said before the path is looked at: an answer about it would tell
/// a hirer what is there.
fn no_paths(d: &Desired, who: &Authority, c: &Change) -> Res<()> {
    match (who, c) {
        (Authority::Account(by), Change::Reach { target, .. }) if target.starts_with('/') => {
            Err(Fail::noperm(format!(
                "{} may not do that: only {} gives access to a path; use a space or project",
                by.name, d.machine.owner
            )))
        }
        _ => Ok(()),
    }
}

/// Make one change to `a`; what was done, for the record's history.
fn edit(a: &mut Account, c: &Change) -> Res<String> {
    let name = a.name.clone();
    Ok(match c {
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
            a.groups.retain(|x| x != group);
            if *on {
                a.groups.push(group.clone());
            }
            format!("{name} {} the group {group}", if *on { "joins" } else { "leaves" })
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
    })
}

/// [`change`] under `who`'s authority (checked here).
pub fn change_as(name: &str, c: &Change, who: &Authority) -> Res<i32> {
    // Who may ask at all, before anything about a path or an account is said.
    if let Authority::Account(by) = who
        && !Machine.groups_of(&by.name).contains(config::HIRE)
    {
        return Err(Fail::noperm(format!("{} isn't in the group {}", by.name, config::HIRE)));
    }
    apply::require_clean()?;
    let d = Desired::load(&config::etc()).map_err(Fail::config)?;
    let before = d.accounts.get(name).cloned().ok_or_else(|| Fail::usage(format!("there's no {name}")))?;
    if before.state != State::Active {
        return Err(Fail::failed(format!("{name} is removed")));
    }
    let mut a = before.clone();
    no_paths(&d, who, c)?;
    let message = edit(&mut a, c)?;
    if let Authority::Account(by) = &who {
        let refused = |e: String| Fail::noperm(format!("{} may not change {name} that way: {e}", by.name));
        hirer_allows(&d, by, &Machine.groups_of(&by.name), Some(&before), &a).map_err(refused)?;
        if a.limits != before.limits {
            a.limits = hired_limits(&d, by, &a.limits).map_err(refused)?;
        }
    }
    let mut d2 = d.clone();
    d2.accounts.insert(a.name.clone(), a.clone());
    d2.check().map_err(Fail::config)?;
    write_account(&a)?;
    apply::commit(&[&rel(name)], &who.name(), &message)?;
    apply_one(name, who)?;
    for n in crate::hooks::run("change", name) {
        println!("{n}");
    }
    Ok(0)
}

/// May `who` make a space, or a project in `inside`? You: any. An account: with `hire`, and for a
/// project also write on its space.
fn may_make_space(who: &Authority, inside: Option<&str>) -> Res<()> {
    let Authority::Account(by) = who else { return Ok(()) };
    let holds = Machine.groups_of(&by.name);
    for g in std::iter::once(config::HIRE.to_string()).chain(inside.map(config::space_write_group)) {
        if !holds.contains(&g) {
            return Err(Fail::noperm(format!("{} isn't in the group {g}", by.name)));
        }
    }
    Ok(())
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

/// Commit a new space, or a space with a new project, whose maker is put in all of the new groups
/// (`gives`), and apply everything (folders and every member's groups).
fn commit_space(
    d: &Desired,
    s: &config::Space,
    who: &Authority,
    gives: impl Fn(&mut Account),
    message: &str,
) -> Res<i32> {
    let mut d2 = d.clone();
    d2.spaces.insert(s.name.clone(), s.clone());
    let maker = match who {
        Authority::You(_) => &d.machine.owner,
        Authority::Account(a) => &a.name,
    };
    let maker = d2.accounts.get_mut(maker).filter(|a| a.state == State::Active).map(|a| {
        gives(a);
        a.clone()
    });
    d2.check().map_err(Fail::config)?;
    write_space(s)?;
    let mut paths = vec![format!("spaces.d/{}.toml", s.name)];
    if let Some(a) = &maker {
        write_account(a)?;
        paths.push(rel(&a.name));
    }
    apply::commit(&paths.iter().map(String::as_str).collect::<Vec<_>>(), &who.name(), message)?;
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
    may_make_space(&who, None)?;
    apply::require_clean()?;
    let d = Desired::load(&config::etc()).map_err(Fail::config)?;
    if d.spaces.contains_key(space) {
        return Err(Fail::failed(format!("the space {space} exists already")));
    }
    let s = config::Space { name: space.to_string(), projects: Default::default() };
    let gives = |a: &mut Account| {
        a.spaces.insert(space.to_string(), GrantAccess::Write);
    };
    commit_space(&d, &s, &who, gives, &format!("space new {space}"))
}

/// `make project "<space>/<project>" [from repo "<owner>/<name>"] [scoped]`.
pub fn project_new(target: &str, repo: Option<String>, scoped: bool) -> Res<i32> {
    let (space, project) =
        config::split_project(target).ok_or_else(|| Fail::usage(format!("\"{target}\" isn't <space>/<project>")))?;
    let who = caller::authority()?;
    may_make_space(&who, Some(space))?;
    apply::require_clean()?;
    let d = Desired::load(&config::etc()).map_err(Fail::config)?;
    let mut s = d.spaces.get(space).cloned().ok_or_else(|| Fail::usage(format!("there's no space {space}")))?;
    if s.projects.contains_key(project) {
        return Err(Fail::failed(format!("the project {target} exists already")));
    }
    s.projects.insert(project.to_string(), config::Project { repo, scoped });
    let gives = |a: &mut Account| {
        a.projects.insert(target.to_string(), GrantAccess::Write);
        a.groups.push(config::project_merge_group(space, project));
    };
    commit_space(&d, &s, &who, gives, &format!("project new {target}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(m: Option<&str>, t: Option<u32>) -> Limits {
        Limits { memory: m.map(String::from), tasks: t, ..Default::default() }
    }

    #[test]
    fn limits_are_at_most_the_hirers() {
        let (none, defaults) = (limits(None, None), limits(Some("8G"), Some(1024)));
        let ask = |named: &Limits, own: &Limits| limits_for_hire(named, &defaults, own);
        assert!(ask(&limits(Some("32G"), None), &limits(Some("16G"), None)).unwrap_err().contains("memory 32G"));
        assert!(ask(&limits(None, Some(300)), &limits(None, Some(200))).unwrap_err().contains("processes"));
        // Named and within: kept. Not named: the default stands unless the hirer has less.
        assert_eq!(ask(&limits(Some("2G"), None), &limits(Some("4G"), Some(2000))).unwrap(), limits(Some("2G"), None));
        assert_eq!(ask(&none, &limits(Some("4G"), None)).unwrap(), limits(Some("4G"), None));
        assert_eq!(ask(&none, &none).unwrap(), none);
    }

    fn desired() -> Desired {
        let machine = "owner = \"chuck\"\nuid_range = [20000, 59999]\ncommon_groups = [\"ctx-tickets\"]\n";
        Desired {
            machine: config::parse_machine(machine).unwrap(),
            accounts: Default::default(),
            spaces: [("nng".into(), config::parse_space("nng", "name = \"nng\"\n[projects.model]\n").unwrap())].into(),
        }
    }
    fn acct(name: &str, more: &str) -> Account {
        config::parse_account(name, &format!("name = \"{name}\"\nkind = \"agent\"\nuid = 20001\n{more}")).unwrap()
    }

    #[test]
    fn a_hirer_gives_and_takes_only_its_own_groups() {
        let (d, pm) = (desired(), acct("pm", ""));
        let holds: BTreeSet<String> = ["hire", "gpu", "s-nng", "p-nng-model", "p-nng-model-w"].map(String::from).into();
        let ok = |before: Option<&Account>, after: &str| hirer_allows(&d, &pm, &holds, before, &acct("a", after));
        ok(None, "").unwrap();
        ok(None, "groups = [\"gpu\"]\nspaces = { nng = \"read\" }\nprojects = { \"nng/model\" = \"write\" }\n")
            .unwrap();
        for (ask, group) in [
            ("groups = [\"hire\"]", "hire"),
            ("groups = [\"sudo\"]", "sudo"),
            ("groups = [\"mail\"]", "mail"),
            ("groups = [\"p-nng-model-m\"]", "p-nng-model-m"),
            ("spaces = { nng = \"write\" }", "s-nng-w"),
        ] {
            assert!(ok(None, ask).unwrap_err().contains(group), "{ask}");
            // Nor taken away, nor added later.
            assert!(ok(Some(&acct("a", ask)), "").unwrap_err().contains(group), "{ask}");
            assert!(ok(Some(&acct("a", "")), ask).unwrap_err().contains(group), "{ask}");
            // Something else may change on an account that has it.
            ok(Some(&acct("a", ask)), &format!("{ask}\nprojects = {{ \"nng/model\" = \"read\" }}\n")).unwrap();
        }
        ok(Some(&acct("a", "groups = [\"gpu\"]")), "").unwrap();
        assert!(ok(None, "[[grant]]\npath = \"/data\"\naccess = \"read\"\n").unwrap_err().contains("path"));
        // Not itself, not a service, and not without `hire`.
        assert!(hirer_allows(&d, &pm, &holds, Some(&pm), &acct("pm", "groups = [\"gpu\"]")).is_err());
        let mut service = acct("a", "");
        service.kind = Kind::Service;
        assert!(hirer_allows(&d, &pm, &holds, None, &service).unwrap_err().contains("services"));
        let without: BTreeSet<String> = ["gpu".to_string()].into();
        assert!(hirer_allows(&d, &pm, &without, None, &acct("a", "")).unwrap_err().contains("hire"));
    }

    #[test]
    fn limits_and_names_are_the_hirers_to_change() {
        let (d, pm) = (desired(), acct("pm", ""));
        let holds: BTreeSet<String> = ["hire".to_string()].into();
        let to = |hired: &str, after: &str| {
            let b = acct("a", hired);
            hirer_allows(&d, &pm, &holds, Some(&b), &acct("a", &format!("{hired}{after}")))
        };
        for after in ["full_name = \"x\"\n", "colour = \"#112233\"\n", "[limits]\nmemory = \"1G\"\n"] {
            to("hired_by = \"pm\"\n", after).unwrap();
            assert!(to("hired_by = \"pm2\"\n", after).unwrap_err().contains("didn't hire"));
            assert!(to("", after).unwrap_err().contains("didn't hire"));
        }
    }
}
