//! `ctx-fence apply`: make the machine match the committed state of the record.

use crate::config::{self, Desired, GrantAccess};
use crate::plan::{self, Step};
use crate::sys::{self, Fail, Machine, Observe, Res, Who};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub fn applied_path() -> PathBuf {
    Path::new(crate::config::STATE).join("applied")
}

/// `git -C <record> <args>`.
pub fn git(args: &[&str]) -> Result<String, String> {
    let mut argv = vec!["git", "-C", config::ETC];
    argv.extend_from_slice(args);
    sys::run(&argv)
}

/// Refuse to act on a repo with uncommitted changes: every applied state has history.
pub fn require_clean() -> Res<()> {
    let status = git(&["status", "--porcelain"]).map_err(Fail::config)?;
    if !status.trim().is_empty() {
        return Err(Fail::config(format!(
            "{} has changes that aren't committed:\n{status}Commit them first: sudo git -C '{}' commit -am '…'",
            config::ETC,
            config::ETC
        )));
    }
    Ok(())
}

pub fn head() -> Res<String> {
    Ok(git(&["rev-parse", "HEAD"]).map_err(Fail::config)?.trim().to_string())
}

/// Commit `paths` (relative to the record) as `author` with `message`.
pub fn commit(paths: &[&str], author: &str, message: &str) -> Res<String> {
    let mut add = vec!["add", "--"];
    add.extend_from_slice(paths);
    git(&add)?;
    let author_arg = format!("{author} <{author}@ctx-fence.local>");
    git(&[
        "-c",
        "user.name=ctx-fence",
        "-c",
        "user.email=ctx-fence@localhost",
        "commit",
        "-q",
        "--author",
        &author_arg,
        "-m",
        message,
    ])?;
    head()
}

/// The commit `apply` last applied.
pub fn last_applied() -> Option<String> {
    let text = std::fs::read_to_string(applied_path()).ok()?;
    text.split_whitespace().next().map(String::from)
}

/// Per account, the commit last applied to it: `apply <name>` moves only that account's.
fn applied_each() -> PathBuf {
    Path::new(crate::config::STATE).join("applied.d")
}

/// The commit last applied to `name` (its own record, else the last full apply's).
fn last_applied_to(name: &str) -> Option<String> {
    std::fs::read_to_string(applied_each().join(name))
        .ok()
        .and_then(|t| t.split_whitespace().next().map(String::from))
        .or_else(last_applied)
}

/// `name`'s file at commit `hash` (none if it wasn't there or doesn't parse).
fn account_at(hash: Option<&str>, name: &str) -> Option<config::Account> {
    let text = git(&["show", &format!("{}:agents.d/{name}.toml", hash?)]).ok()?;
    config::parse_account(name, &text).ok()
}

pub struct Options {
    pub check: bool,
    pub dry_run: bool,
    pub json: bool,
    pub only: Vec<String>,
    pub caller: String,
}

