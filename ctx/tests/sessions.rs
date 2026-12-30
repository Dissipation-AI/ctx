//! An agent's tabs close when its session ends: a real server, and stand-ins for harnesses, which
//! are processes of a program ctx doesn't know.

mod common;

use common::{Out, Server, ctx_bin};
use ctx_protocol::*;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

/// Runs each line it reads (`[script, standard input]`) in a shell, as a harness runs its hooks and
/// its shell tool, and ends when its input does.
const HARNESS: &str = r#"
import json, subprocess, sys
for line in sys.stdin:
    script, text = json.loads(line)
    r = subprocess.run(["/bin/sh", "-c", script], input=text, capture_output=True, text=True)
    print(json.dumps([r.returncode, r.stdout, r.stderr]), flush=True)
"#;

struct Harness {
    child: Child,
    to: Option<ChildStdin>,
    from: BufReader<ChildStdout>,
}

impl Harness {
    fn start(s: &Server) -> Harness {
        let mut cmd = Command::new("python3");
        cmd.args(["-c", HARNESS]).current_dir("/tmp").stdin(Stdio::piped()).stdout(Stdio::piped());
        s.envs(&mut cmd);
        cmd.env_remove("CTX_AGENT_NAME").env("CTX", ctx_bin());
        let mut child = cmd.spawn().unwrap();
        let from = BufReader::new(child.stdout.take().unwrap());
        Harness { to: child.stdin.take(), from, child }
    }

    /// Run a script, in which `"$CTX"` is ctx, with this standard input.
    fn sh(&mut self, script: &str, input: &str) -> Out {
        writeln!(self.to.as_ref().unwrap(), "{}", json!([script, input])).unwrap();
        let mut line = String::new();
        self.from.read_line(&mut line).unwrap();
        let (code, stdout, stderr) = serde_json::from_str(&line).unwrap();
        Out { code, stdout, stderr }
    }

    /// A call of its shell tool: the hook (pi's, the plainest) says what to run instead.
    fn call(&mut self, session: &str, command: &str, background: bool) -> Out {
        let input = json!({"session_id": session, "command": command, "background": background});
        let o = self.sh("\"$CTX\" hook pi", &input.to_string());
        let reply: Value = serde_json::from_str(&o.ok().stdout).unwrap();
        self.sh(reply["command"].as_str().unwrap_or_else(|| panic!("not routed: {reply} {}", o.stderr)), "")
    }

    fn claude(&mut self, event: Value) {
        self.sh("\"$CTX\" hook claude", &event.to_string()).ok();
    }

    /// It ends by itself.
    fn quit(mut self) {
        drop(self.to.take());
        self.child.wait().unwrap();
    }

