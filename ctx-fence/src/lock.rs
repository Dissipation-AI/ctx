//! `ctx-fence lock` and `unlock`: the kill switch. Needs nothing but the OS; a machine's own
//! steps (CTXOS: SSH keys, secrets, Paperclip) run after, through the hooks.

use crate::caller;
use crate::config::{self, Desired};
use crate::plan;
use crate::sys::{self, Fail, Res};
use std::time::{Duration, Instant};

pub fn lock(name: &str, reason: &str) -> Res<i32> {
    let who = caller::authority()?;
    who.may_stop(name)?;
    lock_as(name, reason, &who)
}

/// [`lock`] for a caller already checked.
pub fn lock_as(name: &str, reason: &str, who: &caller::Authority) -> Res<i32> {
    let (_, a) = Desired::load_one(&config::etc(), name).map_err(Fail::config)?;
    let started = Instant::now();
    // 1. The marker: whatever happens next, apply and launch treat it as locked.
    let when = sys::run(&["date", "-Iseconds"]).unwrap_or_default();
    let marker = format!("reason: {}\nby: {}\nat: {}\n", reason.replace('\n', " "), who.name(), when.trim());
    // From here every step runs even if one before it failed: a lock that stops halfway would
    // leave the account running. What failed is reported at the end.
    let mut failed = Vec::new();
    // 2. No new logins, by key or otherwise. Under OPENING, so an apply running now either
    // reopened before this (and is undone here) or sees the marker and doesn't.
    let closed = sys::with_flock(&plan::opening(), || -> Result<Vec<String>, String> {
        sys::write_atomic(&plan::lock_path(name), marker.as_bytes(), 0o644)?;
        let mut failed = Vec::new();
        if let Err(e) = closed_to_logins(name, true) {
            failed.push(format!("expiring the account: {e}"));
        }
        Ok(failed)
    });
    match closed {
        Ok(Ok(f)) => failed.extend(f),
        // No marker could be written: still stop everything below, and say so.
        Ok(Err(e)) | Err(e) => {
            sys::write_atomic(&plan::lock_path(name), marker.as_bytes(), 0o644)
                .unwrap_or_else(|e2| failed.push(format!("writing the lock marker: {e2}")));
            if let Err(e3) = closed_to_logins(name, true) {
                failed.push(format!("expiring the account: {e3}"));
            }
            failed.push(e);
        }
    }
    // 3. Everything it runs ends.
    let left = end_processes(name, a.uid);
    // 4. Its runtime folder goes.
    let run = crate::door::runtime_dir(name);
    if let Err(e) = remove_tree(&run) {
        failed.push(format!("removing {}: {e}", run.display()));
    }
    // 5. The machine's own steps.
    failed.extend(crate::hooks::run("lock", name));
    sys::log(&format!("lock {name} by {} ({reason}): {:?}", who.name(), started.elapsed()));
    if !left.is_empty() {
        failed.push(format!("processes {left:?} were still running after {:?}", started.elapsed()));
    }
    if !failed.is_empty() {
        sys::log(&format!("lock {name}: incomplete: {}", failed.join("; ")));
        return Err(Fail::failed(format!("{name} is marked locked (the door refuses it), but: {}", failed.join("; "))));
    }
    println!("Locked {name} in {} ms.", started.elapsed().as_millis());
    Ok(0)
}

pub fn unlock(name: &str) -> Res<i32> {
    let who = caller::authority()?;
    who.may_stop(name)?;
    // What someone else locked, someone else had a reason for.
    if let caller::Authority::Account(by) = &who
        && let Ok(m) = std::fs::read_to_string(plan::lock_path(name))
        && !m.lines().any(|l| l == format!("by: {}", by.name))
    {
        return Err(Fail::noperm(format!("{name} was locked by someone else, not by {}", by.name)));
    }
    let (_, a) = Desired::load_one(&config::etc(), name).map_err(Fail::config)?;
    if a.state != config::State::Active {
        return Err(Fail::failed(format!("{name} is fired; hire it again instead")));
    }
    match std::fs::remove_file(plan::lock_path(name)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(Fail::failed(e.to_string())),
        _ => {}
    }
    closed_to_logins(name, false).map_err(Fail::failed)?;
    let notes = crate::hooks::run("unlock", name);
    sys::log(&format!("unlock {name} by {}", who.name()));
    println!("Unlocked {name}. Nothing was restarted.");
    for n in notes {
        println!("{n}");
    }
    Ok(0)
}

/// End everything `name` (uid `uid`) runs: its sessions and user manager, then any process of the
/// uid left. What is still running after 1.5 s. Not the whole `user-<uid>.slice`: root's
/// `user-runtime-dir@<uid>` stop job runs there, and killing it leaves `/run/user/<uid>` mounted.
pub fn end_processes(name: &str, uid: u32) -> Vec<i32> {
    if cfg!(target_os = "linux") {
        let _ = sys::run(&["loginctl", "terminate-user", name]);
    }
    stop_all(uid, Duration::from_millis(1500))
}

/// Kill everything running as `uid` until nothing is left or `within` passes; what's left.
fn stop_all(uid: u32, within: Duration) -> Vec<i32> {
    let until = Instant::now() + within;
    loop {
        let pids = ctx_accounts::accounts::processes_of(uid);
        if pids.is_empty() || Instant::now() >= until {
            return pids;
        }
        for p in &pids {
            // SAFETY: kill by pid. A pid freed and reused within these 50 ms could name another
            // process; root sends only to pids just listed as this uid's.
            unsafe { libc::kill(*p, libc::SIGKILL) };
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Remove a folder of root's choosing (under /run/ctx-fence) and what's in it, without following
/// links: `rm` with `--one-file-system` never descends through one.
fn remove_tree(p: &std::path::Path) -> Result<(), String> {
    if std::fs::symlink_metadata(p).is_err() {
        return Ok(());
    }
    sys::run(&["rm", "-rf", "--one-file-system", "--", &p.display().to_string()]).map(|_| ())
}

/// Close (or open) the account to every way in that the OS checks: Linux expires it (PAM then
/// refuses su, sudo, ssh and cron), macOS disables it (`;DisabledUser;`, as `pwpolicy
/// -disableuser`). Root only.
pub fn closed_to_logins(name: &str, closed: bool) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        let rec = format!("/Users/{name}");
        let now = ctx_accounts::accounts::is_locked(name)
            .ok_or_else(|| format!("couldn't read whether {name} is disabled"))?;
        if now != closed {
            let op = if closed { "-append" } else { "-delete" };
            sys::run(&["dscl", ".", op, &rec, "AuthenticationAuthority", ";DisabledUser;"])?;
            let _ = sys::run(&["dscacheutil", "-flushcache"]);
        }
        Ok(())
    } else {
        sys::run(&["usermod", "--expiredate", if closed { "1" } else { "" }, name]).map(|_| ())
    }
}