pub fn apply(o: &Options) -> Res<i32> {
    if !sys::is_root() {
        return Err(Fail::noperm("apply runs as root: sudo ctx-fence apply"));
    }
    require_clean()?;
    let d = Desired::load(&config::etc()).map_err(Fail::config)?;
    for n in &o.only {
        if !d.accounts.contains_key(n) {
            return Err(Fail::usage(format!("there's no agents.d/{n}.toml")));
        }
    }
    let hash = head()?;
    let only = (!o.only.is_empty()).then_some(o.only.as_slice());
    let steps = plan::plan(&d, &Machine, only, &|n| account_at(last_applied_to(n).as_deref(), n));
    print_steps(&steps, o.json);
    let problems = steps.iter().filter(|s| matches!(s, Step::Problem(_))).count();
    let changes = steps.iter().filter(|s| s.changes()).count();
    let drift = steps.iter().any(|s| matches!(s, Step::Drift(_)));
    if o.check {
        return Ok(if changes + problems > 0 || drift { sys::exit::DRIFT } else { 0 });
    }
    if o.dry_run {
        return Ok(0);
    }
    if problems > 0 {
        return Err(Fail::failed(format!("{problems} problem(s) above; nothing was changed")));
    }
    let reached = access_changes(&d, only);
    if changes == 0 {
        if !o.json {
            println!("Nothing to change.");
        }
        record(&d, &hash, only)?;
        restart(&d, only, &reached, &o.caller);
        return crate::hooks::after_apply(only);
    }
    let mut slices = Vec::new();
    for s in steps.iter().filter(|s| s.changes()) {
        execute(&d, s).map_err(|e| {
            sys::log(&format!("apply {hash} by {}: failed at \"{s}\": {e}", o.caller));
            Fail::failed(format!("failed at \"{s}\": {e}"))
        })?;
        sys::log(&format!("apply {hash} by {}: {s}", o.caller));
        if let Step::File { path, .. } = s
            && path.starts_with(plan::SLICES)
        {
            slices.push(path.clone());
        }
    }
    if !slices.is_empty() {
        sys::run(&["systemctl", "daemon-reload"])?;
        verify_slices(&d, only)?;
    }
    record(&d, &hash, only)?;
    if !o.json {
        println!("Applied {} ({changes} change(s)).", &hash[..hash.len().min(12)]);
    }
    restart(&d, only, &reached, &o.caller);
    crate::hooks::after_apply(only)
}

/// How an account's reach differs from what it runs with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Differs {
    /// It has something more.
    More,
    /// Something was taken away (whatever else was added).
    Less,
}

/// How what `now` holds differs from `before`.
fn differs<T: Ord>(before: &BTreeSet<T>, now: &BTreeSet<T>) -> Option<Differs> {
    if !before.is_subset(now) { Some(Differs::Less) } else { (before != now).then_some(Differs::More) }
}

/// The fenced accounts in scope whose record gives them other groups or paths than when it was
/// last applied to them. Read before the steps run.
fn access_changes(d: &Desired, only: Option<&[String]>) -> BTreeMap<String, Differs> {
    // Write to a path holds read.
    let reach = |a: &config::Account| -> BTreeSet<(String, GrantAccess)> {
        let paths = a.grants.iter().flat_map(|g| {
            let p = g.path.display().to_string();
            [Some((p.clone(), GrantAccess::Read)), (g.access == GrantAccess::Write).then_some((p, g.access))]
        });
        paths.flatten().chain(plan::wanted_groups(a, d).into_iter().map(|g| (g, GrantAccess::Read))).collect()
    };
    d.accounts
        .values()
        .filter(|a| a.kind != config::Kind::Human && only.is_none_or(|o| o.contains(&a.name)))
        .filter_map(|a| {
            let old = account_at(last_applied_to(&a.name).as_deref(), &a.name)?;
            Some((a.name.clone(), differs(&reach(&old), &reach(a))?))
        })
        .collect()
}

/// The groups (gids) a running process holds, from /proc (Linux).
fn process_groups(pid: i32) -> Option<BTreeSet<u32>> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix("Groups:"))?;
    Some(line.split_whitespace().filter_map(|g| g.parse().ok()).collect())
}

