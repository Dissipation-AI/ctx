//! `ctx-fence show` and `list`: what is true now, read from the OS (the files say what should be).

use crate::config::{self, Account, Desired, GrantAccess, Kind, State};
use crate::plan;
use crate::sys::{self, Access, Fail, Machine, Observe, Res, Who};

fn state_of(a: &Account) -> &'static str {
    if a.state == State::Fired {
        "fired"
    } else if plan::lock_path(&a.name).exists() {
        "locked"
    } else {
        "active"
    }
}

fn kind(k: Kind) -> &'static str {
    match k {
        Kind::Agent => "agent",
        Kind::Service => "service",
        Kind::Human => "human",
    }
}

/// Whether `me` may see account `a` in full: root and the machine's owner see every account, a PM
/// its namespaces, others themselves.
fn sees(d: &Desired, me: &str, a: &Account) -> bool {
    sys::is_root()
        || me == d.machine.owner
        || a.name == me
        || d.accounts.get(me).is_some_and(|m| m.manages_name(&a.name))
}

/// The access an account's grant asks for, and whether the OS still has it.
fn grant_now(a: &Account, g: &config::Grant) -> (Option<Access>, bool) {
    let want = if g.access == GrantAccess::Read { Access::Read } else { Access::Write };
    let have = Machine.grant_of(&g.path, Who::User(a.uid));
    (have, have == Some(want))
}

/// The accounts the caller may see in full, for programs (CTX.app's Agents panel).
pub fn json() -> Res<i32> {
    let d = Desired::load(&config::etc()).map_err(Fail::config)?;
    let me = crate::caller::login_name();
    let agents: Vec<_> = d
        .accounts
        .values()
        .filter(|a| a.state != State::Fired && sees(&d, &me, a))
        .map(|a| describe(&d, a, Machine.user(&a.name)))
        .collect();
    println!("{}", serde_json::json!({ "schema": 1, "agents": agents }));
    Ok(0)
}

fn describe(d: &Desired, a: &Account, user: Option<sys::User>) -> serde_json::Value {
    let l = a.limits.or(&d.machine.defaults.limits);
    let mut warnings = Vec::new();
    if user.is_none() {
        warnings.push("The account is missing. Run: ctx-fence apply".to_string());
    }
    let grants: Vec<_> = a
        .grants
        .iter()
        .map(|g| {
            let holds = grant_now(a, g).1;
            if !holds {
                warnings.push(format!("It no longer has the access it was given to {}.", g.path.display()));
            }
            serde_json::json!({ "path": g.path, "write": g.access == GrantAccess::Write, "holds": holds })
        })
        .collect();
    let observers: Vec<&str> = d
        .accounts
        .values()
        .filter(|o| o.state == State::Active && o.name != a.name && o.observes_name(&a.name))
        .map(|o| o.name.as_str())
        .collect();
    serde_json::json!({
        "name": a.name,
        "kind": a.kind,
        "full_name": a.full_name,
        "uid": a.uid,
        "home": user.map_or_else(|| d.machine.home_root.join(&a.name), |u| u.home),
        "state": state_of(a),
        "colour": a.colour,
        "limits": {
            "memory": l.memory, "swap": l.swap, "disk": l.disk,
            "processes": l.tasks, "cpu_weight": l.cpu_weight,
        },
        "grants": grants,
        "spaces": a.spaces,
        "projects": a.projects,
        "manages": a.manages,
        "observers": observers,
        "warnings": warnings,
    })
}

/// Every account, or one by name.
pub fn ls(target: Option<&str>) -> Res<i32> {
    let d = Desired::load(&config::etc()).map_err(Fail::config)?;
    let me = crate::caller::login_name();
    let mine = d.accounts.get(&me);
    let full = |a: &Account| sees(&d, &me, a);
    let shares_space = |a: &Account| mine.is_some_and(|m| a.spaces.keys().any(|s| m.spaces.contains_key(s)));
    match target {
        None => {
            println!(
                "{:<20} {:<8} {:>6} {:<7} {:<16} {:<10} MEMORY",
                "NAME", "KIND", "UID", "STATE", "SPACES", "PM OF"
            );
            for a in d.accounts.values() {
                if full(a) {
                    let mem = a.limits.or(&d.machine.defaults.limits).memory.unwrap_or_else(|| "-".into());
                    println!(
                        "{:<20} {:<8} {:>6} {:<7} {:<16} {:<10} {}",
                        a.name,
                        kind(a.kind),
                        a.uid,
                        state_of(a),
                        spaces_text(a),
                        a.manages.join(","),
                        mem
                    );
                } else if shares_space(a) {
                    println!("{:<20} {:<8}", a.name, kind(a.kind));
                }
            }
            Ok(0)
        }
        Some(name) => {
            let a = d.accounts.get(name).ok_or_else(|| Fail::usage(format!("there's no {name}")))?;
            if !full(a) {
                return Err(Fail::noperm(format!("{me} may see only its own account and its namespaces")));
            }
            for line in detail(&d, a) {
                println!("{line}");
            }
            Ok(0)
        }
    }
}