    /// `kill -9`.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

fn open(s: &Server) -> Vec<String> {
    let v: Value = serde_json::from_str(&s.ctx(&["list", "tabs", "as", "json"]).ok().stdout).unwrap();
    let tabs = v["windows"].as_array().unwrap().iter().flat_map(|w| w["tabs"].as_array().unwrap());
    let mut names: Vec<String> = tabs.map(|t| t["name"].as_str().unwrap_or("").to_string()).collect();
    names.sort();
    names
}

#[track_caller]
fn wait_for_tabs(s: &Server, names: &[&str]) {
    let start = Instant::now();
    while open(s) != names {
        assert!(start.elapsed() < Duration::from_secs(15), "{:?}, not {names:?}", open(s));
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The tabs are these, and still are after a while.
#[track_caller]
fn still_open(s: &Server, names: &[&str]) {
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(open(s), names);
}

/// A viewer in a person's hands, as CTX.app is.
struct App(UnixStream, u64);

impl App {
    fn open(s: &Server) -> App {
        // The socket as `Paths` has it for a `CTX_HOME` whose path is short enough, or its stand-in.
        let paths = config::Paths { data: s.path("data"), runtime: s.path("run"), config: s.path("config.toml") };
        let mut c = UnixStream::connect(paths.socket()).unwrap();
        let hello = Hello {
            protocol: PROTOCOL_VERSION,
            client_version: "test".into(),
            kind: ClientKind::App,
            folder: "/tmp".into(),
            in_tab: None,
            declared_name: None,
            interactive: false,
        };
        write_message(&mut c, &hello).unwrap();
        assert!(matches!(read_message::<Welcome>(&mut c).unwrap(), Some(Welcome::Accepted { .. })));
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        App(c, 0)
    }

    fn ask(&mut self, request: Request) {
        self.1 += 1;
        let envelope = Envelope { sentence: String::new(), request };
        write_message(&mut self.0, &StreamIn::Request { id: self.1, envelope }).unwrap();
        loop {
            if let StreamOut::Reply { id, response } = read_message::<StreamOut>(&mut self.0).unwrap().unwrap()
                && id == self.1
            {
                assert!(matches!(response, Response::Ok(_)), "{response:?}");
                return;
            }
        }
    }
}

fn number(s: &Server, name: &str) -> u64 {
    let v: Value = serde_json::from_str(&s.ctx(&["list", "tabs", "as", "json"]).ok().stdout).unwrap();
    let mut tabs = v["windows"].as_array().unwrap().iter().flat_map(|w| w["tabs"].as_array().unwrap());
    tabs.find(|t| t["name"] == name).unwrap()["number"].as_u64().unwrap()
}

#[test]
fn a_harness_that_ends_or_is_killed_takes_its_tabs_along() {
    let s = Server::start("ends");
    s.ctx(&["open", "tab", "named", "Another agents"]).ok();
    let (mut a, mut b) = (Harness::start(&s), Harness::start(&s));
    assert_eq!(a.call("aaa", "export KEPT=1; echo from-a", false).stdout, "from-a\n");
    // The harness made two calls, each through short-lived processes: the tab outlives those.
    assert_eq!(a.call("aaa", "echo $KEPT", false).stdout, "1\n");
    assert_eq!(b.call("bbb", "echo from-b", false).stdout, "from-b\n");
    // Tabs opened by name, from the agent's own shell and from a command in its tab.
    a.sh("CTX_AGENT_NAME=a \"$CTX\" open tab named 'By name'", "").ok();
    let inside = format!("'{}' open tab named Inside", ctx_bin().display());
    a.call("aaa", &inside, false).ok();
    still_open(&s, &["Another agents", "By name", "Inside", "Pi aaa", "Pi bbb"]);
    let was = number(&s, "Pi aaa").to_string();
    a.quit();
    wait_for_tabs(&s, &["Another agents", "Pi bbb"]);
    b.kill();
    wait_for_tabs(&s, &["Another agents"]);
    // The records stay.
    assert!(s.ctx(&["list", "closed", "tabs"]).ok().stdout.contains("\"Pi aaa\""));
    assert!(s.ctx(&["find", "from-b"]).ok().stdout.contains("\"Pi bbb\""));
    assert!(s.ctx(&["read", "everything", "in", "tab", &was]).ok().stdout.contains("from-a"));
    let log = s.ctx(&["list", "activity", "in", "tab", &was]).stdout;
    assert!(log.contains("its agent's session ended"), "{log}");
    // The session resumed in a new process has a tab of the same name again.
    let mut again = Harness::start(&s);
    assert_eq!(again.call("aaa", "echo back", false).stdout, "back\n");
    still_open(&s, &["Another agents", "Pi aaa"]);
    again.quit();
    wait_for_tabs(&s, &["Another agents"]);
    // Whoever reopens a tab has it: here the test, which goes on.
    s.ctx(&["reopen", "tab", &was]).ok();
    still_open(&s, &["Another agents", "Pi aaa"]);
}

#[test]
fn a_server_that_restarts_still_knows_whose_the_tabs_are() {
    let mut s = Server::start("ends-restart");
    let config = "shell = \"/bin/zsh\"\nreopen_on_launch = \"always\"\n";
    std::fs::write(s.path("config.toml"), config).unwrap();
    s.ctx(&["open", "tab", "named", "Stays"]).ok();
    let (mut a, mut b, mut c) = (Harness::start(&s), Harness::start(&s), Harness::start(&s));
    a.call("aaa", "true", false).ok();
    b.call("bbb", "true", false).ok();
    c.call("ccc", "true", false).ok();
    // It ends while no server runs: its tab doesn't come back. The others' do, and close as ever.
    s.kill_hard();
    a.kill();
    s.spawn();
    still_open(&s, &["Pi bbb", "Pi ccc", "Stays"]);
    b.kill();
    wait_for_tabs(&s, &["Pi ccc", "Stays"]);
    s.ctx(&["restart", "server", "without", "asking"]).ok();
    still_open(&s, &["Pi ccc", "Stays"]);
    c.kill();
    wait_for_tabs(&s, &["Stays"]);
}

#[test]
fn a_process_number_used_again_isnt_the_harness() {
    let mut s = Server::start("ends-reused");
    let config = "shell = \"/bin/zsh\"\nreopen_on_launch = \"always\"\n";
    std::fs::write(s.path("config.toml"), config).unwrap();
    let (mut a, mut b) = (Harness::start(&s), Harness::start(&s));
    a.call("aaa", "true", false).ok();
    b.call("bbb", "true", false).ok();
    s.kill_hard();
    // As if a's harness had ended and its number were another process's now.
    let path = s.path("data/tab-sessions.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let tab = saved.as_object_mut().unwrap().values_mut().find(|t| t["process"]["pid"] == a.child.id()).unwrap();
    tab["process"]["start"] = "earlier".into();
    std::fs::write(&path, saved.to_string()).unwrap();
    s.spawn();
    still_open(&s, &["Pi bbb"]);
    // Asked for by hand, the last session's tabs leave it out too.
    s.ctx(&["reopen", "tabs", "from", "last", "session"]).ok();
    still_open(&s, &["Pi bbb"]);
}

#[test]
fn a_tab_stays_until_what_runs_in_it_ends() {
    let s = Server::start("ends-jobs");
    // A helper the shell's startup files leave running, as some prompts have: not a job.
    std::fs::write(s.home.join(".zshrc"), "sleep 40 &!\n").unwrap();
    let mut a = Harness::start(&s);
    a.call("aaa", "echo idle", false).ok();
    a.call("aaa", "sleep 4", true).ok();
    a.sh("CTX_AGENT_NAME=a \"$CTX\" open tab named Behind", "").ok();
    a.sh("CTX_AGENT_NAME=a \"$CTX\" run in Behind 'sleep 7 &'", "").ok();
    // Without its parent, it's still the tab's.
    a.sh("CTX_AGENT_NAME=a \"$CTX\" open tab named Orphan", "").ok();
    a.sh("CTX_AGENT_NAME=a \"$CTX\" run in Orphan '(sleep 7 &)'", "").ok();
    a.kill();
    wait_for_tabs(&s, &["Behind", "Orphan", "Pi aaa - sleep 4"]);
    wait_for_tabs(&s, &["Behind", "Orphan"]);
    wait_for_tabs(&s, &[]);
}

#[test]
fn a_tab_a_person_typed_in_is_theirs() {
    let s = Server::start("ends-typed");
    let mut a = Harness::start(&s);
    for session in ["aaa", "bbb", "ccc"] {
        a.call(session, "true", false).ok();
    }
    let mut app = App::open(&s);
    let (typed, seen) = (number(&s, "Pi aaa"), number(&s, "Pi bbb"));
    app.ask(Request::Input { tab: typed, input: AppInput::Text("x".into()) });
    // Looking at it isn't typing.
    app.ask(Request::Input { tab: seen, input: AppInput::Focus(true) });
    app.ask(Request::Input { tab: seen, input: AppInput::Resize { columns: 100, rows: 30 } });
    // `ctx run` by a person: a process with no agent among those that started it.
    let mut person = Command::new("/bin/sh");
    s.envs(&mut person);
    person.env_remove("CTX_AGENT_NAME").args(["-c", "(sleep 0.5; exec \"$0\" run in 'Pi ccc' 'echo by-hand') &"]);
    person.arg(ctx_bin()).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap();
    let start = Instant::now();
    while !s.ctx(&["read", "Pi ccc"]).stdout.contains("\nby-hand") {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(50));
    }
    a.kill();
    wait_for_tabs(&s, &["Pi aaa", "Pi ccc"]);
    s.ctx(&["restart", "server", "without", "asking"]).ok();
    still_open(&s, &["Pi aaa", "Pi ccc"]);
}

#[test]
fn a_tab_on_screen_closes_when_the_person_looks_away() {
    let s = Server::start("ends-watched");
    let mut a = Harness::start(&s);
    a.call("aaa", "true", false).ok();
    a.call("bbb", "true", false).ok();
    let mut app = App::open(&s);
    app.ask(Request::Subscribe { tabs: vec![number(&s, "Pi aaa")] });
    a.kill();
    wait_for_tabs(&s, &["Pi aaa"]);
    still_open(&s, &["Pi aaa"]);
    app.ask(Request::Subscribe { tabs: vec![] });
    wait_for_tabs(&s, &[]);
}

#[test]
fn a_subagents_tabs_close_with_it_and_a_cleared_sessions_with_that() {
    let s = Server::start("ends-sub");
    // Follows a session until ctrl-c, as ctx-chat-sessions does.
    let bin = s.home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let program = bin.join("ctx-chat-sessions");
    let script = "#!/bin/sh\n[ \"$1\" = follow ] || exit 0\necho following\nwhile :; do sleep 0.1; done\n";
    std::fs::write(&program, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut a = Harness::start(&s);
    let event = |name: &str, session: &str, agent: &str| {
        json!({"hook_event_name": name, "session_id": session, "agent_id": agent, "agent_type": "Explore",
            "transcript_path": "/nowhere/s.jsonl", "cwd": "/tmp"})
    };
    let start = |a: &mut Harness, session: &str, agent: &str| {
        let hook = format!("PATH='{}':\"$PATH\" \"$CTX\" hook claude", bin.display());
        a.sh(&hook, &event("SubagentStart", session, agent).to_string()).ok();
    };
    // A command of the subagent's, as Claude Code runs it.
    let run = |a: &mut Harness, session: &str, agent: &str, command: &str| {
        let mut note = event("PreToolUse", session, agent);
        note["tool_name"] = "Bash".into();
        note["tool_input"] = json!({"command": command});
        a.claude(note);
        let line = format!("true && eval '{command}' < /dev/null && pwd -P >| /dev/null");
        a.sh(&format!("CLAUDE_CODE_SESSION_ID={session} exec \"$CTX\" hook claude-shell \"{line}\""), "").ok();
    };
    start(&mut a, "one", "a1");
    start(&mut a, "one", "a2");
    run(&mut a, "one", "a1", "echo sub");
    start(&mut a, "two", "b1");
    let one = ["Claude one", "Claude one Explore a2", "Claude one Explore a2 shell"];
    let sub = ["Claude one Explore a1", "Claude one Explore a1 shell"];
    let two = ["Claude two", "Claude two Explore b1", "Claude two Explore b1 shell"];
    still_open(&s, &[&one[..1], &sub[..], &one[1..], &two[..]].concat());
    // The subagent ends: its transcript stops, and its two tabs close. The rest goes on.
    a.claude(event("SubagentStop", "one", "a1"));
    a.claude(event("SubagentStop", "two", "b1"));
    wait_for_tabs(&s, &[&one[..], &two[..1]].concat());
    // `/clear`: the same process, another session.
    a.claude(json!({"hook_event_name": "SessionEnd", "session_id": "two", "reason": "clear"}));
    wait_for_tabs(&s, &one);
    still_open(&s, &one);
    // Killed, with a transcript still showing.
    a.kill();
    wait_for_tabs(&s, &[]);
}

#[test]
fn an_mcp_servers_tabs_close_with_it() {
    let s = Server::start("ends-mcp");
    let mut cmd = Command::new(ctx_bin());
    s.envs(&mut cmd);
    let mut mcp = cmd.arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "shell", "arguments": {"command": "echo via-mcp"}}});
    writeln!(mcp.stdin.as_ref().unwrap(), "{call}").unwrap();
    let mut reply = String::new();
    BufReader::new(mcp.stdout.as_mut().unwrap()).read_line(&mut reply).unwrap();
    assert!(reply.contains("via-mcp"), "{reply}");
    still_open(&s, &[&format!("Agent {}", mcp.id())]);
    drop(mcp.stdin.take());
    mcp.wait().unwrap();
    wait_for_tabs(&s, &[]);
}

#[test]
fn an_ended_sessions_tab_belongs_to_the_next_that_uses_it_and_the_setting_keeps_them_all() {
    let s = Server::start("ends-off");
    let set = |on: bool| {
        let config = format!("shell = \"/bin/zsh\"\nclose_tabs_of_ended_agents = {on}\n");
        std::fs::write(s.path("config.toml"), config).unwrap();
        std::thread::sleep(Duration::from_millis(3500)); // the server looks every 2 seconds
    };
    set(false);
    let (mut a, mut b) = (Harness::start(&s), Harness::start(&s));
    a.call("aaa", "true", false).ok();
    b.call("bbb", "true", false).ok();
    a.kill();
    b.kill();
    still_open(&s, &["Pi aaa", "Pi bbb"]);
    let mut resumed = Harness::start(&s);
    resumed.call("aaa", "true", false).ok();
    set(true);
    wait_for_tabs(&s, &["Pi aaa"]);
    resumed.quit();
    wait_for_tabs(&s, &[]);
}