/// A process takes its groups and fences when its account logs in, and keeps them. So when
/// something was taken from an account, everything it runs ends now; its next login starts
/// afresh. When it only got more, what it runs goes on (an agent works for several others, and
/// one of them giving it a project mustn't end another's work): its next login has the new
/// access, and ends what's left over from before once that is idle (the door). What differs
/// comes from the record (`changed`) and from the groups its processes hold (a space's file
/// changed, or groups were edited by hand). Tabs' recordings stay.
fn restart(d: &Desired, only: Option<&[String]>, changed: &BTreeMap<String, Differs>, caller: &str) {
    use crate::door::Restart;
    for a in d.accounts.values().filter(|a| {
        a.kind != config::Kind::Human && a.state == config::State::Active && only.is_none_or(|o| o.contains(&a.name))
    }) {
        let pids = ctx_accounts::accounts::processes_of(a.uid);
        if pids.is_empty() {
            continue;
        }
        let held = || {
            // Compared without the account's own group, which a process may or may not list.
            let own = Machine.user(&a.name).map(|u| u.gid);
            let others = |g: &u32| Some(*g) != own;
            let now: BTreeSet<u32> = Machine
                .groups_of(&a.name)
                .iter()
                .filter_map(|g| Machine.group(g).map(|g| g.gid))
                .filter(others)
                .collect();
            pids.iter()
                .filter_map(|p| process_groups(*p))
                .filter_map(|h| differs(&h.into_iter().filter(others).collect(), &now))
                .max()
        };
        let held = if cfg!(target_os = "linux") { held() } else { None };
        let Some(how) = held.max(changed.get(&a.name).copied()) else { continue };
        // The account that asked for this apply is running the request: ending it would cut it
        // off mid-command. Its processes end at its next login instead.
        let when = match how {
            Differs::More => Restart::WhenIdle,
            Differs::Less if a.name == caller => Restart::NextLogin,
            Differs::Less => {
                let left = crate::lock::end_processes(&a.name, a.uid);
                sys::log(&format!("apply: ended what {} ran (access taken away)", a.name));
                println!("Ended what {} was running: access was taken from it.", a.name);
                if !left.is_empty() {
                    println!("  still running after 1.5 s: {left:?}");
                }
                continue;
            }
        };
        if let Err(e) = crate::door::restart_later(&a.name, when) {
            sys::log(&format!("apply: couldn't mark {} for a restart: {e}", a.name));
        }
        println!(
            "{} has what changed from its next login{}.",
            a.name,
            if when == Restart::NextLogin { ", which ends what it runs now" } else { "; what it runs goes on" }
        );
    }
}

/// Record `hash` as applied: to the accounts in `only`, or to all and as the full apply.
fn record(d: &Desired, hash: &str, only: Option<&[String]>) -> Res<()> {
    let now = sys::run(&["date", "-Iseconds"]).unwrap_or_default();
    let line = format!("{hash} {}\n", now.trim());
    let names: Vec<&String> = match only {
        Some(o) => o.iter().collect(),
        None => d.accounts.keys().collect(),
    };
    for n in names {
        sys::write_atomic(&applied_each().join(n), line.as_bytes(), 0o600)?;
    }
    if only.is_none() {
        sys::write_atomic(&applied_path(), line.as_bytes(), 0o644)?;
    }
    Ok(())
}

pub fn print_steps(steps: &[Step], json: bool) {
    if json {
        let list: Vec<String> = steps.iter().map(|s| s.to_string()).collect();
        println!("{}", json_list(&list));
        return;
    }
    for s in steps {
        println!("{s}");
    }
}

/// A JSON array of strings, escaped.
pub fn json_list(items: &[String]) -> String {
    let esc: Vec<String> = items.iter().map(|s| json_string(s)).collect();
    format!("[{}]", esc.join(","))
}

pub fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// systemd's own reading of each slice must show the values written (a drop-in that sorts
/// earlier would silently win).
fn verify_slices(d: &Desired, only: Option<&[String]>) -> Res<()> {
    for a in
        d.accounts.values().filter(|a| a.state == config::State::Active && only.is_none_or(|o| o.contains(&a.name)))
    {
        let Some(content) = plan::slice_content(a, d) else { continue };
        let unit = format!("user-{}.slice", a.uid);
        // The properties systemd shows as written (ManagedOOMMemoryPressureLimit comes back in
        // a fixed-point form, so it isn't compared).
        const CHECKED: [&str; 5] = ["MemoryMax", "MemoryHigh", "CPUWeight", "TasksMax", "ManagedOOMMemoryPressure"];
        let shown = sys::run(&["systemctl", "show", "-p", &CHECKED.join(","), &unit])?;
        for line in content.lines().filter(|l| l.contains('=')) {
            let (k, v) = line.split_once('=').unwrap();
            if !CHECKED.contains(&k) {
                continue;
            }
            let want = match k {
                "MemoryMax" | "MemoryHigh" => config::bytes(v).map(|b| b.to_string()).unwrap_or_default(),
                _ => v.to_string(),
            };
            let have = shown.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).unwrap_or("");
            if have != want {
                return Err(Fail::failed(format!(
                    "{unit}: systemd shows {k}={have}, not {want}; another drop-in overrides ctx-fence's (systemctl cat {unit})"
                )));
            }
        }
    }
    Ok(())
}

