//! End-to-end tests: a real server, real zsh tabs, the `ctx` binary.

mod common;

use common::Server;
use std::path::Path;
use std::time::Duration;

#[test]
fn run_read_wait_and_exit_statuses() {
    let s = Server::start("run");
    s.ctx(&["open", "tab", "named", "Work", "at", "/tmp"]).ok();
    let o = s.ctx(&["run", "in", "Work", "echo hello; echo oops >&2"]);
    assert_eq!(o.code, 0);
    assert_eq!(o.stdout, "hello\noops\n");
    assert_eq!(s.ctx(&["run", "in", "Work", "(exit 7)"]).code, 7);
    // Phrases in any order give the same result.
    assert_eq!(s.ctx(&["run", "echo same", "in", "Work"]).stdout, "same\n");
    // A command from standard input (a heredoc).
    let o = s.ctx_in(&["run", "in", "Work"], Some("for i in 1 2; do\n  echo line $i\ndone\n"));
    assert_eq!(o.stdout, "line 1\nline 2\n", "{}", o.stderr);
    // Long-running command, then wait for its output and for it to finish.
    s.ctx(&["run", "in", "Work", "sleep 0.5; echo Listening on 4000; sleep 0.5", "without", "waiting"]).ok();
    let o = s.ctx(&["wait", "until", "Work", "shows", "Listening on", "within", "10", "seconds"]).ok().stdout.clone();
    assert_eq!(o.trim(), "Listening on 4000");
    s.ctx(&["wait", "until", "Work", "is", "idle", "within", "10", "seconds"]).ok();
    // read last N commands carries outputs and exit statuses.
    let o = s.ctx(&["read", "last", "2", "commands", "in", "Work", "as", "json"]).ok().stdout.clone();
    let v: serde_json::Value = serde_json::from_str(&o).unwrap();
    assert_eq!(v["schema"], 1);
    assert_eq!(v["commands"][1]["output"][0], "Listening on 4000");
    assert_eq!(v["commands"][1]["exit_status"], 0);
    assert!(v["commands"][1]["ran_by"].as_str().unwrap().contains("pid"));
    // A time limit on run: the command keeps going, exit status 3.
    let o = s.ctx(&["run", "in", "Work", "sleep 2; echo late", "within", "1", "second"]);
    assert_eq!(o.code, 3, "{}", o.stderr);
    assert!(o.stderr.contains("still running in tab"));
    let o = s.ctx(&["wait", "until", "Work", "is", "idle", "within", "10", "seconds"]).ok().stdout.clone();
    assert!(o.contains("exit status: 0"), "{o}");
}

#[test]
fn more_tabs_than_the_first_limit_on_open_files_allows() {
    // A tab takes two files. macOS starts programs with a limit of 256 (here 64, for speed).
    let s = Server::start_with("files", &[("TEST_FILES", "64")]);
    for i in 0..40 {
        s.ctx(&["open", "tab", "named", &format!("T{i}"), "at", "/tmp"]).ok();
    }
    assert!(s.ctx(&["list", "tabs"]).ok().stdout.contains("T39"));
    // What runs in a tab has the limit the server was given, also after the server restarts itself.
    assert_eq!(s.ctx(&["run", "in", "T39", "ulimit -Sn"]).ok().stdout, "64\n");
    s.ctx(&["restart", "server", "without", "asking"]).ok();
    s.ctx(&["open", "tab", "named", "After", "at", "/tmp"]).ok();
    assert_eq!(s.ctx(&["run", "in", "After", "ulimit -Sn"]).ok().stdout, "64\n");
}

#[test]
fn a_line_bash_refuses_ends_the_run() {
    // bash's history expansion refuses a line ("event not found") without running
    // PROMPT_COMMAND, so no command-end mark comes: the new prompt alone has to end the wait.
    let s = Server::start_shell("bashrefuse", "/bin/bash", &[]);
    s.ctx(&["open", "tab", "named", "B", "at", "/tmp"]).ok();
    s.ctx(&["run", "in", "B", "set -H"]).ok();
    let o = s.ctx(&["run", "in", "B", "echo \"a!nosuch\"", "within", "20", "seconds"]);
    assert_ne!(o.code, 3, "the run waited for a command that never started: {}", o.stderr);
    assert!(o.stdout.contains("event not found"), "{} / {}", o.stdout, o.stderr);
    assert_eq!(s.ctx(&["run", "in", "B", "echo after"]).ok().stdout, "after\n");
}

#[test]
fn a_prompt_drawn_again_around_a_typed_line_is_not_a_refusal() {
    // A line editor may draw its prompt again, marks and all, while a line is being put in (bash
    // does for long ones). Only a prompt further down says the shell is done with the line.
    let s = Server::start("redraw");
    s.ctx(&["open", "tab", "named", "R", "at", "/tmp"]).ok();
    let widget = "again() { zle .bracketed-paste; zle reset-prompt; zle -R; sleep 0.3; }; zle -N bracketed-paste again";
    s.ctx(&["run", "in", "R", widget]).ok();
    assert_eq!(s.ctx(&["run", "in", "R", "echo once"]).ok().stdout, "once\n");
}

#[test]
fn refusals_say_what_to_do_instead() {
    let s = Server::start("refuse");
    s.ctx(&["open", "tab", "named", "Busy", "at", "/tmp"]).ok();
    s.ctx(&["run", "in", "Busy", "sleep 5", "without", "waiting"]).ok();
    let o = s.ctx(&["run", "in", "Busy", "echo hi"]);
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("is running \"sleep 5\""), "{}", o.stderr);
    s.ctx(&["press", "ctrl-c", "in", "Busy"]).ok();
    s.ctx(&["wait", "until", "Busy", "is", "idle", "within", "5", "seconds"]).ok();
    // Typing then Enter at an idle prompt is refused in favour of run.
    let o = s.ctx(&["type", "echo hi", "into", "Busy", "then", "press", "enter"]);
    assert!(o.stderr.contains("To run a shell command, use: ctx run in \"Busy\" \"echo hi\""), "{}", o.stderr);
    // Pre-filling is allowed, and then run refuses to mangle it.
    s.ctx(&["type", "echo half", "into", "Busy"]).ok();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let o = s.ctx(&["run", "in", "Busy", "echo x"]);
    assert!(o.stderr.contains("Someone is typing"), "{}", o.stderr);
    // Unknown tabs list what exists.
    let o = s.ctx(&["read", "tab", "99"]);
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("There is no tab 99. The open tab is"), "{}", o.stderr);
    // Close asks first when something runs (no terminal here, so it refuses with the sentence).
    s.ctx(&["press", "ctrl-u", "in", "Busy"]).ok();
    s.ctx(&["run", "in", "Busy", "sleep 30", "without", "waiting"]).ok();
    let o = s.ctx(&["close", "Busy"]);
    assert!(o.stderr.contains("without asking"), "{}", o.stderr);
    s.ctx(&["close", "Busy", "without", "asking"]).ok();
    assert!(s.ctx(&["list", "tabs"]).stdout.contains("No tabs are open"));
}

#[test]
fn unparseable_sentences_get_the_closest_valid_one() {
    let s = Server::start("parse");
    let o = s.ctx(&["run", "cargo", "test", "in", "auth"]);
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("ctx run in \"auth\" \"cargo test\""), "{}", o.stderr);
    let o = s.ctx(&["lsit", "tabs", "as", "json"]);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["error"], "not_a_valid_command");
    assert_eq!(v["suggestion"], "ctx list tabs as json");
}

#[test]
fn saved_tabs_survive_a_crash_and_reopen() {
    let mut s = Server::start("crash");
    s.ctx(&["open", "tab", "named", "Keep", "at", "/tmp"]).ok();
    s.ctx(&["run", "in", "Keep", "export KEEP_ME=kept; cd /usr; echo before-crash"]).ok();
    s.ctx(&["run", "in", "Keep", "sleep 600", "without", "waiting"]).ok();
    std::thread::sleep(std::time::Duration::from_millis(300));
    s.kill_hard();
    s.spawn();
    let closed = s.ctx(&["list", "closed", "tabs"]).ok().stdout.clone();
    assert!(closed.contains("tab 1 \"Keep\" at /usr") && closed.contains("(interrupted)"), "{closed}");
    // Closed tabs can be read and searched.
    assert!(s.ctx(&["read", "last", "20", "lines", "in", "tab", "1"]).ok().stdout.contains("before-crash"));
    assert!(s.ctx(&["find", "before-crash"]).ok().stdout.contains("tab 1 \"Keep\""));
    // Reopen: same number, folder and environment; the interrupted command is pre-filled.
    s.ctx(&["reopen", "tab", "1"]).ok();
    let screen = s.ctx(&["read", "tab", "1"]).ok().stdout.clone();
    assert!(screen.contains("[reopened") && screen.contains("before-crash"), "{screen}");
    assert!(screen.lines().last().unwrap_or("").contains("sleep 600"), "{screen}");
    s.ctx(&["press", "ctrl-u", "in", "tab", "1"]).ok();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let o = s.ctx(&["run", "in", "tab", "1", "echo $KEEP_ME; pwd"]).ok().stdout.clone();
    assert_eq!(o, "kept\n/usr\n");
    // Numbers are never reused.
    let o = s.ctx(&["open", "tab"]).ok().stdout.clone();
    assert!(o.contains("tab 2"), "{o}");
}

