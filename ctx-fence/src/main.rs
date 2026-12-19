//! `ctx-fence`: accounts for agents, services and people, kept in a git record, fenced by the
//! door. See ctx's SPEC.md, "Terminal, accounts, machine".

mod accounts;
mod apply;
mod caller;
mod config;
mod door;
mod helper;
mod hooks;
mod lock;
mod ls;
mod pam;
mod plan;
mod sys;

use accounts::{Change, MakeArgs};
use config::{GrantAccess, Kind, Limits};
use sys::{Fail, Res};

const USAGE: &str = r##"ctx-fence: accounts for agents, services and people, and the door they start through.

  make agent "a" [like "t"] [called "Full name"]      also: make service "s", make person "p"
  make space "s"
  make project "s/p" [from repo "owner/name"] [scoped]
  remove agent "a"                                    its home is archived, never deleted
  lock agent "a" [because "reason"]                   unlock agent "a"
  allow agent "a" to read|write "/path" | space "s" | project "s/p"
  forbid agent "a" to read|write "/path" | space "s" | project "s/p"   (forbid … to write leaves read)
  allow|forbid agent "a" to join group "g"
  allow|forbid agent "a" to manage "namespace"         only you give namespaces
  allow|forbid agent "a" to maintain service "s"
  allow|forbid agent "a" to observe agent "b"         or "namespace/*"
  limit agent "a" to 8G of memory | 4G of swap | 50G of disk | 200 processes | cpu weight 100 | nothing
  rename agent "a" to "Full name"
  colour agent "a" "#3366ff"
  show agent "a"        list agents        list spaces
  apply [only "a" …] [as json]        check        apply dry run
  door | helper | pam-session        (started by sshd, systemd and PAM)"##;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match dispatch(&args) {
        Ok(c) => c,
        Err(f) => {
            eprintln!("ctx-fence: {}", f.msg);
            f.code
        }
    };
    std::process::exit(code);
}

/// One machine-wide lock for sentences that change things: two makes can't take the same uid,
/// and an apply never runs beside a remove. `lock` doesn't wait for it: the kill switch is
/// never late.
fn exclusive() -> Res<std::fs::File> {
    use std::os::fd::AsRawFd;
    let _ = std::fs::create_dir_all("/run/ctx-fence");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/run/ctx-fence/ctx-fence.lock")
        .map_err(|e| Fail::failed(format!("/run/ctx-fence/ctx-fence.lock: {e}")))?;
    // SAFETY: flock on a descriptor we hold; released when the file closes at exit.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(Fail::failed("couldn't take /run/ctx-fence/ctx-fence.lock"));
    }
    Ok(f)
}

fn usage() -> Fail {
    Fail::usage(USAGE)
}

fn name(s: &str) -> Res<String> {
    if config::valid_name(s) { Ok(s.to_string()) } else { Err(Fail::usage(format!("\"{s}\" isn't an account name"))) }
}

fn kind_word(w: &str) -> Option<Kind> {
    match w {
        "agent" => Some(Kind::Agent),
        "service" => Some(Kind::Service),
        "person" => Some(Kind::Human),
        _ => None,
    }
}

/// `agent "a"` (or service, person) at the front of `words`: the name, and what follows.
fn subject(words: &[String]) -> Res<(String, &[String])> {
    match words {
        [k, n, rest @ ..] if kind_word(k).is_some() => Ok((name(n)?, rest)),
        _ => Err(usage()),
    }
}

/// `"/path"`, `space "s"` or `project "s/p"`, as `change`'s target.
fn reach_target(words: &[String]) -> Res<String> {
    match words {
        [p] if p.starts_with('/') => Ok(p.clone()),
        [w, s] if w == "space" => Ok(s.clone()),
        [w, p] if w == "project" && p.contains('/') => Ok(p.clone()),
        _ => Err(usage()),
    }
}

/// `allow …` (on) or `forbid …` (off).
fn permission(words: &[String], on: bool) -> Res<i32> {
    let (who, rest) = subject(words)?;
    let [to, verb, what @ ..] = rest else { return Err(usage()) };
    if to != "to" {
        return Err(usage());
    }
    let c = match (verb.as_str(), what) {
        ("read" | "write", _) => {
            let target = reach_target(what)?;
            let access = match (on, verb.as_str()) {
                (true, "read") => Some(GrantAccess::Read),
                (true, _) => Some(GrantAccess::Write),
                (false, "write") => Some(GrantAccess::Read),
                (false, _) => None,
            };
            Change::Reach { target, access }
        }
        ("join", [g, group]) if g == "group" => Change::Group { group: name(group)?, on },
        ("manage", [ns]) => Change::Manages { namespace: ns.clone(), on },
        ("maintain", [k, s]) if k == "service" => Change::Maintains { service: name(s)?, on },
        ("observe", [k, b]) if kind_word(k).is_some() => Change::Observes { target: name(b)?, on },
        ("observe", [ns]) if ns.ends_with("/*") => Change::Observes { target: ns.clone(), on },
        _ => return Err(usage()),
    };
    let _l = exclusive()?;
    accounts::change(&who, &c)
}

