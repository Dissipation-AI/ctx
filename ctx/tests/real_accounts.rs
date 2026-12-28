//! "An account's tabs live only in its own server" (SPEC phase 15), end to end with real accounts:
//! the installed ctx and ctx-fence (scripts/install.sh), two throwaway agents, and your own server
//! in a CTX_HOME, so your tabs stay out of it. It makes and removes accounts, so it runs only when
//! `CTX_REAL_ACCOUNTS=1` and sudo needs no password (CI's runners).
//!
//! `CTX_REAL_ACCOUNTS=a,b` uses two agents the machine already has instead, and leaves them there.

mod common;
use common::Server;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const CTX: &str = if cfg!(target_os = "macos") { "/usr/local/bin/ctx" } else { "ctx" };

/// Each path in its arguments, and what the OS says to connecting to it.
const CONNECT: &str = r#"
import errno, socket, sys
for p in sys.argv[1:]:
    s = socket.socket(socket.AF_UNIX)
    try:
        s.connect(p)
        print("CONNECTED", p)
    except OSError as e:
        print(errno.errorcode[e.errno], p)
"#;

fn run(program: &str, args: &[&str]) -> (String, bool) {
    let o = Command::new(program).args(args).output().unwrap();
    let text = String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr);
    (text, o.status.success())
}

/// A ctx-fence sentence that has to work.
fn fence(args: &[&str]) -> String {
    let (said, ok) = run("sudo", &[&["-n", "ctx-fence"], args].concat());
    assert!(ok, "ctx-fence {args:?}: {said}");
    said
}

fn me() -> String {
    run("id", &["-un"]).0.trim().to_string()
}

fn wait_for(f: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

/// The throwaway agents, removed at the end however the test goes.
struct Agents {
    names: Vec<String>,
    made: bool,
}

impl Drop for Agents {
    fn drop(&mut self) {
        for n in self.names.iter().filter(|_| self.made) {
            let (said, ok) = run("sudo", &["-n", "ctx-fence", "remove", "agent", n]);
            if !ok {
                eprintln!("{n} wasn't removed: {said}");
            }
        }
    }
}

/// A tab of an agent's, for running commands as it.
struct Tab<'a> {
    s: &'a Server,
    agent: &'a str,
    number: String,
}

impl Tab<'_> {
    fn open<'a>(s: &'a Server, agent: &'a str) -> Tab<'a> {
        let o = s.ctx(&["switch", "to", "agent", agent]);
        if o.code != 0 {
            let look = format!(
                "d=~{agent}; c=\"$d/Library/Application Support/ctx\"; id; ls -lda / $(dirname $d); \
                 for f in \"$d\" \"$d/Library\" \"$d/Library/Application Support\" \"$c\" \"$c\"/drive \"$c\"/view \"$c\"/*/*.sock; do \
                 ls -lde \"$f\" 2>/dev/null || {{ ls -ld \"$f\"; getfacl -cp \"$f\"; }}; done; cat \"$c/server.log\"; \
                 command -v journalctl >/dev/null && journalctl -n 60 --no-pager | grep -iE 'ctx|denied'"
            );
            eprintln!("{}{}\n{}", o.stdout, o.stderr, run("sudo", &["-n", "bash", "-c", &look]).0);
        }
        let o = o.ok().stdout.clone();
        assert!(o.contains(&format!("of agent \"{agent}\"")), "{o}");
        Tab { s, agent, number: o.split_whitespace().nth(2).unwrap().to_string() }
    }

    /// What `command` prints, typed into this tab by you.
    fn run(&self, command: &str) -> String {
        let o = self.s.ctx(&["run", "in", "tab", &self.number, "of", "agent", self.agent, command]);
        o.stdout + &o.stderr
    }

    /// A ctx sentence said by the agent.
    fn ctx(&self, sentence: &str) -> String {
        self.run(&format!("{CTX} {sentence}; echo \"exit $?\""))
    }

    /// A sentence of the agent's that has to be refused.
    fn refused(&self, sentence: &str) -> String {
        let o = self.ctx(sentence);
        assert!(!o.contains("exit 0") && o.contains("exit "), "{}: {sentence}: {o}", self.agent);
        o
    }
}

