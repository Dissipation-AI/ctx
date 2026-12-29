//! `ctx-fence`: accounts for agents, services and people, kept in a git record, fenced by the
//! door. See ctx's SPEC.md, "Terminal, accounts, machine".

use ctx_fence::accounts::{self, Change, MakeArgs};
use ctx_fence::config::{self, GrantAccess, Kind, Limits};
use ctx_fence::sys::{self, Fail, Res};
use ctx_fence::{apply, caller, door, helper, lock, ls, pam, run, template};

const USAGE: &str = r##"ctx-fence: accounts for agents, services and people, and the door they start through.

  make agent "a" [like "t"] [called "Full name"] [from "folder"] [limited to 8G of memory and …]
        [to read|write space "s" | project "s/p"] [to merge project "s/p"] [in group "g"] …
                                                      also: make service "s", make person "p"
  make space "s"
  make project "s/p" [from repo "owner/name"] [scoped]
  remove agent "a"                                    its home is archived, never deleted
  lock agent "a" [because "reason"]                   unlock agent "a"
  allow agent "a" to read|write "/path" | space "s" | project "s/p"
  forbid agent "a" to read|write "/path" | space "s" | project "s/p"   (forbid … to write leaves read)
  allow|forbid agent "a" to join group "g"            a broker's, gpu, hire
  allow|forbid agent "a" to merge project "s/p"
  limit agent "a" to 8G of memory | 4G of swap | 50G of disk | 200 processes | cpu weight 100 | nothing
  rename agent "a" to "Full name"
  colour agent "a" "#3366ff"
  show agent "a"        list agents [as json]        list spaces
  apply [only "a" …] [as json]        check        apply dry run
  run in agent "a" "command" [with NAME=value …]      root's: start its work as at a login
  door | helper | pam-session                         (started by sshd, systemd and PAM)

  Accounts in the group hire may use these sentences too, for agents, and give only groups they
  are in themselves (spaces, projects and brokers are groups). An agent's home starts as the
  folder named with from: its instructions, programs and keys, read by whoever asks."##;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if sys::is_root() {
        // SAFETY: at the start, single-threaded. Everyone reads the record, whatever the umask of
        // the shell that sudo came from; what is private gets its mode where it is made.
        unsafe { libc::umask(0o022) };
    }
    let code = match dispatch(&args) {
        Ok(c) => c,
        Err(f) => {
            eprintln!("ctx-fence: {}", f.msg);
            f.code
        }
    };
    std::process::exit(code);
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

/// The group whose members have `project`'s shared branches advanced.
fn merge_group(project: &str) -> Res<String> {
    let (s, p) =
        config::split_project(project).ok_or_else(|| Fail::usage(format!("\"{project}\" isn't <space>/<project>")))?;
    Ok(config::project_merge_group(s, p))
}

/// What follows `make agent "a"`.
fn make_args(kind: Kind, words: &[String]) -> Res<(MakeArgs, Option<String>)> {
    let (n, mut rest) = subject(words)?;
    let mut m = MakeArgs { name: n, kind: Some(kind), ..Default::default() };
    let mut template = None;
    while let Some((w, more)) = rest.split_first() {
        // Up to the next clause.
        let clause = |ws: &[String]| {
            ws.iter().position(|w| ["like", "called", "from", "to", "in", "limited"].contains(&w.as_str()))
        };
        rest = match (w.as_str(), more) {
            ("like", [t, r @ ..]) => {
                m.like = Some(name(t)?);
                r
            }
            ("called", [f, r @ ..]) => {
                m.full_name = f.clone();
                r
            }
            ("from", [f, r @ ..]) => {
                template = Some(f.clone());
                r
            }
            ("to", [merge, p, target, r @ ..]) if merge == "merge" && p == "project" => {
                m.changes.push(Change::Group { group: merge_group(target)?, on: true });
                r
            }
            ("to", [access, what @ ..]) if access == "read" || access == "write" => {
                let n = if what.first().is_some_and(|w| w == "space" || w == "project") { 2 } else { 1 };
                let target = reach_target(what.get(..n).ok_or_else(usage)?)?;
                let access = if access == "read" { GrantAccess::Read } else { GrantAccess::Write };
                m.changes.push(Change::Reach { target, access: Some(access) });
                &what[n..]
            }
            ("in", [g, group, r @ ..]) if g == "group" => {
                m.changes.push(Change::Group { group: name(group)?, on: true });
                r
            }
            ("limited", [to, l @ ..]) if to == "to" => {
                let n = clause(l).unwrap_or(l.len());
                m.changes.push(Change::Limits(limits(&l[..n])?));
                &l[n..]
            }
            _ => return Err(usage()),
        };
    }
    Ok((m, template))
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
        ("merge", [w, p]) if w == "project" => Change::Group { group: merge_group(p)?, on },
        _ => return Err(usage()),
    };
    let _l = sys::exclusive()?;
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

/// Fill a new account's home from the folder named: read here (root, directly), or by whoever
/// asked, on standard input (through the helper).
fn fill(a: &config::Account, folder: &str) -> Result<(), String> {
    use std::os::fd::OwnedFd;
    let d = config::Desired::load(&config::etc())?;
    if std::env::var_os(helper::CALLER_ENV).is_some() {
        if folder != template::STREAMED {
            return Err("the helper doesn't read folders itself".into());
        }
        let from: OwnedFd =
            std::os::fd::AsFd::as_fd(&std::io::stdin()).try_clone_to_owned().map_err(|e| e.to_string())?;
        return template::fill(&d, a, from.into());
    }
    let (from, to) = std::io::pipe().map_err(|e| e.to_string())?;
    let mut sender = std::process::Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
        .args(["send-template", folder])
        .stdout(to)
        .spawn()
        .map_err(|e| e.to_string())?;
    let done = template::fill(&d, a, OwnedFd::from(from).into());
    let _ = sender.wait();
    done
}