/// `8G of memory`, `200 processes`, `cpu weight 100`, `nothing`; several joined by `and`.
fn limits(words: &[String]) -> Res<Limits> {
    let mut l = Limits::default();
    if words == ["nothing"] {
        return Ok(l);
    }
    for part in words.split(|w| w == "and") {
        match part {
            [size, of, what] if of == "of" => {
                config::bytes(size).ok_or_else(|| Fail::usage(format!("\"{size}\" isn't a size (say 8G or 512M)")))?;
                match what.as_str() {
                    "memory" => l.memory = Some(size.clone()),
                    "swap" => l.swap = Some(size.clone()),
                    "disk" => l.disk = Some(size.clone()),
                    _ => return Err(usage()),
                }
            }
            [n, p] if p == "processes" => l.tasks = Some(n.parse().map_err(|_| usage())?),
            [c, w, n] if c == "cpu" && w == "weight" => l.cpu_weight = Some(n.parse().map_err(|_| usage())?),
            _ => return Err(usage()),
        }
    }
    Ok(l)
}

fn dispatch(args: &[String]) -> Res<i32> {
    let Some(verb) = args.first() else { return Err(usage()) };
    // Not root: sentences that change things go through the helper, which asks the kernel
    // who's calling.
    if !sys::is_root() && helper::forwards(args) {
        return helper::call(args);
    }
    let rest = &args[1..];
    match verb.as_str() {
        "make" => match rest {
            [w, s] if w == "space" => {
                let _l = exclusive()?;
                accounts::space_new(&name(s)?)
            }
            [w, target, flags @ ..] if w == "project" => {
                let (mut repo, mut scoped) = (None, false);
                let mut it = flags.iter();
                while let Some(f) = it.next() {
                    match f.as_str() {
                        "scoped" => scoped = true,
                        "from" if it.next().is_some_and(|r| r == "repo") => {
                            repo = Some(it.next().ok_or_else(usage)?.clone())
                        }
                        _ => return Err(usage()),
                    }
                }
                let _l = exclusive()?;
                accounts::project_new(target, repo, scoped)
            }
            [k, ..] if kind_word(k).is_some() => {
                let (n, more) = subject(rest)?;
                let mut m = MakeArgs { name: n, kind: kind_word(k), ..Default::default() };
                let mut it = more.iter();
                while let Some(w) = it.next() {
                    match w.as_str() {
                        "like" => m.like = Some(name(it.next().ok_or_else(usage)?)?),
                        "called" => m.full_name = it.next().ok_or_else(usage)?.clone(),
                        _ => return Err(usage()),
                    }
                }
                let who = caller::authority()?;
                let _l = exclusive()?;
                let a = accounts::make(&m, &who)?;
                println!("Made {} (uid {}).", a.name, a.uid);
                Ok(0)
            }
            _ => Err(usage()),
        },
        "remove" => {
            let (n, more) = subject(rest)?;
            if !more.is_empty() {
                return Err(usage());
            }
            let _l = exclusive()?;
            accounts::remove(&n)
        }
        "lock" => {
            let (n, more) = subject(rest)?;
            let reason = match more {
                [] => "locked".to_string(),
                [b, r] if b == "because" => r.clone(),
                _ => return Err(usage()),
            };
            lock::lock(&n, &reason)
        }
        "unlock" => {
            let (n, more) = subject(rest)?;
            if !more.is_empty() {
                return Err(usage());
            }
            let _l = exclusive()?;
            lock::unlock(&n)
        }
        "allow" => permission(rest, true),
        "forbid" => permission(rest, false),
        "limit" => {
            let (n, more) = subject(rest)?;
            let [to, l @ ..] = more else { return Err(usage()) };
            if to != "to" {
                return Err(usage());
            }
            let l = limits(l)?;
            let _l = exclusive()?;
            accounts::change(&n, &Change::Limits(l))
        }
        "rename" => {
            let (n, more) = subject(rest)?;
            let [to, full] = more else { return Err(usage()) };
            if to != "to" {
                return Err(usage());
            }
            let _l = exclusive()?;
            accounts::change(&n, &Change::FullName(full.clone()))
        }
        "colour" => {
            let (n, more) = subject(rest)?;
            let colour = match more {
                [c] if c == "default" => None,
                [c] => Some(c.clone()),
                _ => return Err(usage()),
            };
            let _l = exclusive()?;
            accounts::change(&n, &Change::Colour(colour))
        }
        "show" => {
            let (n, more) = subject(rest)?;
            if !more.is_empty() {
                return Err(usage());
            }
            ls::ls(Some(&n))
        }
        "list" => match rest {
            [w] if w == "agents" || w == "accounts" => ls::ls(None),
            [w] if w == "spaces" => ls::spaces(),
            _ => Err(usage()),
        },
        "apply" | "check" => {
            let mut o = apply::Options {
                check: verb == "check",
                dry_run: false,
                json: false,
                only: Vec::new(),
                caller: String::new(),
            };
            let mut it = rest.iter().peekable();
            while let Some(w) = it.next() {
                match w.as_str() {
                    "dry" if it.next().is_some_and(|r| r == "run") => o.dry_run = true,
                    "as" if it.next().is_some_and(|j| j == "json") => o.json = true,
                    "only" => {
                        while let Some(n) = it.peek().filter(|n| !["as", "dry"].contains(&n.as_str())) {
                            o.only.push(name(n)?);
                            it.next();
                        }
                    }
                    _ => return Err(usage()),
                }
            }
            let _l = exclusive()?;
            o.caller = caller::authority()?.name();
            apply::apply(&o)
        }
        "door" => door::ssh(),
        "helper" => helper::serve(),
        "pam-session" => pam::session(),
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            Ok(0)
        }
        other => Err(Fail::usage(format!("unknown sentence \"{other} …\"\n{USAGE}"))),
    }
}
