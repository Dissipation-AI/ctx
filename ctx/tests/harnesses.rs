//! Proof on real harnesses: each runs one short task against a throwaway ctx server, and the test
//! checks the tabs it left. They need the programs, their logins and ctx's hooks installed for
//! them, cost tokens, and are run by hand:
//!
//! ```text
//! cargo test --test harnesses -- --ignored --test-threads 1
//! ```
//!
//! The tabs are kept (`close_tabs_of_ended_agents = false`) until they've been looked at; then they
//! must close, since the harness has ended.
//!
//! Results go in `docs/harnesses.md`.

mod common;

use common::Server;

const TASK: &str = "Use your shell tool for each command: 1) run `echo main-hello`. 2) run \
`CTX_SHELL=side echo side-hello` (CTX_SHELL picks another terminal). 3) Reply with both outputs.";

const SUBAGENT: &str = " Before replying, start one subagent with your tool for delegating to another \
agent, whose task is: \"Run the shell command `echo sub-hello` and report its output.\"";

/// Runs `program args…` in the test server's environment and returns its stdout.
fn run(s: &Server, program: &str, args: &[&str]) -> String {
    let mut cmd = std::process::Command::new(program);
    s.envs(&mut cmd);
    // The harness's own login lives in the real home.
    if let Some(home) = std::env::var_os("HOME") {
        cmd.env("HOME", home);
    }
    let out = cmd.args(args).current_dir(&s.home).output().unwrap_or_else(|e| panic!("{program}: {e}"));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The setting that keeps an ended agent's tabs.
fn keep_tabs(s: &Server, keep: bool) {
    let config = format!("shell = \"/bin/zsh\"\nclose_tabs_of_ended_agents = {}\n", !keep);
    std::fs::write(s.path("config.toml"), config).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(4)); // the server looks every 2 seconds
}

/// Every tab was the harness's, and closes now that it has ended.
fn all_close(s: &Server) {
    keep_tabs(s, false);
    assert!(tabs(s).is_empty(), "still open: {:?}", tabs(s));
}

fn tabs(s: &Server) -> Vec<(String, Option<String>)> {
    let v: serde_json::Value = serde_json::from_str(&s.ctx(&["list", "tabs", "as", "json"]).ok().stdout).unwrap();
    let all: Vec<serde_json::Value> =
        v["windows"].as_array().unwrap().iter().flat_map(|w| w["tabs"].as_array().unwrap().clone()).collect();
    let name = |n: u64| all.iter().find(|t| t["number"] == n).and_then(|t| t["name"].as_str()).map(str::to_string);
    all.iter().map(|t| (t["name"].as_str().unwrap_or("").to_string(), t["parent"].as_u64().and_then(name))).collect()
}

/// The session tab (named `<prefix> <id>`) ran `main-hello`, its `- side` terminal ran
/// `side-hello`, and with `sub`, a subagent has a session tab and a shell tab under it.
fn check(s: &Server, prefix: &str, reply: &str, sub: bool) {
    let t = tabs(s);
    let session = t
        .iter()
        .find(|(n, _)| n.starts_with(prefix) && n.split(' ').count() == 2)
        .unwrap_or_else(|| panic!("no {prefix} session tab: {t:?}\nreply: {reply}"))
        .0
        .clone();
    let has = |name: &str, parent: &str| t.iter().any(|(n, p)| n == name && p.as_deref() == Some(parent));
    let side = format!("{session} - side");
    assert!(has(&side, &session), "{side} under {session}: {t:?}");
    let shown = |tab: &str, text: &str| s.ctx(&["read", "last", "command", "in", tab]).stdout.contains(text);
    assert!(
        shown(&side, "side-hello"),
        "{side} ran it: {}\nreply: {reply}",
        s.ctx(&["read", "last", "30", "lines", "in", &side]).stdout
    );
    if sub {
        let tab = t
            .iter()
            .find(|(n, p)| {
                n.ends_with(" shell") && p.as_deref().is_some_and(|p| p.starts_with(&session) && p != session)
            })
            .unwrap_or_else(|| panic!("no subagent shell tab: {t:?}"));
        assert!(shown(&tab.0, "sub-hello"), "{} ran it", tab.0);
    }
    assert!(reply.contains("side-hello"), "{reply}");
}

#[test]
#[ignore = "runs Claude Code (haiku); costs tokens"]
fn claude() {
    let s = Server::start("h-claude");
    keep_tabs(&s, true);
    let task = format!("{TASK}{SUBAGENT}");
    let reply = run(&s, "claude", &["-p", "--model", "haiku", "--allowedTools", "Bash,Agent", "--", &task]);
    check(&s, "Claude", &reply, true);
    all_close(&s);
}

#[test]
#[ignore = "runs Antigravity with --dangerously-skip-permissions (its print mode denies every ask); costs tokens"]
fn antigravity() {
    let s = Server::start("h-agy");
    keep_tabs(&s, true);
    let task = format!("{TASK}{SUBAGENT}");
    let reply = run(&s, "agy", &["--dangerously-skip-permissions", "--print-timeout", "5m", "-p", &task]);
    check(&s, "Antigravity", &reply, true);
    all_close(&s);
}

#[test]
#[ignore = "runs pi on Gemini (GEMINI_API_KEY); costs tokens"]
fn pi() {
    let s = Server::start("h-pi");
    keep_tabs(&s, true);
    let reply = run(&s, "pi", &["--model", "google/gemini-3.8-flash", "-p", TASK]);
    // Print mode is headless: the session gets a transcript tab, and its shell tab is "<tab> shell".
    let t = tabs(&s);
    let shell =
        t.iter().find(|(n, _)| n.starts_with("Pi ") && n.ends_with(" shell")).unwrap_or_else(|| panic!("{t:?}"));
    let side = format!("{} - side", shell.0);
    assert!(t.iter().any(|(n, p)| *n == side && p.as_deref() == Some(shell.0.as_str())), "{t:?}");
    assert!(s.ctx(&["read", "last", "command", "in", &side]).stdout.contains("side-hello"));
    assert!(reply.contains("side-hello"), "{reply}");
    all_close(&s);
}