fn dispatch(args: &[String]) -> Res<i32> {
    // ctx's spelling, `make agent named "b"`, means the same.
    let args: Vec<String> = args
        .iter()
        .enumerate()
        .filter(|(i, w)| {
            !(*w == "named"
                && *i > 0
                && matches!(args[i - 1].as_str(), "agent" | "service" | "person" | "space" | "project"))
        })
        .map(|(_, w)| w.clone())
        .collect();
    let args = args.as_slice();
    let Some(verb) = args.first() else { return Err(usage()) };
    // Not root: sentences that change things go through the helper, which asks the kernel
    // who's calling.
    if !sys::is_root() && helper::forwards(args) {
        // A template is read here, with the asker's own rights, and sent after the sentence.
        if let ["make", kind, ..] = args.iter().map(String::as_str).collect::<Vec<_>>()[..]
            && let Some(kind) = kind_word(kind)
            && let (_, Some(folder)) = make_args(kind, &args[1..])?
        {
            let mut sent = args.to_vec();
            let at = args.iter().rposition(|w| *w == folder).ok_or_else(usage)?;
            sent[at] = template::STREAMED.into();
            return helper::call(&sent, Some(std::path::Path::new(&folder)));
        }
        return helper::call(args, None);
    }
    let rest = &args[1..];
    match verb.as_str() {
        "make" => match rest {
            [w, s] if w == "space" => {
                let _l = sys::exclusive()?;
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
                let _l = sys::exclusive()?;
                accounts::project_new(target, repo, scoped)
            }
            [k, ..] if kind_word(k).is_some() => {
                let (m, from) = make_args(kind_word(k).unwrap_or(Kind::Agent), rest)?;
                let who = caller::authority()?;
                let lock = sys::exclusive()?;
                let a = accounts::make(&m, &who)?;
                if let Some(folder) = from {
                    // The asker sends it at its own pace: others don't wait for that.
                    drop(lock);
                    if let Err(e) = fill(&a, &folder) {
                        let _l = sys::exclusive()?;
                        accounts::unmake(&a.name, &who)?;
                        return Err(Fail::failed(format!("{} wasn't made: its template didn't unpack: {e}", a.name)));
                    }
                }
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
            let _l = sys::exclusive()?;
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
            let _l = sys::exclusive()?;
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
            let _l = sys::exclusive()?;
            accounts::change(&n, &Change::Limits(l))
        }
        "rename" => {
            let (n, more) = subject(rest)?;
            let [to, full] = more else { return Err(usage()) };
            if to != "to" {
                return Err(usage());
            }
            let _l = sys::exclusive()?;
            accounts::change(&n, &Change::FullName(full.clone()))
        }
        "colour" => {
            let (n, more) = subject(rest)?;
            let colour = match more {
                [c] if c == "default" => None,
                [c] => Some(c.clone()),
                _ => return Err(usage()),
            };
            let _l = sys::exclusive()?;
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
            [w, r#as, json] if w == "agents" && r#as == "as" && json == "json" => ls::json(),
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
            o.caller = caller::authority()?.name();
            let _l = sys::exclusive()?;
            apply::apply(&o)
        }
        "run" => match rest {
            [w, k, n, command, more @ ..] if w == "in" && kind_word(k).is_some() => {
                let env = match more {
                    [] => &[],
                    [w, env @ ..] if w == "with" => env,
                    _ => return Err(usage()),
                };
                let pair =
                    |e: &String| e.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).ok_or_else(usage);
                run::run(&name(n)?, command, env.iter().map(pair).collect::<Res<_>>()?)
            }
            _ => Err(usage()),
        },
        // The other end of `fill`, in a process of its own.
        "send-template" => match rest {
            [folder] => template::send(std::path::Path::new(folder), std::io::stdout())
                .map(|()| 0)
                .map_err(|e| Fail::failed(e.to_string())),
            _ => Err(usage()),
        },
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_agent_is_described_in_one_sentence() {
        let words = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let make = |s: &str| make_args(Kind::Agent, &words(s));
        let (m, from) = make(
            "agent a like b called c from /t to read space s to write project s/p to merge project s/p in group gpu \
             limited to 8G of memory and cpu weight 50 and 200 processes in group mail",
        )
        .unwrap();
        assert_eq!((m.name.as_str(), m.like.as_deref(), m.full_name.as_str()), ("a", Some("b"), "c"));
        assert_eq!(from.as_deref(), Some("/t"));
        let join = |g: &str| Change::Group { group: g.into(), on: true };
        let reach = |t: &str, a| Change::Reach { target: t.into(), access: Some(a) };
        let l = Limits { memory: Some("8G".into()), cpu_weight: Some(50), tasks: Some(200), ..Default::default() };
        assert_eq!(
            m.changes,
            [
                reach("s", GrantAccess::Read),
                reach("s/p", GrantAccess::Write),
                join("p-s-p-m"),
                join("gpu"),
                Change::Limits(l),
                join("mail"),
            ]
        );
        for bad in
            ["agent a to", "agent a to read", "agent a to read space", "agent a in", "agent a limited to", "agent a x"]
        {
            assert!(make(bad).is_err(), "{bad}");
        }
    }
}