/// `nng:w,ctx:r`
fn spaces_text(a: &Account) -> String {
    let w = |acc: &GrantAccess| if *acc == GrantAccess::Write { "w" } else { "r" };
    let v: Vec<String> = a
        .spaces
        .iter()
        .map(|(s, acc)| format!("{s}:{}", w(acc)))
        .chain(a.projects.iter().map(|(p, acc)| format!("{p}:{}", w(acc))))
        .collect();
    if v.is_empty() { "-".into() } else { v.join(",") }
}

/// Every space and project the caller reaches (root: all), and who reads,
/// and writes what.
pub fn spaces() -> Res<i32> {
    let d = Desired::load(&config::etc()).map_err(Fail::config)?;
    let me = crate::caller::login_name();
    let mine = d.accounts.get(&me);
    let root = sys::is_root();
    let active: Vec<&Account> = d.accounts.values().filter(|a| a.state == State::Active).collect();
    let names = |f: &dyn Fn(&Account) -> bool| -> String {
        let v: Vec<&str> = active.iter().filter(|a| f(a)).map(|a| a.name.as_str()).collect();
        if v.is_empty() { "-".into() } else { v.join(", ") }
    };
    for s in d.spaces.values() {
        let sees_space = root || mine.is_some_and(|m| m.space_access(&s.name).is_some());
        let projects: Vec<(&String, &config::Project)> = s
            .projects
            .iter()
            .filter(|(p, _)| root || mine.is_some_and(|m| m.project_access(&d.spaces, &s.name, p).is_some()))
            .collect();
        if !sees_space && projects.is_empty() {
            continue;
        }
        println!("{}  {}", s.name, d.machine.spaces_root.join(&s.name).display());
        if sees_space {
            println!("  writes: {}", names(&|a| a.space_access(&s.name) == Some(GrantAccess::Write)));
            println!("  reads:  {}", names(&|a| a.space_access(&s.name) == Some(GrantAccess::Read)));
        }
        for (p, proj) in projects {
            println!(
                "  {}/{p}{}{}",
                s.name,
                if proj.scoped { "  (scoped)" } else { "" },
                proj.repo.as_deref().map(|r| format!("  github.com/{r}")).unwrap_or_default()
            );
            let acc = |a: &Account| a.project_access(&d.spaces, &s.name, p);
            println!("    writes: {}", names(&|a| acc(a) == Some(GrantAccess::Write)));
            println!("    reads:  {}", names(&|a| acc(a) == Some(GrantAccess::Read)));
        }
    }
    Ok(0)
}

/// Everything about one account, each fact read from the OS.
pub fn detail(d: &Desired, a: &Account) -> Vec<String> {
    let mut out = Vec::new();
    let user = Machine.user(&a.name);
    out.push(format!("{} ({}, {}), uid {} in its file", a.name, kind(a.kind), state_of(a), a.uid));
    match &user {
        None if a.state == State::Fired => out.push("  account: removed".into()),
        None => out.push("  account: MISSING (run sudo ctx-fence apply)".into()),
        Some(u) => {
            out.push(format!("  account: uid {} gid {}, home {}, shell {}", u.uid, u.gid, u.home.display(), u.shell));
            let have = Machine.groups_of(&a.name);
            let want = plan::wanted_groups(a, &d.spaces);
            out.push(format!(
                "  groups: {}{}",
                have.iter().cloned().collect::<Vec<_>>().join(", "),
                if have == want || a.kind == Kind::Human {
                    String::new()
                } else {
                    format!("  (file says {})", want.into_iter().collect::<Vec<_>>().join(", "))
                }
            ));
        }
    }
    if let Ok(m) = std::fs::read_to_string(plan::lock_path(&a.name)) {
        out.push(format!("  locked: {}", m.lines().collect::<Vec<_>>().join("; ")));
    }
    for g in &a.grants {
        let (have, holds) = grant_now(a, g);
        out.push(format!(
            "  grant {} {:?}: {}",
            g.path.display(),
            g.access,
            if holds { "holds".to_string() } else { format!("NO LONGER HOLDS (now {have:?})") }
        ));
    }
    out.push(format!("  spaces and projects: {}", spaces_text(a)));
    if !a.manages.is_empty() {
        out.push(format!("  manages: {}", a.manages.join(", ")));
    }
    if !a.maintains.is_empty() {
        out.push(format!("  maintains: {}", a.maintains.join(", ")));
    }
    if !a.observes.is_empty() {
        out.push(format!("  observes: {}", a.observes.join(", ")));
    }
    let unit = format!("user-{}.slice", a.uid);
    if let Ok(s) = sys::run(&[
        "systemctl",
        "show",
        "-p",
        "MemoryMax,MemoryHigh,CPUWeight,TasksMax,MemoryCurrent,TasksCurrent",
        &unit,
    ]) {
        out.push(format!("  slice: {}", s.lines().collect::<Vec<_>>().join(", ")));
    }
    if let Some(u) = &user {
        let gpu = std::path::Path::new("/dev/nvidia0");
        // Asking as the account takes root (the check becomes it); others don't see this line.
        if gpu.exists() && crate::sys::is_root() {
            out.push(format!(
                "  gpu: {}",
                if crate::accounts::may_access(u, gpu, true) {
                    "may open /dev/nvidia0"
                } else {
                    "no access to /dev/nvidia0"
                }
            ));
        }
    }
    let _ = d;
    out
}