#[test]
fn events_names_windows_and_toon() {
    let s = Server::start("events");
    s.ctx(&["open", "window", "named", "Work", "at", "/tmp"]).ok();
    s.ctx(&["rename", "tab", "1", "to", "First one"]).ok();
    s.ctx(&["open", "tab", "in", "window", "Work", "named", "Other"]).ok();
    s.ctx(&["move", "Other", "to", "window", "Work", "position", "1"]).ok();
    let screen = s.ctx(&["read", "First one"]).ok().stdout.clone();
    assert!(screen.contains("[named \"First one\"]"), "{screen}");
    let toon = s.ctx(&["list", "tabs", "as", "toon"]).ok().stdout.clone();
    assert!(toon.contains("tabs[2]{number,name,folder,window,opened_by"), "{toon}");
    let o = s.ctx(&["rename", "Other", "to", "tab"]);
    assert!(o.stderr.contains("sentence words"), "{}", o.stderr);
    let o = s.ctx(&["rename", "Other", "to", "First one"]);
    assert!(o.stderr.contains("already named"), "{}", o.stderr);
    let o = s.ctx(&["rename", "Other", "to", "x/y"]);
    assert!(o.stderr.contains("not \"/\""), "{}", o.stderr);
}

#[test]
fn activity_log_records_who_did_what() {
    let s = Server::start("activity");
    s.ctx(&["open", "tab", "named", "Logged", "at", "/tmp"]).ok();
    s.ctx(&["type", "secret-looking text", "into", "Logged"]).ok();
    // Typed text is logged once it shows on screen.
    screen_shows(&s, "Logged", "secret-looking text");
    let o = s.ctx(&["list", "activity", "in", "Logged", "as", "json"]).ok().stdout.clone();
    let v: serde_json::Value = serde_json::from_str(&o).unwrap();
    let entries = v["entries"].as_array().unwrap();
    let typed = entries.iter().find(|e| e["typed"] == "secret-looking text").expect("typed text logged");
    assert_eq!(typed["declared_name"], "test agent");
    assert!(typed["sentence"].as_str().unwrap().starts_with("ctx type"));
}

#[test]
fn instructions_install_update_and_remove() {
    let s = Server::start("instructions");
    let file = s.home.join(".claude/CLAUDE.md");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "# Mine\n\nKeep me.\n").unwrap();
    s.ctx(&["install", "instructions", "for", "claude"]).ok();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.starts_with("# Mine\n\nKeep me.\n") && text.contains("<!-- ctx instructions: begin -->"));
    s.ctx(&["install", "instructions", "for", "claude"]).ok();
    assert_eq!(std::fs::read_to_string(&file).unwrap().matches("ctx instructions: begin").count(), 1);
    s.ctx(&["remove", "instructions", "for", "claude"]).ok();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "# Mine\n\nKeep me.\n");
}

#[test]
fn a_call_right_after_a_command_waits_for_the_prompt() {
    // The command-end mark comes in precmd and the prompt mark in PS1, so a slow precmd leaves the
    // tab busy with nothing running. The next call still belongs in the session tab: an unexported
    // variable is only there, not in a copy.
    let s = Server::start("mcp-gap");
    let input = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"test-client"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"shell","arguments":{"command":"slow() { sleep 1 }; precmd_functions+=(slow); KEPT=1"}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"shell","arguments":{"command":"echo $KEPT"}}}"#,
    ]
    .join("\n");
    let o = s.ctx_in(&["mcp"], Some(&(input + "\n")));
    let replies: Vec<serde_json::Value> = o.stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[2]["result"]["content"][0]["text"], "1\n[exit status: 0]");
}

#[test]
fn a_command_has_ended_only_when_its_folder_is_known() {
    // Whoever waits for `cd` asks for the tab's folder next (Claude's shell wrapper does). Here the
    // shell takes its time to say each thing at the prompt.
    for (shell, slow) in [
        ("/bin/zsh", "functions[now]=$functions[_ctx_osc]; _ctx_osc() { sleep 0.2; now $1 }"),
        ("/bin/bash", "eval \"now() $(declare -f __ctx_osc | tail -n +2)\"; __ctx_osc() { sleep 0.2; now \"$1\"; }"),
    ] {
        let s = Server::start_shell(&format!("folder-{}", &shell[5..]), shell, &[]);
        s.ctx(&["open", "tab", "named", "F", "at", "/tmp"]).ok();
        s.ctx(&["run", "in", "F", slow]).ok();
        for folder in ["/usr", "/", "/usr"] {
            s.ctx(&["run", "in", "F", &format!("cd {folder}")]).ok();
            let list: serde_json::Value =
                serde_json::from_str(&s.ctx(&["list", "tabs", "as", "json"]).ok().stdout).unwrap();
            assert_eq!(list["windows"][0]["tabs"][0]["folder"], folder, "{shell}");
        }
    }
}

#[test]
fn run_right_after_a_command_waits_for_the_prompt() {
    // The same gap for `ctx run`: held until the prompt, not refused as busy.
    let s = Server::start("run-gap");
    s.ctx(&["open", "tab", "named", "Gap"]).ok();
    s.ctx(&["run", "in", "Gap", "slow() { sleep 1 }; precmd_functions+=(slow); KEPT=1"]).ok();
    let o = s.ctx(&["run", "in", "Gap", "echo $KEPT"]).ok().stdout.clone();
    assert_eq!(o.trim_end(), "1", "{o}");
}

#[test]
fn mcp_shell_runs_in_the_sessions_tab() {
    let s = Server::start("mcp");
    let input = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"test-client"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"shell","arguments":{"command":"export KEPT=1; echo via mcp; false"}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"shell","arguments":{"command":"echo $KEPT"}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"shell","arguments":{"command":"ctx list tabs"}}}"#,
    ]
    .join("\n");
    let o = s.ctx_in(&["mcp"], Some(&(input + "\n")));
    let replies: Vec<serde_json::Value> = o.stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(replies.len(), 4);
    assert_eq!(replies[1]["result"]["content"][0]["text"], "via mcp\n[exit status: 1]");
    assert_eq!(replies[1]["result"]["isError"], false);
    assert_eq!(replies[2]["result"]["content"][0]["text"], "1\n[exit status: 0]");
    // A ctx sentence runs as is, and sees the session's tab.
    assert!(replies[3]["result"]["content"][0]["text"].as_str().unwrap().contains("\"Test "), "{}", replies[3]);
}

#[test]
fn restart_keeps_tabs() {
    let s = Server::start("restart");
    s.ctx(&["open", "tab", "named", "Stay", "at", "/tmp"]).ok();
    // An empty variable among them must not shift the others (zsh drops empty words unquoted).
    s.ctx(&["run", "in", "Stay", "export AAA_EMPTY= STAY=1 ZZZ_EMPTY=; cd /usr"]).ok();
    s.ctx(&["restart", "server", "without", "asking"]).ok();
    let o = s.ctx(&["run", "in", "Stay", "echo $STAY; pwd"]).ok().stdout.clone();
    assert_eq!(o, "1\n/usr\n");
}

#[cfg(not(target_os = "macos"))]
#[test]
fn launchers_are_macos_only() {
    let s = Server::start("launcher");
    let o = s.ctx(&["make", "launcher", "named", "echoer", "for", "/bin/echo", "at", "/tmp"]);
    assert!(o.code != 0 && o.stderr.contains("macOS"), "{}", o.stderr);
}

#[cfg(target_os = "macos")]
#[test]
fn launchers_are_built_and_refuse_agents_arguments() {
    if !std::path::Path::new("/usr/bin/clang").exists() {
        return;
    }
    let s = Server::start("launcher");
    s.ctx(&["make", "launcher", "named", "echoer", "for", "/bin/echo", "at", "/tmp"]).ok();
    assert!(
        s.ctx(&["make", "launcher", "named", "shell", "for", "/bin/zsh", "at", "/tmp"])
            .stderr
            .contains("general-purpose")
    );
    s.ctx(&["open", "tab", "named", "L", "at", "/tmp"]).ok();
    let o = s.ctx(&["run", "in", "L", "echoer from an agent"]);
    assert_eq!(o.code, 2, "{} {}", o.stdout, o.stderr);
    assert!(o.stdout.contains("arguments are accepted only when a person runs this launcher"), "{}", o.stdout);
    assert_eq!(s.ctx(&["run", "in", "L", "echoer"]).code, 0);
    s.ctx(&["remove", "launcher", "echoer"]).ok();
}