fn gid_of(group: &str) -> Result<u32, String> {
    Machine.group(group).map(|g| g.gid).ok_or_else(|| format!("the group {group} doesn't exist"))
}

/// Make or correct one space folder (SPEC "Spaces and projects"). Its own access list is
/// rebuilt from nothing, so the owning group's bits are what `mode` says (with entries, chmod
/// sets only the mask, and a group bit left from before would stay hidden under it).
fn folder(f: &plan::Folder) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let at = |e: std::io::Error| format!("{}: {e}", f.path.display());
    let gid = gid_of(&f.group)?;
    if Machine.stat(&f.path).is_none() {
        std::fs::create_dir(&f.path).map_err(at)?;
    }
    let node = ctx_accounts::acl::Node::open(&f.path).map_err(at)?;
    // Closed first (root's, 0700), then opened as it should be.
    node.chown(0, 0).map_err(at)?;
    std::fs::set_permissions(&f.path, std::fs::Permissions::from_mode(0o700)).map_err(at)?;
    for who in node.named().map_err(at)? {
        node.set(who, None, false).map_err(at)?;
    }
    node.chown(f.uid, gid).map_err(at)?;
    std::fs::set_permissions(&f.path, std::fs::Permissions::from_mode(f.mode)).map_err(at)?;
    // Opened again: a node keeps the mode it was opened with, and an entry added to a folder
    // with no access list starts from that mode (a new folder's 0755 would let others in).
    let node = ctx_accounts::acl::Node::open(&f.path).map_err(at)?;
    for (g, r) in &f.entries {
        let who = Who::Group(gid_of(g)?);
        match r {
            plan::Reach::Pass => node.allow_passing(who).map_err(at)?,
            plan::Reach::Read | plan::Reach::Write => {
                let acc = if *r == plan::Reach::Read { sys::Access::Read } else { sys::Access::Write };
                if f.deep { grant(&f.path, who, Some(acc))? } else { node.set(who, Some(acc), false).map_err(at)? }
            }
        }
    }
    for u in &f.pass_users {
        node.allow_passing(Who::User(*u)).map_err(at)?;
    }
    // What's inside: the space's other groups come off (the folder itself is clean already).
    if f.deep {
        for g in &f.remove {
            if let Some(grp) = Machine.group(g) {
                grant(&f.path, Who::Group(grp.gid), None)?;
            }
        }
    }
    Ok(())
}

/// Carry out one step.
pub fn execute(_d: &Desired, s: &Step) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    match s {
        Step::Run { argv, .. } => {
            let v: Vec<&str> = argv.iter().map(String::as_str).collect();
            // Clearing an expiry reopens the account: not if a lock came after the plan.
            if let ["usermod", "--expiredate", "", name]
            | ["dscl", ".", "-delete", name, "AuthenticationAuthority", ";DisabledUser;"] = v.as_slice()
            {
                let name = name.trim_start_matches("/Users/");
                return sys::with_flock(&plan::opening(), || {
                    if plan::lock_path(name).exists() { Ok(()) } else { sys::run(&v).map(|_| ()) }
                })?;
            }
            sys::run(&v).map(|_| ())
        }
        Step::Folder(f) => folder(f),
        Step::Mkdir { path, uid, gid, mode, skel } => {
            // Made whole beside its place, then renamed in: a failure never leaves a half-made
            // folder at the path (which the next run would only re-own at the top).
            let name = path.file_name().ok_or("no folder name")?.to_string_lossy().into_owned();
            let tmp = path.with_file_name(format!(".{name}.ctx-fence-new"));
            if std::fs::symlink_metadata(&tmp).is_ok() {
                sys::run(&["rm", "-rf", "--one-file-system", "--", &tmp.display().to_string()])?;
            }
            std::fs::create_dir(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
            // The folder above may pass access entries on to what's made in it: they'd let others
            // into a private folder as soon as its access list is opened for anyone.
            let made = node(&tmp)?;
            for who in made.named().map_err(|e| format!("{}: {e}", tmp.display()))? {
                made.set(who, None, false).map_err(|e| format!("{}: {e}", tmp.display()))?;
            }
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
            if *skel && Path::new("/etc/skel").is_dir() {
                // Root copies into a folder only root may enter yet; then it's handed over.
                let to = format!("{}/", tmp.display());
                sys::run(&["cp", "-a", "--no-preserve=ownership", "/etc/skel/.", &to])?;
                sys::run(&["chown", "-R", "--no-dereference", &format!("{uid}:{gid}"), &tmp.display().to_string()])?;
            }
            fix(&tmp, *uid, *gid, *mode)?;
            // rename(2) refuses to replace anything but an empty folder; plan saw none here.
            std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
        }
        Step::Fix { path, uid, gid, mode } => fix(path, *uid, *gid, *mode),
        Step::Grant { path, who, access } => grant(path, *who, *access),
        Step::Connect { owner, home, drive } => connect(*owner, home, drive),
        Step::File { path, content, mode } => match content {
            None => match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{}: {e}", path.display())),
                _ => Ok(()),
            },
            Some(c) => sys::write_atomic(path, c.as_bytes(), *mode),
        },
        Step::Problem(m) | Step::Drift(m) => Err(format!("not a change: {m}")),
    }
}