#[test]
fn an_accounts_tabs_live_only_in_its_own_server() {
    let asked = std::env::var("CTX_REAL_ACCOUNTS").unwrap_or_default();
    if asked.is_empty() || !run("sudo", &["-n", "true"]).1 {
        eprintln!("CTX_REAL_ACCOUNTS isn't set or sudo asks for a password; skipping");
        return;
    }
    let tag = std::process::id() % 100000;
    let made = asked == "1";
    let names = if made {
        vec![format!("ctxt-a{tag}"), format!("ctxt-b{tag}")]
    } else {
        asked.split(',').map(str::to_string).collect()
    };
    let agents = Agents { names, made };
    let (a, b) = (agents.names[0].as_str(), agents.names[1].as_str());
    if made {
        for n in [a, b] {
            eprintln!("{}", fence(&["make", "agent", n]));
        }
    }

    // Your server's folder is one anybody can enter, so what refuses an agent is the sockets' own
    // permissions and not a closed folder on the way. (On Linux an agent has a /tmp of its own.)
    let parent = if cfg!(target_os = "macos") { "/private/tmp" } else { "/var/lib" };
    let open_dir = PathBuf::from(format!("{parent}/ctx-real-{tag}"));
    let made_dir = run("sudo", &["-n", "install", "-d", "-o", &me(), open_dir.to_str().unwrap()]);
    assert!(made_dir.1, "{}", made_dir.0);
    std::fs::set_permissions(&open_dir, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // SAFETY: the only test in this file; nothing else reads the environment concurrently.
    unsafe { std::env::set_var("TMPDIR", &open_dir) };
    let mut s = Server::start_with("r", &[("CTX_ACCOUNTS", &format!("{a},{b}"))]);
    s.ctx(&["open", "tab", "named", "Mine", "at", "/tmp"]).ok();
    s.ctx(&["run", "in", "Mine", "echo my-secret-$((40+2))"]).ok();

    // The same numbers in three servers, never confused.
    let (ta, tb) = (Tab::open(&s, a), Tab::open(&s, b));
    eprintln!("tabs: a's {}, b's {}", ta.number, tb.number);
    assert_eq!(ta.run("id -un").trim(), a);
    assert_eq!(tb.run("id -un").trim(), b);
    ta.run("echo marker-of-a");
    tb.run("echo marker-of-b");
    let list = s.ctx(&["list", "tabs"]).ok().stdout.clone();
    assert!(list.contains("\"Mine\""), "{list}");
    for n in [a, b] {
        assert!(list.contains(&format!("of agent \"{n}\"")), "{list}");
    }
    let read = |t: &Tab| s.ctx(&["read", "tab", &t.number, "of", "agent", t.agent]).ok().stdout.clone();
    assert!(read(&ta).contains("marker-of-a") && !read(&ta).contains("marker-of-b"));
    assert!(read(&tb).contains("marker-of-b") && !read(&tb).contains("marker-of-a"));
    let mine = s.ctx(&["run", "in", "Mine", "id -un"]).ok().stdout.clone();
    assert_eq!(mine.trim(), me());
    let found = s.ctx(&["find", "marker-of-"]).ok().stdout.clone();
    assert!(found.contains(&format!("of agent \"{a}\"")) && found.contains(&format!("of agent \"{b}\"")), "{found}");

    // An agent against you: every socket of your servers, this one and the real one, refuses it with
    // the OS's own error.
    let connect = |from: &Tab, paths: &[PathBuf]| {
        let paths: String = paths.iter().map(|p| format!(" '{}'", p.display())).collect();
        // Inline: an agent's fence may keep it from reading a file there.
        let script: String = CONNECT.bytes().map(|b| format!("{b:02x}")).collect();
        from.run(&format!("python3 -c 'exec(bytes.fromhex(\"{script}\"))'{paths}"))
    };
    let mut yours = Vec::new();
    find_sockets(&s.dir, &mut yours);
    assert!(yours.iter().any(|p| p.ends_with("server.sock")), "{yours:?}");
    assert!(yours.iter().any(|p| p.ends_with("drive.sock")), "{yours:?}");
    let o = connect(&ta, &yours);
    eprintln!("{a} connecting to your sockets:\n{o}");
    assert_eq!(o.matches("EACCES").count(), yours.len(), "{o}");
    // And through ctx itself: pointed at your folder it finds nothing to talk to.
    let o = ta.run(&format!("CTX_HOME='{}' {CTX} list tabs; echo \"exit $?\"", s.dir.display()));
    eprintln!("{a} using your CTX_HOME: {o}");
    assert!(!o.contains("Mine") && !o.contains("exit 0"), "{o}");
    let you = me();
    for theirs in [
        format!("read tab 1 of agent {you}"),
        format!("run in tab 1 of agent {you} 'id -un'"),
        format!("type 'touch /tmp/typed' into tab 1 of agent {you} then press enter"),
        format!("press ctrl-c in tab 1 of agent {you}"),
        format!("close tab 1 of agent {you} without asking"),
        format!("open tab of agent {you}"),
    ] {
        let o = ta.refused(&theirs);
        eprintln!("{a}: ctx {theirs}: {}", o.lines().next().unwrap_or_default());
    }
    let o = ta.ctx("list tabs");
    assert!(!o.contains("Mine") && !o.contains(b), "{o}");
    let o = ta.ctx("find my-secret-42");
    assert!(!o.contains("Mine"), "{o}");

    // An agent against another agent: the same.
    let home = |n: &str| PathBuf::from(run("sh", &["-c", &format!("eval echo ~{n}")]).0.trim());
    let data = home(b).join("Library/Application Support/ctx");
    let theirs = [data.join("drive/drive.sock"), data.join("view/view.sock")];
    let o = connect(&ta, &theirs);
    assert_eq!(o.matches("EACCES").count(), 2, "{o}");
    let on_b = |what: &str| format!("{what} tab {} of agent {b}", tb.number);
    ta.refused(&on_b("read"));

    // Observing: it reads, and can't type.
    // (A change to what an account reaches ends what it was running, so its tab is opened again.)
    fence(&["allow", "agent", a, "to", "observe", "agent", b]);
    let ta = Tab::open(&s, a);
    assert!(wait_for(|| ta.ctx(&on_b("read")).contains("marker-of-b")), "{}", ta.ctx(&on_b("read")));
    assert!(ta.ctx("list tabs").contains(&format!("of agent \"{b}\"")), "{}", ta.ctx("list tabs"));
    let o = connect(&ta, &theirs);
    assert!(o.contains("EACCES") && o.contains("CONNECTED") && o.find("EACCES") < o.find("CONNECTED"), "{o}");
    let typing = format!("run in tab {} of agent {b} 'touch /tmp/typed-by-a'", tb.number);
    let o = ta.refused(&typing);
    eprintln!("an observer typing: {}", o.lines().next().unwrap_or_default());
    ta.refused(&format!("{} without asking", on_b("close")));
    ta.refused(&format!("open tab of agent {b}"));
    // One way only.
    tb.refused(&format!("read tab {} of agent {a}", ta.number));

    // Administering: both.
    fence(&["allow", "agent", a, "to", "write", home(b).to_str().unwrap()]);
    let ta = Tab::open(&s, a);
    let typing = format!("run in tab {} of agent {b} 'id -un'", tb.number);
    assert!(wait_for(|| ta.ctx(&typing).lines().any(|l| l == b)), "{}", ta.ctx(&typing));
    assert!(ta.ctx(&on_b("read")).contains("marker-of-b"));

    // Taken back, both ways, for a connection too.
    fence(&["forbid", "agent", a, "to", "read", home(b).to_str().unwrap()]);
    fence(&["forbid", "agent", a, "to", "observe", "agent", b]);
    let ta = Tab::open(&s, a);
    assert!(wait_for(|| connect(&ta, &theirs).matches("EACCES").count() == 2), "{}", connect(&ta, &theirs));
    ta.refused(&on_b("read"));

    // Your server stops and starts again; the agents' tabs run on.
    let shell = ta.run("echo $$");
    let number = ta.number.clone();
    s.stop();
    s.spawn();
    let ta = Tab { s: &s, agent: a, number };
    assert_eq!(ta.run("echo $$"), shell, "the agent's shell is another one");

    // What a server costs, idle, and whose permissions it runs with.
    let (pids, _) = run("sudo", &["-n", "pgrep", "-U", run("id", &["-u", a]).0.trim(), "-f", "ctx server"]);
    let pid = pids.lines().next().expect("the agent's server").to_string();
    std::thread::sleep(Duration::from_secs(3));
    if cfg!(target_os = "macos") {
        let (o, _) = run("sudo", &["-n", "footprint", &pid]);
        eprintln!("{a}'s idle server: {}", o.lines().find(|l| l.contains("Footprint")).unwrap_or(&o));
        let (o, _) = run("sudo", &["-n", "launchctl", "procinfo", &pid]);
        let responsible = o.lines().find(|l| l.contains("responsible pid")).unwrap_or_default().to_string();
        eprintln!("{a}'s server, {pid}: {responsible}");
        assert!(responsible.contains(&format!("= {pid}")), "macOS counts it as another program's: {responsible}");
    } else {
        let (o, _) = run("sudo", &["-n", "grep", "^Pss:", &format!("/proc/{pid}/smaps_rollup")]);
        eprintln!("{a}'s idle server: {}", o.trim());
    }
    drop(s);
    run("sudo", &["-n", "rm", "-r", open_dir.to_str().unwrap()]);
}

fn find_sockets(d: &std::path::Path, out: &mut Vec<PathBuf>) {
    use std::os::unix::fs::FileTypeExt;
    for e in std::fs::read_dir(d).unwrap().flatten() {
        match e.file_type() {
            Ok(t) if t.is_socket() => out.push(e.path()),
            Ok(t) if t.is_dir() => find_sockets(&e.path(), out),
            _ => {}
        }
    }
}