/// A user-level sshd on a free port with throwaway keys; `None` if it can't run here.
fn local_sshd(dir: &std::path::Path) -> Option<(std::process::Child, std::path::PathBuf)> {
    use std::process::{Command, Stdio};
    if !std::path::Path::new("/usr/sbin/sshd").exists() {
        return None;
    }
    let d = dir.join("sshd");
    std::fs::create_dir_all(&d).ok()?;
    for key in ["host_key", "user_key"] {
        let ok = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(d.join(key))
            .status()
            .ok()?
            .success();
        if !ok {
            return None;
        }
    }
    std::fs::copy(d.join("user_key.pub"), d.join("authorized_keys")).ok()?;
    let port = 20000 + (std::process::id() % 20000) as u16;
    let cfg = format!(
        "Port {port}\nListenAddress 127.0.0.1\nHostKey {d}/host_key\nAuthorizedKeysFile {d}/authorized_keys\nPidFile {d}/sshd.pid\nStrictModes no\nUsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n",
        d = d.display()
    );
    std::fs::write(d.join("sshd_config"), cfg).ok()?;
    let client = format!(
        "Host testhost\n  HostName 127.0.0.1\n  Port {port}\n  IdentityFile {d}/user_key\n  StrictHostKeyChecking no\n  UserKnownHostsFile /dev/null\n  LogLevel ERROR\n",
        d = d.display()
    );
    std::fs::write(d.join("ssh_config"), client).ok()?;
    let child = Command::new("/usr/sbin/sshd")
        .args(["-D", "-e", "-f"])
        .arg(d.join("sshd_config"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    std::thread::sleep(std::time::Duration::from_millis(800));
    let probe = Command::new("ssh")
        .arg("-F")
        .arg(d.join("ssh_config"))
        .args(["testhost", "true"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !probe.status.success() {
        let mut c = child;
        let _ = c.kill();
        return None;
    }
    Some((child, d.join("ssh_config")))
}

#[test]
fn ssh_sessions_are_recorded_with_remote_marks() {
    let s = Server::start("ssh");
    let Some((sshd, cfg)) = local_sshd(&s.dir) else {
        eprintln!("skipping: no usable sshd here");
        return;
    };
    // Stopped even if an assertion fails.
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _sshd = Kill(sshd);
    s.ctx(&["open", "tab", "named", "Remote", "at", "/tmp"]).ok();
    s.ctx(&["run", "in", "Remote", &format!("ssh -F {} testhost", cfg.display()), "without", "waiting"]).ok();
    // Wait for the remote prompt, then run commands there as if local.
    s.ctx(&["wait", "until", "Remote", "is", "quiet", "for", "2", "seconds", "within", "20", "seconds"]).ok();
    let o = s.ctx(&["run", "in", "Remote", "cd /usr && echo remote-$CTX_REMOTE && pwd"]);
    assert_eq!(o.stdout, "remote-1\n/usr\n", "{}", o.stderr);
    // The app hears the remote command while it runs, and the machine's own name; at the remote
    // prompt, no command.
    let remote_tab = |s: &Server| {
        let o = s.ctx(&["list", "tabs", "as", "json"]).ok().stdout.clone();
        let v: serde_json::Value = serde_json::from_str(&o).unwrap();
        v["windows"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|w| w["tabs"].as_array().unwrap().clone())
            .find(|t| t["name"] == "Remote")
            .unwrap()
    };
    s.ctx(&["run", "in", "Remote", "sleep 3", "without", "waiting"]).ok();
    std::thread::sleep(std::time::Duration::from_millis(800));
    let t = remote_tab(&s);
    assert_eq!(t["remote_command"], "sleep 3", "{t}");
    let host = String::from_utf8(std::process::Command::new("hostname").arg("-s").output().unwrap().stdout).unwrap();
    assert!(t["remote_name"].as_str().is_some_and(|n| n.starts_with(host.trim())), "{t}");
    std::thread::sleep(std::time::Duration::from_millis(3500)); // the remote sleep ends
    let t = remote_tab(&s);
    assert!(t["remote_command"].is_null() && t["remote_host"] == "testhost", "{t}");
    s.ctx(&["run", "in", "Remote", "exit", "within", "5", "seconds"]);
    s.ctx(&["wait", "until", "Remote", "is", "idle", "within", "10", "seconds"]).ok();
    let o = s.ctx(&["list", "commands", "in", "Remote", "as", "json"]).ok().stdout.clone();
    let v: serde_json::Value = serde_json::from_str(&o).unwrap();
    let remote =
        v["commands"].as_array().unwrap().iter().find(|c| c["command"].as_str().unwrap().contains("remote-")).unwrap();
    // Where it ran: the remote shell's own user, host and folder.
    assert!(
        remote["where"].as_str().unwrap().contains('@') && !remote["where"].as_str().unwrap().ends_with("/tmp"),
        "{remote}"
    );
    let screen = s.ctx(&["read", "Remote"]).ok().stdout.clone();
    assert!(screen.contains("[ssh to testhost started") && screen.contains("[ssh to testhost ended"), "{screen}");
}

#[test]
fn ctx_app_subscription_gets_screens_and_sends_input() {
    use ctx_protocol::*;
    use std::os::unix::net::UnixStream;
    let s = Server::start("app");
    s.ctx(&["open", "tab", "named", "Shown", "at", "/tmp"]).ok();
    // Connect as CTX.app would.
    let paths = {
        // SAFETY of set_var in a test: this test reads its own environment only.
        unsafe { std::env::set_var("CTX_HOME", &s.dir) };
        ctx_protocol::config::Paths::resolve(std::env::temp_dir(), 0, s.home.to_str().unwrap())
    };
    let mut c = UnixStream::connect(paths.socket()).expect("connect");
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
    let sub = StreamIn::Request {
        id: 1,
        envelope: Envelope { sentence: "subscribe".into(), request: Request::Subscribe { tabs: vec![1] } },
    };
    write_message(&mut c, &sub).unwrap();
    c.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    let mut full = None;
    let mut tabs_listed = false;
    for _ in 0..10 {
        match read_message::<StreamOut>(&mut c).unwrap() {
            Some(StreamOut::Screen(u)) if full.is_none() => full = Some(u),
            Some(StreamOut::TabsChanged(list)) => {
                tabs_listed = list.windows[0].tabs[0].name.as_deref() == Some("Shown")
            }
            Some(StreamOut::Reply { id, .. }) => {
                assert_eq!(id, 1, "replies carry the request's id");
                break;
            }
            _ => {}
        }
    }
    let full = full.expect("a first screen");
    assert_eq!(full.changed.len(), full.rows as usize, "the first update is the whole screen");
    assert!(tabs_listed);
    let text = |u: &ScreenUpdate| {
        u.changed
            .iter()
            .map(|r| r.runs.iter().map(|x| x.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(text(&full).contains("[opened"), "{}", text(&full));
    assert!(full.changed.iter().any(|r| r.event), "event lines are marked");
    // Typing from the app reaches the shell; only changed rows come back.
    for k in ["e", "c", "h", "o", "space", "h", "i", "enter"] {
        let input = StreamIn::Request {
            id: 2,
            envelope: Envelope {
                sentence: String::new(),
                request: Request::Input { tab: 1, input: AppInput::Key { key: k.into(), text: None } },
            },
        };
        write_message(&mut c, &input).unwrap();
    }
    let start = std::time::Instant::now();
    let mut saw_output = false;
    while start.elapsed() < std::time::Duration::from_secs(5) && !saw_output {
        if let Ok(Some(StreamOut::Screen(u))) = read_message::<StreamOut>(&mut c) {
            assert!(u.changed.len() < u.rows as usize, "only changed rows");
            saw_output = text(&u).lines().any(|l| l.trim() == "hi");
        }
    }
    assert!(saw_output, "the app saw the command's output");
    // Finding text in the tab, and scrollback lines for scrolling, answer by id.
    let ask = |c: &mut UnixStream, id: u64, request: Request| -> Response {
        write_message(c, &StreamIn::Request { id, envelope: Envelope { sentence: String::new(), request } }).unwrap();
        loop {
            if let Some(StreamOut::Reply { id: got, response }) = read_message::<StreamOut>(c).unwrap()
                && got == id
            {
                return response;
            }
        }
    };
    match ask(&mut c, 7, Request::SearchTab { tab: 1, text: "echo hi".into(), limit: 10 }) {
        Response::Ok(Output::TabMatches(m)) => assert!(!m.matches.is_empty(), "{m:?}"),
        other => panic!("{other:?}"),
    }
    match ask(&mut c, 8, Request::History { tab: 1, from: None, count: 50 }) {
        Response::Ok(Output::History(h)) => assert!(h.end >= h.first && h.lines.len() as u64 == h.end - h.from),
        other => panic!("{other:?}"),
    }
    // An agent's tab the app saw first is with the agents' tabs; a place asked for beside a tab wins,
    // and the app seeing it again changes nothing.
    let (a, b) = (peer::place(616, 1).unwrap(), peer::place(616, 2).unwrap());
    let steps =
        [(a, None, vec![1, a]), (b, None, vec![1, a, b]), (b, Some(1), vec![1, b, a]), (b, None, vec![1, b, a])];
    for (i, (tab, after, want)) in steps.into_iter().enumerate() {
        let r = ask(&mut c, 10 + 2 * i as u64, Request::Place { tabs: vec![tab], after, gone: vec![], show: false });
        assert!(matches!(r, Response::Ok(_)), "{r:?}");
        let Response::Ok(Output::Tabs(l)) = ask(&mut c, 11 + 2 * i as u64, Request::ListTabs) else {
            panic!("no list")
        };
        assert_eq!(l.windows[0].places, want, "{l:?}");
    }
    let o = s.ctx(&["list", "commands", "in", "Shown", "as", "json"]).ok().stdout.clone();
    assert!(o.contains("\"ran_by\": \"you\""), "keys from the app are the person's: {o}");
}

#[test]
fn dont_save_env_keeps_values_out_and_says_so_on_reopen() {
    let s = Server::start("hidden-env");
    std::fs::write(s.dir.join("config.toml"), "shell = \"/bin/zsh\"\ndont_save_env = [\"*_TOKEN\"]\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2500)); // the server rereads its config
    s.ctx(&["open", "tab", "named", "Secretive", "at", "/tmp"]).ok();
    s.ctx(&["run", "in", "Secretive", "export MY_TOKEN=$(printf hunt)er2; export PLAIN=visible"]).ok();
    s.ctx(&["close", "Secretive", "without", "asking"]).ok();
    // The value is in no record (the command line didn't contain it either).
    let h = ctx_store_history(&s.path("data/tabs/1.ctxlog"));
    assert!(!h.contains("hunter2"), "{h}");
    assert!(h.contains("PLAIN"));
    let o = s.ctx(&["reopen", "tab", "1"]).ok().stdout.clone();
    assert!(o.contains("Not restored (dont_save_env): MY_TOKEN."), "{o}");
    assert_eq!(s.ctx(&["run", "in", "tab", "1", "echo \"[$MY_TOKEN] $PLAIN\""]).ok().stdout, "[] visible\n");
}

#[test]
fn passwords_typed_by_agents_are_never_saved() {
    let s = Server::start("passwords");
    s.ctx(&["open", "tab", "named", "Login", "at", "/tmp"]).ok();
    // A password prompt: line input with echo off, as sudo and ssh set it. (The prompt is built
    // so it only shows once `read` is waiting.)
    s.ctx(&[
        "run",
        "in",
        "Login",
        "read -s \"pw?$(printf Pass%s word): \"; echo; echo \"got ${#pw}\"",
        "without",
        "waiting",
    ])
    .ok();
    screen_shows(&s, "Login", "Password:");
    s.ctx(&["type", "hunter2", "into", "Login", "then", "press", "enter"]).ok();
    screen_shows(&s, "Login", "got 7");
    // A field that reads keystrokes without showing them (a TUI drawing `***`, a remote sudo).
    s.ctx(&[
        "run",
        "in",
        "Login",
        "stty raw -echo; head -c 8 >/dev/null; stty sane; echo raw-done",
        "without",
        "waiting",
    ])
    .ok();
    std::thread::sleep(std::time::Duration::from_millis(500));
    s.ctx(&["type", "swordfsh", "into", "Login"]).ok();
    screen_shows(&s, "Login", "raw-done");
    // Text that shows on screen is logged in full.
    s.ctx(&["run", "in", "Login", "cat", "without", "waiting"]).ok();
    std::thread::sleep(std::time::Duration::from_millis(500));
    s.ctx(&["type", "plain words", "into", "Login", "then", "press", "enter"]).ok();
    screen_shows(&s, "Login", "plain words");
    s.ctx(&["press", "ctrl-c", "in", "Login"]).ok();
    std::thread::sleep(std::time::Duration::from_millis(2500)); // unseen text is hidden after 2 s

    let o = s.ctx(&["list", "activity", "in", "Login", "as", "json"]).ok().stdout.clone();
    let v: serde_json::Value = serde_json::from_str(&o).unwrap();
    let entries = v["entries"].as_array().unwrap();
    let hidden: Vec<&str> =
        entries.iter().filter(|e| e["typed_hidden"] == true).map(|e| e["sentence"].as_str().unwrap()).collect();
    assert_eq!(hidden.len(), 2, "{o}");
    assert!(hidden.contains(&"ctx type [hidden] into tab 1 then press enter"), "{o}");
    assert!(hidden.contains(&"ctx type [hidden] into tab 1"), "{o}");
    assert!(entries.iter().any(|e| e["typed"] == "plain words"), "{o}");
    s.ctx(&["close", "Login", "without", "asking"]).ok();
    // Nowhere on disk: not the activity log, not the tab's record.
    let log = std::fs::read_to_string(s.path("data/activity.log")).unwrap();
    let h = ctx_store_history(&s.path("data/tabs/1.ctxlog"));
    for secret in ["hunter2", "swordfsh"] {
        assert!(!o.contains(secret) && !log.contains(secret) && !h.contains(secret), "{secret} was saved");
    }
    assert!(log.contains("plain words"));
}

/// Wait (up to 5 s) until the tab's screen shows `text`, which may be there already.
fn screen_shows(s: &Server, tab: &str, text: &str) {
    for _ in 0..50 {
        if s.ctx(&["read", "screen", "in", tab]).stdout.contains(text) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("{text:?} didn't appear in {tab}: {}", s.ctx(&["read", "screen", "in", tab]).stdout);
}

/// Every record of a tab, decoded, as text (for checking what was saved).
fn ctx_store_history(path: &std::path::Path) -> String {
    let (records, _) = ctx_store::record::read_records(path).unwrap();
    format!("{records:?}")
}

#[test]
fn a_copy_keeps_folder_exported_variables_and_history() {
    let s = Server::start("copy");
    s.ctx(&["open", "tab", "named", "Src", "at", "/tmp"]).ok();
    s.ctx(&["open", "tab", "named", "Other"]).ok();
    s.ctx(&["run", "in", "Src", "export KEEP=kept; LOCAL=not-exported; cd /usr; echo first-command"]).ok();
    s.ctx(&["run", "in", "Src", "sleep 600", "without", "waiting"]).ok();
    // A copy of a busy tab: same folder and exported variables, its history, nothing running.
    let o = s.ctx(&["open", "tab", "like", "Src"]).ok().stdout.clone();
    assert!(o.contains("tab 3 \"Src 2\"") && o.contains("Copied from tab 1"), "{o}");
    let o = s.ctx(&["run", "in", "Src 2", "echo $KEEP-$LOCAL; pwd"]).ok().stdout.clone();
    assert_eq!(o, "kept-\n/usr\n");
    // Tabs an agent opens (the tests run as one) have no pager to wait on.
    assert_eq!(s.ctx(&["run", "in", "Src 2", "echo $PAGER $GIT_PAGER"]).ok().stdout, "cat cat\n");
    // …and a comment is a comment, whatever is in it.
    let noted = "# it isn't part of the command\necho noted";
    assert_eq!(s.ctx(&["run", "in", "Src 2", noted, "within", "20", "seconds"]).ok().stdout, "noted\n");
    let o = s.ctx(&["run", "in", "Src 2", "fc -ln 1"]).ok().stdout.clone();
    assert!(o.contains("echo first-command") && o.contains("sleep 600"), "{o}");
    let screen = s.ctx(&["read", "Src 2"]).ok().stdout.clone();
    assert!(screen.contains("like tab 1 \"Src\": same folder, exported variables and history"), "{screen}");
    // Beside the tab it copies; a copy of a copy takes the next number.
    let list = s.ctx(&["list", "tabs"]).ok().stdout.clone();
    let at = |n: &str| list.find(n).unwrap();
    assert!(at("\"Src\"") < at("\"Src 2\"") && at("\"Src 2\"") < at("\"Other\""), "{list}");
    assert!(s.ctx(&["open", "tab", "like", "Src 2"]).ok().stdout.contains("\"Src 3\""));
    // A name and a folder can still be given; a window can't be a copy.
    let o = s.ctx(&["open", "tab", "like", "tab", "1", "named", "Elsewhere", "at", "/"]).ok().stdout.clone();
    assert!(o.contains("\"Elsewhere\"") && o.contains(" at /."), "{o}");
    assert_ne!(s.ctx(&["open", "window", "like", "Src"]).code, 0);
    s.ctx(&["press", "ctrl-c", "in", "Src"]).ok();
}

#[test]
fn child_tabs_stay_under_their_parent() {
    let s = Server::start("tree");
    s.ctx(&["open", "tab", "named", "Root"]).ok();
    s.ctx(&["open", "tab", "named", "Other"]).ok();
    s.ctx(&["open", "tab", "under", "Root", "named", "Kid"]).ok();
    s.ctx(&["open", "tab", "under", "Kid", "named", "Grandkid"]).ok();
    s.ctx(&["open", "tab", "under", "Root", "named", "Kid2"]).ok();
    // After the parent's last descendant, indented by depth; JSON names the parent.
    let list = s.ctx(&["list", "tabs"]).ok().stdout.clone();
    let at = |n: &str| list.find(n).unwrap();
    assert!(at("\"Root\"") < at("\"Kid\"") && at("\"Kid\"") < at("\"Grandkid\""), "{list}");
    assert!(at("\"Grandkid\"") < at("\"Kid2\"") && at("\"Kid2\"") < at("\"Other\""), "{list}");
    assert!(list.contains("\n      tab 4 \"Grandkid\""), "{list}");
    let json: serde_json::Value = serde_json::from_str(&s.ctx(&["list", "tabs", "as", "json"]).ok().stdout).unwrap();
    let tabs = json["windows"][0]["tabs"].as_array().unwrap();
    let parent_of = |n: &str| tabs.iter().find(|t| t["name"] == n).unwrap()["parent"].clone();
    assert_eq!(parent_of("Kid"), serde_json::json!(1));
    assert_eq!(parent_of("Grandkid"), serde_json::json!(3));
    assert_eq!(parent_of("Root"), serde_json::Value::Null);
    // The record says so; a copy under a tab works too; a window can't be under a tab.
    assert!(s.ctx(&["read", "Kid"]).ok().stdout.contains("[under tab 1 \"Root\"]"));
    s.ctx(&["open", "tab", "like", "Kid", "under", "Kid", "named", "Kid copy"]).ok();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&s.ctx(&["list", "tabs", "as", "json"]).ok().stdout).unwrap()
            ["windows"][0]["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "Kid copy")
            .unwrap()["parent"],
        serde_json::json!(3)
    );
    assert_ne!(s.ctx(&["open", "window", "under", "Root"]).code, 0);
    // Closing a parent leaves its children; they become roots.
    s.ctx(&["close", "Root", "without", "asking"]).ok();
    let json: serde_json::Value = serde_json::from_str(&s.ctx(&["list", "tabs", "as", "json"]).ok().stdout).unwrap();
    let kid = json["windows"][0]["tabs"].as_array().unwrap().iter().find(|t| t["name"] == "Kid").unwrap().clone();
    assert_eq!(kid["parent"], serde_json::Value::Null);
}

/// The tree a Claude session makes: its shell tab under the tab Claude runs in, a `CTX_SHELL`
/// terminal under that, and for a subagent a tab following its transcript with its own shell tab.
/// A stand-in for ctx-chat-sessions (a program of its own, which ctx's CI doesn't have): it writes
/// down what it's asked and by which process, and follows a session until ctrl-c. Returns the PATH
/// it's on, and what it writes.
fn stand_in_for_chat_sessions(s: &Server) -> (String, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let (dir, asked) = (s.home.join("bin"), s.home.join("asked"));
    std::fs::create_dir_all(&dir).unwrap();
    let program = dir.join("ctx-chat-sessions");
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\n[ \"$1\" = follow ] || exit 0\ntrap 'echo \"[session finished]\"; exit' INT\necho \"following $3\"\nwhile :; do sleep 0.1; done\n",
        asked.display()
    );
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    (format!("{}:/usr/bin:/bin", dir.display()), asked)
}

#[test]
fn the_end_of_a_turn_starts_a_save_and_nobody_waits_for_it() {
    let s = Server::start("chat-saves");
    let (path, asked) = stand_in_for_chat_sessions(&s);
    let claude = |event: &str| serde_json::json!({"hook_event_name": event, "session_id": "abc", "agent_id": "a1"});
    let calls = [
        ("claude", claude("Stop"), ""),
        ("claude", claude("SubagentStop"), ""),
        ("claude", claude("SessionEnd"), ""),
        (
            "antigravity",
            serde_json::json!({"hookEventName": "Stop", "conversationId": "abc"}),
            "{\"decision\":\"stop\"}\n",
        ),
        ("codex", claude("Stop"), "{}\n"),
        ("pi", serde_json::json!({"event": "turn_end"}), "{}\n"),
        ("pi", serde_json::json!({"event": "end", "session_id": "abc"}), "{}\n"),
    ];
    for (n, (agent, input, reply)) in calls.iter().enumerate() {
        let start = std::time::Instant::now();
        let o = s.ctx_with(&[("PATH", &path)], &["hook", agent], Some(&input.to_string()));
        assert_eq!(o.ok().stdout, *reply, "{agent} {input}");
        assert!(start.elapsed() < Duration::from_millis(1500), "{agent} waited {:?}", start.elapsed());
        let said = || std::fs::read_to_string(&asked).unwrap_or_default();
        while said().lines().count() <= n && start.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(said(), "save new sessions\n".repeat(n + 1), "{agent} {input}");
    }
}

#[test]
fn claude_subagents_and_ctx_shell_get_their_own_tabs() {
    let s = Server::start("subagents");
    s.ctx(&["open", "tab", "named", "Where Claude runs"]).ok();
    let session = "abc12345-xyz";
    let transcript = s.home.join(".claude/projects/-w").join(format!("{session}.jsonl"));
    let env = [("CLAUDE_CODE_SESSION_ID", session), ("CTX_TAB", "1")];
    let cwd_file = s.home.join("claude-cwd");
    let quote = |c: &str| format!("'{}'", c.replace('\'', "'\"'\"'"));
    let call = |command: &str, agent: Option<&str>| {
        let mut input = serde_json::json!({
            "session_id": session, "tool_name": "Bash", "cwd": "/tmp", "transcript_path": transcript,
            "tool_input": {"command": command, "timeout": 20000},
        });
        if let Some(a) = agent {
            input["agent_id"] = a.into();
            input["agent_type"] = "Explore".into();
        }
        s.ctx_with(&env, &["hook", "claude"], Some(&input.to_string())).ok();
        let line = format!(
            "source /nowhere/shell-snapshots/snapshot-zsh-1-x.sh 2>/dev/null || true && eval {} < /dev/null && pwd -P >| {}",
            quote(command),
            cwd_file.display()
        );
        s.ctx_with(&env, &["hook", "claude-shell", &line], None)
    };
    let json =
        || -> serde_json::Value { serde_json::from_str(&s.ctx(&["list", "tabs", "as", "json"]).ok().stdout).unwrap() };
    let tab = |name: &str| {
        json()["windows"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|w| w["tabs"].as_array().unwrap().clone())
            .find(|t| t["name"] == name)
    };
    let parent_name = |name: &str| {
        let p = tab(name).unwrap_or_else(|| panic!("no tab {name}: {}", json()))["parent"].as_u64()?;
        json()["windows"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|w| w["tabs"].as_array().unwrap().clone())
            .find(|t| t["number"] == p)
            .and_then(|t| t["name"].as_str().map(str::to_string))
    };
    assert_eq!(call("export V=kept; echo main", None).stdout, "main\n");
    assert_eq!(parent_name("Claude abc12345").as_deref(), Some("Where Claude runs"));
    // CTX_SHELL: a terminal of the session's own, a copy of it, kept between calls.
    let o = call("CTX_SHELL=srv echo $V; cd /usr", None);
    assert_eq!(o.stdout, "kept\n", "{}", o.stderr);
    assert_eq!(call("CTX_SHELL=srv pwd", None).stdout, "/usr\n");
    assert_eq!(
        std::fs::read_to_string(&cwd_file).unwrap(),
        format!("{}\n", s.home.canonicalize().unwrap().display()),
        "Claude keeps its folder"
    );
    assert_eq!(parent_name("Claude abc12345 - srv").as_deref(), Some("Claude abc12345"));
    let home = s.home.canonicalize().unwrap().display().to_string();
    assert_eq!(call("pwd -P", None).stdout, format!("{home}\n"), "the session tab kept its own folder");
    // A subagent: SubagentStart opens a tab following its transcript; its commands run in its shell tab.
    let agent = "a1b2c3d4e5";
    let (path, asked) = stand_in_for_chat_sessions(&s);
    let env = [env[0], env[1], ("PATH", path.as_str())];
    let start = serde_json::json!({"hook_event_name": "SubagentStart", "session_id": session, "agent_id": agent,
        "agent_type": "Explore", "transcript_path": transcript, "cwd": "/tmp"});
    s.ctx_with(&env, &["hook", "claude"], Some(&start.to_string())).ok();
    let sub = "Claude abc12345 Explore a1b2c3";
    assert_eq!(parent_name(sub).as_deref(), Some("Claude abc12345"));
    screen_shows(&s, sub, "following ");
    let subagents = transcript.with_extension("").join("subagents");
    let follow = format!("follow session {}\n", subagents.join(format!("agent-{agent}.jsonl")).display());
    assert_eq!(std::fs::read_to_string(&asked).unwrap(), follow);
    assert_eq!(call("echo from-subagent", Some(agent)).stdout, "from-subagent\n");
    assert_eq!(parent_name(&format!("{sub} shell")).as_deref(), Some(sub), "{}", s.ctx(&["list", "tabs"]).stdout);
    // Its tabs follow the session tab in the window: session, its terminal and subagent, then others.
    let names: Vec<String> = json()["windows"][0]["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect();
    let at = |n: &str| names.iter().position(|x| x == n).unwrap();
    assert!(
        at("Where Claude runs") < at("Claude abc12345")
            && at("Claude abc12345") < at(sub)
            && at(sub) < at(&format!("{sub} shell")),
        "{names:?}"
    );
    // SubagentStop: the transcript tab stops following and says so, and closes with the shell tab.
    let numbers = [tab(sub), tab(&format!("{sub} shell"))].map(|t| t.unwrap()["number"].to_string());
    let stop = serde_json::json!({"hook_event_name": "SubagentStop", "session_id": session, "agent_id": agent, "agent_type": "Explore"});
    s.ctx_with(&env, &["hook", "claude"], Some(&stop.to_string())).ok();
    let started = std::time::Instant::now();
    while tab(sub).is_some() || tab(&format!("{sub} shell")).is_some() {
        assert!(started.elapsed() < Duration::from_secs(10), "{}", s.ctx(&["list", "tabs"]).stdout);
        std::thread::sleep(Duration::from_millis(50));
    }
    for (n, text) in numbers.iter().zip(["[session finished]", "from-subagent"]) {
        let record = s.ctx(&["read", "everything", "in", "tab", n]).ok().stdout.clone();
        assert!(record.contains(text), "{record}");
    }
    // Without the program, the tab says what to install.
    if !["/usr/local/bin", "/usr/bin"].iter().any(|d| Path::new(d).join("ctx-chat-sessions").exists()) {
        let mut start = start;
        start["agent_id"] = "b1b2c3d4e5".into();
        s.ctx_with(&[env[0], env[1], ("PATH", "/usr/bin:/bin")], &["hook", "claude"], Some(&start.to_string())).ok();
        screen_shows(&s, "Claude abc12345 Explore b1b2c3", "install ctx-chat-sessions: https://github.com/");
    }
}

#[test]
fn claude_calls_run_in_the_session_tab_through_the_shell_wrapper() {
    let s = Server::start("hook-copies");
    let cwd_file = s.home.join("claude-cwd");
    // As Claude Code quotes a command for `eval`.
    let quote = |c: &str| format!("'{}'", c.replace('\'', "'\"'\"'"));
    let session = [("CLAUDE_CODE_SESSION_ID", "abc12345-xyz")];
    // What Claude Code does for a Bash call: the hook (which must leave the call as written, or auto
    // mode refuses it), then its shell line through the wrapper.
    let call = |command: &str, background: bool| {
        let input = serde_json::json!({
            "session_id": "abc12345-xyz", "tool_name": "Bash", "cwd": "/tmp",
            "tool_input": {"command": command, "run_in_background": background, "timeout": 20000},
        });
        assert_eq!(s.ctx_in(&["hook", "claude"], Some(&input.to_string())).ok().stdout, "");
        let line = format!(
            "source /nowhere/shell-snapshots/snapshot-zsh-1-x.sh 2>/dev/null || true && eval {} < /dev/null && pwd -P >| {}",
            quote(command),
            cwd_file.display()
        );
        s.ctx_with(&session, &["hook", "claude-shell", &line], None)
    };
    let tabs = || s.ctx(&["list", "tabs"]).ok().stdout.clone();
    let o = call("export SESSION_VAR=1; cd /usr; echo ready", false);
    assert_eq!((o.code, o.stdout.as_str()), (0, "ready\n"), "{}", o.stderr);
    assert!(tabs().contains("\"Claude abc12345\""));
    // Claude learns the folder the tab ended in.
    assert_eq!(std::fs::read_to_string(&cwd_file).unwrap(), "/usr\n");
    // Exit codes come back; quotes, heredocs and newlines arrive as written.
    assert_eq!(call("echo \"it's\"; sh -c 'exit 4'", false).code, 4);
    let o = call("cat <<'EOF'\nAMD's \"claim\" $HOME\nEOF", false);
    assert_eq!(o.stdout, "AMD's \"claim\" $HOME\n", "{}", o.stderr);
    // The session tab stands in for the agent's own shell, which has no job control: no job notices.
    assert_eq!(call("sleep 0.2 & wait; echo after", false).stdout, "after\n", "no \"[1] <pid>\" or done lines");
    // A background call gets its own copy, named for the command, and follows it to its end; the
    // session tab stays free.
    let o = call("sleep 1; echo bg-done; sh -c 'exit 5'", true);
    assert!(o.stdout.starts_with("(running in tab \"Claude abc12345 - sleep 1 echo bg-done sh -c\""), "{}", o.stdout);
    assert!(o.stdout.ends_with("bg-done\n"), "{}", o.stdout);
    assert_eq!(o.code, 5);
    assert_eq!(call("echo $SESSION_VAR", false).stdout, "1\n");
    // Stopping the background task (Claude ends the wrapper) stops its command.
    let line = format!(
        "source /x/shell-snapshots/snapshot-zsh-1.sh && eval 'sleep 600; echo never' < /dev/null && pwd -P >| {}",
        cwd_file.display()
    );
    let note = serde_json::json!({"session_id": "abc12345-xyz", "tool_name": "Bash",
        "tool_input": {"command": "sleep 600; echo never", "run_in_background": true}});
    s.ctx_in(&["hook", "claude"], Some(&note.to_string())).ok();
    let mut cmd = std::process::Command::new(common::ctx_bin());
    s.envs(&mut cmd);
    let mut task = cmd
        .args(["hook", "claude-shell", &line])
        .envs(session)
        .current_dir(&s.home)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let bg = "Claude abc12345 - sleep 600 echo never";
    let busy = || tabs().lines().any(|l| l.contains(&format!("\"{bg}\"")) && l.contains("busy: sleep 600"));
    let started = std::time::Instant::now();
    while !busy() && started.elapsed().as_secs() < 10 {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(busy(), "{}", tabs());
    unsafe { libc::kill(task.id() as i32, libc::SIGTERM) };
    assert_eq!(task.wait().unwrap().code(), Some(128 + libc::SIGTERM));
    s.ctx(&["wait", "until", bg, "is", "idle", "within", "5", "seconds"]).ok();
    // A foreground call that outlives Claude's wait is Claude's to move to the background: ctx keeps
    // following it, having said which tab it's in. The next call goes to a copy (with the session's
    // variables) instead of failing.
    let start_in = |id: &str, command: &str, timeout_ms: Option<u64>| {
        if let Some(ms) = timeout_ms {
            let note = serde_json::json!({"session_id": "abc12345-xyz", "tool_name": "Bash",
                "tool_input": {"command": command, "timeout": ms}});
            s.ctx_in(&["hook", "claude"], Some(&note.to_string())).ok();
        }
        let line = format!(
            "source /x/shell-snapshots/snapshot-zsh-1.sh && eval {} < /dev/null && pwd -P >| {}",
            quote(command),
            cwd_file.display()
        );
        let mut cmd = std::process::Command::new(common::ctx_bin());
        s.envs(&mut cmd);
        cmd.args(["hook", "claude-shell", &line])
            .env("CLAUDE_CODE_SESSION_ID", id)
            .current_dir(&s.home)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let start = |command: &str, timeout_ms: Option<u64>| start_in("abc12345-xyz", command, timeout_ms);
    let o = start("sleep 4; echo outlived", Some(2000)).wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(text.starts_with("(running in tab \"Claude abc12345\"; ctx read"), "{text}");
    assert!(text.ends_with("outlived\n") && o.status.success(), "{text}");
    // Calls made at once each run, whichever tab they first picked.
    // The second round's are a session's first calls, so they also race to open its tab.
    for id in ["abc12345-xyz", "f1257ca1-new"] {
        let at_once: Vec<_> =
            (0..4).map(|i| start_in(id, &format!("sleep 0.5; echo call-{i} $TERM_PROGRAM"), None)).collect();
        for (i, c) in at_once.into_iter().enumerate() {
            let o = c.wait_with_output().unwrap();
            let err = String::from_utf8_lossy(&o.stderr).into_owned();
            assert_eq!(String::from_utf8_lossy(&o.stdout), format!("call-{i} ctx\n"), "in {id}: {err}");
        }
    }
    // Interrupting a foreground call stops its command.
    let mut long = start("sleep 601", None);
    let runs = || tabs().lines().any(|l| l.contains("busy: ") && l.contains("sleep 601"));
    let started = std::time::Instant::now();
    while !runs() && started.elapsed().as_secs() < 10 {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(runs(), "{}", tabs());
    unsafe { libc::kill(long.id() as i32, libc::SIGTERM) };
    assert_eq!(long.wait().unwrap().code(), Some(128 + libc::SIGTERM));
    s.ctx(&["wait", "until", "Claude abc12345", "is", "idle", "within", "5", "seconds"]).ok();
    let mut busy_tab = start("sleep 600", None);
    let started = std::time::Instant::now();
    while !tabs().contains("busy: sleep 600") && !tabs().contains("&& sleep 600") && started.elapsed().as_secs() < 10 {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(call("echo $SESSION_VAR", false).stdout, "1\n");
    assert!(tabs().contains("\"Claude abc12345 2\""));
    // Anything that isn't a Bash call (a hook, the status line, an MCP server), a single ctx
    // sentence, or a line without a session runs as Claude would have run it, in no tab.
    let before = tabs();
    let plain = s.ctx_with(&session, &["hook", "claude-shell", "echo plain-$((1+1))"], None);
    assert_eq!(plain.stdout, "plain-2\n");
    // (The single ctx sentence finds the ctx under test, as an agent finds its own on PATH.)
    let path =
        format!("{}:{}", common::ctx_bin().parent().unwrap().display(), std::env::var("PATH").unwrap_or_default());
    let note = serde_json::json!({"session_id": "abc12345-xyz", "tool_name": "Bash", "tool_input": {"command": "ctx list tabs"}});
    s.ctx_in(&["hook", "claude"], Some(&note.to_string())).ok();
    let line = format!("true && eval 'ctx list tabs' < /dev/null && pwd -P >| {}", cwd_file.display());
    let o = s.ctx_with(&[session[0], ("PATH", &path)], &["hook", "claude-shell", &line], None);
    assert!(o.stdout.contains("\"Claude abc12345\""), "{}{}", o.stdout, o.stderr);
    let line = format!("true && eval 'echo alone' && pwd -P >| {}", cwd_file.display());
    let alone = s.ctx_with(&[("CLAUDE_CODE_SESSION_ID", "")], &["hook", "claude-shell", &line], None);
    assert_eq!(alone.stdout, "alone\n");
    assert_eq!(tabs(), before);
    s.ctx(&["press", "ctrl-c", "in", "Claude abc12345"]).ok();
    busy_tab.wait().unwrap();
}

/// A session that was open when ctx was uninstalled still has the wrapper in its environment.
#[test]
fn the_claude_shell_wrapper_runs_commands_without_ctx() {
    let wrapper = concat!(env!("CARGO_MANIFEST_DIR"), "/../integrations/claude/bin/ctx-shell");
    let run = |line: &str| {
        let o =
            std::process::Command::new("/bin/sh").args([wrapper, line]).env("PATH", "/usr/bin:/bin").output().unwrap();
        (o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned())
    };
    assert_eq!(run("echo \"it's $((1+1))\"; exit 4"), (Some(4), "it's 2\n".into()));
    let bash = "source /nowhere/shell-snapshots/snapshot-bash-1.sh 2>/dev/null || true && echo ${BASH_VERSION:+bash}";
    assert_eq!(run(bash), (Some(0), "bash\n".into()));
}

#[test]
fn reopen_tabs_from_last_session_after_a_crash_and_a_clean_stop() {
    let mut s = Server::start("last-session");
    s.ctx(&["open", "window", "named", "Work", "at", "/tmp"]).ok();
    s.ctx(&["open", "tab", "named", "One", "at", "/usr", "in", "window", "Work"]).ok();
    s.ctx(&["open", "tab", "named", "Two", "at", "/tmp", "in", "window", "Work"]).ok();
    s.ctx(&["run", "in", "One", "export SESSION_KEEP=yes"]).ok();
    s.ctx(&["run", "in", "One", "true"]).ok();
    // (A command is over a moment before its shell is back at the prompt.)
    let list = || s.ctx(&["list", "tabs"]).ok().stdout.clone();
    let before = (0..50)
        .map(|_| list())
        .find(|l| {
            !l.contains("busy") || {
                std::thread::sleep(std::time::Duration::from_millis(100));
                false
            }
        })
        .expect("every tab idle within 5 seconds");
    // A crash: nothing comes back by itself (reopen_on_launch = ask).
    s.kill_hard();
    s.spawn();
    let after_crash = s.ctx(&["list", "tabs"]).ok().stdout.clone();
    assert!(!after_crash.contains("\"One\""), "{after_crash}");
    let o = s.ctx(&["reopen", "tabs", "from", "last", "session"]).ok().stdout.clone();
    assert!(o.starts_with("Reopened 3 tabs from the last session"), "{o}");
    let again = s.ctx(&["list", "tabs"]).ok().stdout.clone();
    // (A reopened tab shows its recorded folder until its shell reports where it is.)
    let same = |s: &str| s.replace("/private/tmp", "/tmp");
    assert_eq!(same(&again), same(&before), "same tabs, numbers, names, folders and window");
    assert_eq!(s.ctx(&["run", "in", "One", "echo $SESSION_KEEP"]).ok().stdout, "yes\n");
    // Running it again finds nothing to do.
    let o = s.ctx(&["reopen", "tabs", "from", "the", "last", "session"]).ok().stdout.clone();
    assert_eq!(o.trim(), "Every tab from the last session is already open.");
    // One tab closed by hand isn't part of the next session; a clean stop (SIGTERM) is.
    s.ctx(&["close", "Two", "without", "asking"]).ok();
    s.stop();
    s.spawn();
    let o = s.ctx(&["reopen", "tabs", "from", "last", "session"]).ok().stdout.clone();
    assert!(o.starts_with("Reopened 2 tabs from the last session"), "{o}");
    assert!(!s.ctx(&["list", "tabs"]).ok().stdout.contains("\"Two\""));
    // …and a tab closed by hand comes back on its own.
    s.ctx(&["reopen", "tab", "3"]).ok();
    assert!(s.ctx(&["list", "tabs"]).ok().stdout.contains("tab 3 \"Two\""));
}

#[test]
fn ctx_folders_are_made_and_in_every_tabs_environment() {
    let s = Server::start("folders");
    for f in ["Agents", "Context", "Workspaces"] {
        assert!(s.home.join(f).is_dir(), "{f} wasn't made");
    }
    s.ctx(&["open", "tab", "named", "Env", "at", "/tmp"]).ok();
    let o = s.ctx(&["run", "in", "Env", "echo $CTX_AGENTS $CTX_CONTEXT $CTX_WORKSPACES"]).ok().stdout.clone();
    let h = s.home.display();
    assert_eq!(o, format!("{h}/Agents {h}/Context {h}/Workspaces\n"));
}

#[test]
fn an_agent_in_your_tab_opens_its_tabs_out_of_your_window() {
    let s = Server::start("agent-window");
    // In a window of its own: the test may itself run under an agent, whose tabs go to "Agents".
    s.ctx(&["open", "tab", "in", "new", "window", "named", "Mine", "at", "/tmp"]).ok();
    let ctx = common::ctx_bin().display().to_string();
    let agent_opens = |name: &str| {
        s.ctx(&["run", "in", "Mine", &format!("CTX_AGENT_NAME=claude '{ctx}' open tab named {name}")]).ok();
        let o = s.ctx(&["list", "tabs"]).ok().stdout.clone();
        let window =
            o.lines().take_while(|l| !l.contains(&format!("\"{name}\""))).filter(|l| l.starts_with("window")).last();
        window.unwrap_or_default().to_string()
    };
    assert!(agent_opens("Helper").ends_with("\"Agents\""));
    // You still get yours beside you.
    s.ctx(&["run", "in", "Mine", &format!("'{ctx}' open tab named Yours")]).ok();
    let o = s.ctx(&["list", "tabs"]).ok().stdout.clone();
    let mine = o.lines().take_while(|l| !l.contains("\"Mine\"")).filter(|l| l.starts_with("window")).last().unwrap();
    let yours = o.lines().take_while(|l| !l.contains("\"Yours\"")).filter(|l| l.starts_with("window")).last().unwrap();
    assert_eq!(mine, yours, "{o}");
}

#[test]
fn reopened_tabs_go_back_to_their_windows_and_agents_tabs_to_theirs() {
    let mut s = Server::start("reopen-windows");
    let ctx = common::ctx_bin().display().to_string();
    // The test is an agent: "Seed" is an agent's tab; it opens two of yours, each in a window.
    s.ctx(&["open", "tab", "named", "Seed", "at", "/tmp"]).ok();
    for name in ["Left", "Right"] {
        let you = format!("env -u CTX_AGENT_NAME '{ctx}' open tab in new window named {name} at /tmp");
        s.ctx(&["run", "in", "Seed", &you]).ok();
    }
    let window_of = |list: &str, name: &str| {
        list.lines()
            .take_while(|l| !l.contains(&format!("\"{name}\"")))
            .filter(|l| l.starts_with("window"))
            .last()
            .unwrap_or_default()
            .to_string()
    };
    let before = s.ctx(&["list", "tabs"]).ok().stdout.clone();
    let (a, b) = (window_of(&before, "Left"), window_of(&before, "Right"));
    assert!(a != b && !a.is_empty(), "{before}");
    let number = |name: &str| {
        let l = before.lines().find(|l| l.contains(&format!("\"{name}\""))).unwrap();
        l.split_whitespace().nth(1).unwrap().to_string()
    };
    let tabs: Vec<String> = ["Seed", "Left", "Right"].iter().map(|n| number(n)).collect();
    s.kill_hard();
    s.spawn();
    for t in &tabs {
        s.ctx(&["reopen", "tab", t]).ok();
    }
    let after = s.ctx(&["list", "tabs"]).ok().stdout.clone();
    assert_eq!((window_of(&after, "Left"), window_of(&after, "Right")), (a, b), "{after}");
    assert!(window_of(&after, "Seed").ends_with("\"Agents\""), "{after}");
}

#[test]
fn agents_commands_stay_out_of_your_shell_history() {
    let s = Server::start("agent-history");
    std::fs::write(s.home.join(".zshrc"), "HISTFILE=~/.hist\nHISTSIZE=100\nSAVEHIST=100\nsetopt share_history\n")
        .unwrap();
    let ctx = common::ctx_bin().display().to_string();
    // The test is an agent; it opens a tab for you from inside its own.
    s.ctx(&["open", "tab", "named", "Agent", "at", "/tmp"]).ok();
    s.ctx(&["run", "in", "Agent", &format!("env -u CTX_AGENT_NAME '{ctx}' open tab named Yours at /tmp")]).ok();
    s.ctx(&["run", "in", "Agent", "echo agent-ran-this"]).ok();
    s.ctx(&["run", "in", "Yours", "echo you-ran-this"]).ok();
    let yours = std::fs::read_to_string(s.home.join(".hist")).unwrap_or_default();
    assert!(yours.contains("you-ran-this") && !yours.contains("agent-ran-this"), "{yours}");
    let agents = std::fs::read_to_string(s.dir.join("data/agent-history.zsh")).unwrap_or_default();
    assert!(agents.contains("agent-ran-this") && !agents.contains("you-ran-this"), "{agents}");
}

/// `ctx piped` (what fence's door runs SSH commands through): the program's pipes pass
/// through byte for byte, as without ctx, and a piped tab shows them, can't be typed into, and
/// records the run as a command with its exit status.
#[test]
fn piped_programs_keep_their_pipes_and_show_in_a_tab() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let s = Server::start("piped");
    let piped = |script: &str, input: &[u8]| {
        let mut cmd = Command::new(common::ctx_bin());
        cmd.args(["piped", "sh", "-c", script])
            .current_dir(&s.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        s.envs(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let input = input.to_vec();
        let feeder = std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
        let out = child.wait_with_output().unwrap();
        feeder.join().unwrap();
        out
    };
    // A first line, then a 10,001-byte line and more until the end of input; errors apart; the
    // exit status passed on.
    let mut input = b"first line\n".to_vec();
    input.extend(std::iter::repeat_n(b'x', 10_000));
    input.extend(b"\nlast\n");
    let out = piped("IFS= read -r first; echo \"got: $first\"; wc -c | tr -d ' '; echo oops >&2; exit 3", &input);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "got: first line\n10006\n");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "oops\n");
    assert_eq!(out.status.code(), Some(3));
    // Binary data both ways, unchanged.
    let bin: Vec<u8> = (0..200_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    let out = piped("cat", &bin);
    assert!(out.stdout == bin, "binary data changed: {} bytes back", out.stdout.len());
    assert_eq!(out.status.code(), Some(0));

    // Each run's tab closes once the server has shown all of it.
    let start = std::time::Instant::now();
    while s.ctx(&["list", "tabs"]).stdout.contains("tab ") && start.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // The first run's tab: its command line, what went in (dimmed) and out, and how it ended.
    let o = s.ctx(&["list", "commands", "in", "tab", "1", "as", "json"]).ok().stdout.clone();
    let v: serde_json::Value = serde_json::from_str(&o).unwrap();
    let c = &v["commands"][0];
    assert!(c["command"].as_str().unwrap().starts_with("sh -c 'IFS= read"), "{c}");
    assert_eq!(c["exit_status"], 3, "{c}");
    let text = s.ctx(&["read", "everything", "in", "tab", "1"]).ok().stdout.clone();
    assert!(text.contains("first line") && text.contains("got: first line") && text.contains("oops"), "{text}");
    // The second run's tab says how much binary data passed instead of showing it (its record
    // may still be catching up when the run's command has ended).
    let total = |text: &str, what: &str| -> u64 {
        text.lines()
            .filter_map(|l| {
                l.trim().strip_prefix('[')?.strip_suffix(&format!(" bytes of binary {what}]"))?.parse::<u64>().ok()
            })
            .sum()
    };
    let start = std::time::Instant::now();
    let mut text = String::new();
    while start.elapsed() < std::time::Duration::from_secs(10) {
        text = s.ctx(&["read", "everything", "in", "tab", "2"]).ok().stdout.clone();
        if (total(&text, "input"), total(&text, "output")) == (200_000, 200_000) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!((total(&text, "input"), total(&text, "output")), (200_000, 200_000), "{text}");

    // While it runs, the tab can't be typed into.
    let mut cmd = Command::new(common::ctx_bin());
    cmd.args(["piped", "sleep", "5"]).current_dir(&s.home).stdin(Stdio::null()).stdout(Stdio::null());
    s.envs(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    let mut refused = None;
    for _ in 0..50 {
        let o = s.ctx(&["run", "in", "tab", "3", "echo hi"]);
        if o.stderr.contains("runs on pipes") {
            refused = Some(o);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
    let o = refused.expect("tab 3 should refuse typing");
    assert_ne!(o.code, 0);

    // A program that ends while its input is still open (an SSH client whose stdin nobody
    // closes) ends the command, as it would without ctx.
    let mut cmd = Command::new(common::ctx_bin());
    cmd.args(["piped", "sh", "-c", "echo done"])
        .current_dir(&s.home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    s.envs(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    let held = child.stdin.take();
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break Some(st);
        }
        if start.elapsed() > std::time::Duration::from_secs(10) {
            let _ = child.kill();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    drop(held);
    assert_eq!(status.and_then(|s| s.code()), Some(0), "ctx piped waited for an input nobody closed");
}

#[test]
fn piped_programs_run_under_the_accounts_one_server() {
    use std::process::{Command, Stdio};
    let s = Server::start("piped-server");
    let piped = |args: &[&str]| {
        let mut cmd = Command::new(common::ctx_bin());
        cmd.arg("piped")
            .args(args)
            .current_dir(&s.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        s.envs(&mut cmd);
        cmd
    };
    // The program's parent is the server's piped runner, whose parent is the server: every
    // program of the account is the server's, whichever command asked (SPEC, "Agents run in ctx
    // tabs"), so programs that different logins started can see and signal each other.
    let out = piped(&["sh", "-c", "ps -o ppid= -p $PPID"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), s.pid().to_string(), "{out:?}");
    // The environment it was asked with, exactly; the exit status, unchanged.
    let mut cmd = piped(&["sh", "-c", "echo $CTX_PIPED_PROBE; exit 7"]);
    cmd.env("CTX_PIPED_PROBE", "from the asker");
    let out = cmd.output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "from the asker\n");
    assert_eq!(out.status.code(), Some(7));
    // A signal to the command reaches the program (sshd's hangup, a stop from Paperclip).
    let child = piped(&["sh", "-c", "trap 'echo got term; exit 5' TERM; while :; do sleep 0.1; done"]).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(800));
    // SAFETY: kill on our own child.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let out = child.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "got term\n");
    assert_eq!(out.status.code(), Some(5));
    // One server per account: a second one refuses while the first holds the lock.
    let mut cmd = Command::new(common::ctx_bin());
    cmd.arg("server").stdout(Stdio::piped()).stderr(Stdio::piped());
    s.envs(&mut cmd);
    let out = cmd.output().unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("already running"), "{out:?}");
}

#[test]
fn a_folder_named_by_a_link_finds_what_ran_in_it() {
    let s = Server::start("linkfolder");
    std::fs::create_dir_all(s.home.join("real")).unwrap();
    std::os::unix::fs::symlink(s.home.join("real"), s.home.join("link")).unwrap();
    let (real, link) = (s.home.join("real"), s.home.join("link"));
    let (real, link) = (real.to_str().unwrap(), link.to_str().unwrap());
    s.ctx(&["open", "tab", "named", "L", "at", real]).ok();
    s.ctx(&["run", "in", "L", "echo needle"]).ok();
    for folder in [real, link] {
        let found = s.ctx(&["find", "needle", "at", folder]).ok().stdout.clone();
        assert!(found.contains("  > needle"), "at {folder}: {found}");
    }
    assert!(!s.ctx(&["find", "needle", "at", "/usr"]).stdout.contains("  > needle"));
}