/// Let exactly `drive` connect to the socket of `home`'s ctx server. The folder is made as the
/// owner if missing, so nothing root makes in a home it doesn't own can be steered by links. A
/// running server sees its folder change and listens anew, so its socket takes the new entries.
fn connect(owner: u32, home: &Path, drive: &[Who]) -> Result<(), String> {
    let folder = home.join(plan::CTX_DATA).join(plan::DRIVE);
    folder_of(owner, &folder)?;
    node(&folder)?.let_connect(drive).map_err(|e| format!("{}: {e}", folder.display()))?;
    for folder in plan::ways_in(home) {
        for who in drive {
            node(&folder)?.allow_passing(*who).map_err(|e| format!("{}: {e}", folder.display()))?;
        }
    }
    Ok(())
}

fn node(folder: &Path) -> Result<ctx_accounts::acl::Node, String> {
    ctx_accounts::acl::Node::open(folder).map_err(|e| format!("{}: {e}", folder.display()))
}

/// A private folder of `owner`'s in its own home, made as `owner` if it's missing.
fn folder_of(owner: u32, path: &Path) -> Result<(), String> {
    if Machine.stat(path).is_some() {
        return Ok(());
    }
    sys::as_account(owner, || {
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).recursive(true).create(path)
    })
    .map_err(|e| format!("making {} as uid {owner}: {e}", path.display()))
}

/// Owner and mode of a folder, refusing a link.
fn fix(path: &Path, uid: u32, gid: u32, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let st = Machine.stat(path).ok_or_else(|| format!("{} is gone", path.display()))?;
    if st.link {
        return Err(format!("{} is a link", path.display()));
    }
    std::os::unix::fs::lchown(path, Some(uid), Some(gid)).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Set an access list entry on `path` and everything inside, through descriptors, as each
/// file's owner (ctx-accounts does both).
pub fn grant(path: &Path, who: Who, access: Option<sys::Access>) -> Result<(), String> {
    let top = ctx_accounts::acl::Node::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let done = ctx_accounts::acl::apply_node(&top, who, access, &mut |_| {})
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !done.not_owned.is_empty() {
        sys::log(&format!("grant on {}: {} file(s) couldn't be changed", path.display(), done.not_owned.len()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taking_away_counts_whatever_else_is_added() {
        let s = |v: &[u32]| v.iter().copied().collect::<BTreeSet<u32>>();
        assert_eq!(differs(&s(&[1, 2]), &s(&[1, 2])), None);
        assert_eq!(differs(&s(&[1]), &s(&[1, 2])), Some(Differs::More));
        assert_eq!(differs(&s(&[1, 2]), &s(&[1])), Some(Differs::Less));
        assert_eq!(differs(&s(&[1]), &s(&[2, 3])), Some(Differs::Less));
        assert!(Some(Differs::Less) > Some(Differs::More) && Some(Differs::More) > None);
    }
}
