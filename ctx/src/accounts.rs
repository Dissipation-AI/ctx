//! `ctx switch to agent`, `ctx set up agent` and `ctx list agents`: using agents' accounts. Making
//! and changing them is ctx-fence's.

use crate::client::{Connection, NoServer};
use crate::exec::Out;
use ctx_cli::agent_sentences::AgentCommand;
use ctx_cli::parse::{Format, quote};
use ctx_protocol::peer::{self, Account};
use ctx_protocol::*;
use std::io::IsTerminal;

pub fn run(cmd: AgentCommand, canonical: String, interactive: bool) -> Out {
    let mut out = Out::default();
    let done = match cmd {
        AgentCommand::Switch { name, tab: Some(n) } => switch_tab(&name, n, &canonical),
        AgentCommand::Switch { name, tab: None } => return switch(&name, canonical, interactive),
        AgentCommand::SetUp { name } => set_up(&name),
        AgentCommand::Fence { sentence } => Err((
            format!(
                "ctx-fence keeps the accounts, and ctx doesn't change them. Try: ctx-fence {sentence}\n(`ctx-fence help` lists its sentences.)"
            ),
            1,
        )),
    };
    match done {
        Ok(lines) => {
            lines.iter().for_each(|l| out.line(l));
            out
        }
        Err((e, code)) => {
            out.err(e);
            out.ctx_error = true;
            out.code(code)
        }
    }
}

type Failure = (String, i32);

/// One request and its answer; an error says what went wrong and ctx's exit status.
fn ask(conn: &mut Connection, sentence: &str, request: Request) -> Result<Output, Failure> {
    match conn.request(&Envelope { sentence: sentence.into(), request }) {
        Ok(Response::Ok(o)) => Ok(o),
        Ok(Response::Error(e)) => Err((e.message, 1)),
        Err(e) => Err((format!("Lost the connection to the ctx server: {e}"), 2)),
    }
}

/// Another account's server, started if it isn't running.
fn server_of(name: &str) -> Result<Connection, Failure> {
    let conn = Connection::open_of(name, ClientKind::Cli, true).map_err(|NoServer(m)| (m, 2))?;
    if conn.of.is_none() {
        return Err((format!("This is \"{name}\" already."), 1));
    }
    Ok(conn)
}

/// Give an agent's tab a place in this account's windows, beside `after` (else the tab this runs in,
/// else in the Agents window), and bring it to the front in CTX.app.
fn place(who: &Account, tab: u64, after: Option<u64>) {
    let after = after.or_else(|| std::env::var("CTX_TAB").ok().and_then(|t| t.parse().ok()));
    if let (Some(p), Ok(mut own)) = (peer::place(who.uid, tab), Connection::open_quiet()) {
        let request = Request::Place { tabs: vec![p], after, gone: vec![], show: true };
        let _ = own.request(&Envelope { sentence: "ctx (placing an agent's tab)".into(), request });
    }
}

fn open_tab(conn: &mut Connection, sentence: &str) -> Result<Opened, Failure> {
    match ask(conn, sentence, Request::OpenTab { window: None, folder: None, name: None, like: None, under: None })? {
        Output::Opened(o) => Ok(o),
        _ => Err(("The server didn't open a tab.".into(), 1)),
    }
}

/// A tab in the agent's own server, as the agent. In a ctx tab, CTX.app shows it beside this one;
/// anywhere else, this terminal becomes it until its shell exits.
fn switch(name: &str, canonical: String, interactive: bool) -> Out {
    let mut out = Out::default();
    let here = std::env::var_os("CTX_TAB").is_none() && interactive && std::io::stdout().is_terminal();
    let opened = server_of(name).and_then(|mut conn| {
        let o = open_tab(&mut conn, &canonical)?;
        Ok((conn, o))
    });
    let (conn, opened) = match opened {
        Ok(x) => x,
        Err((e, code)) => {
            out.err(e);
            out.ctx_error = true;
            return out.code(code);
        }
    };
    let n = opened.tab.unwrap_or(0);
    if here {
        return out.code(crate::attach::attach(conn, canonical, TabRef::Number(n)));
    }
    if let Some(a) = &conn.of {
        place(a, n, None);
    }
    out.line(format!("Opened tab {n} of agent \"{name}\", in {}.", opened.folder));
    out
}

/// `ctx switch tab 5 to agent "b"`: the agent's tab opens in tab 5's place, and tab 5 closes if
/// nothing runs in it. A busy tab stays open beside the new one.
fn switch_tab(name: &str, n: u64, canonical: &str) -> Result<Vec<String>, Failure> {
    let mut own = Connection::open(ClientKind::Cli).map_err(|NoServer(m)| (m, 2))?;
    let Output::Tabs(list) = ask(&mut own, canonical, Request::ListTabs)? else {
        return Err(("The server didn't list tabs.".into(), 1));
    };
    let Some(old) = list.windows.iter().flat_map(|w| &w.tabs).find(|t| t.number == n) else {
        return Err((format!("There's no tab {n}."), 1));
    };
    let mut conn = server_of(name)?;
    let o = open_tab(&mut conn, canonical)?;
    let new = o.tab.unwrap_or(0);
    if let Some(a) = &conn.of {
        place(a, new, Some(n));
    }
    if old.state != "idle" {
        return Ok(vec![format!(
            "Opened tab {new} of agent \"{name}\" beside tab {n}, which stays open: it's running something."
        )]);
    }
    ask(&mut own, canonical, Request::CloseTab { tab: TabRef::Number(n), without_asking: true })?;
    Ok(vec![format!("Tab {new} of agent \"{name}\" took the place of tab {n}, in {}.", o.folder)])
}

/// ctx's hooks and skills for every agent program in the agent's account (Claude Code,
/// Antigravity, Codex, …), so its agents run their commands in ctx tabs and know how to use them.
/// They live in its home, so the agent installs them itself, in a tab of its own that's closed
/// after.
fn set_up(name: &str) -> Result<Vec<String>, Failure> {
    const SETUP: &str = "ctx install hooks; ctx install skills";
    let sentence = format!("ctx set up agent {}", quote(name));
    let mut conn = server_of(name)?;
    let tab = TabRef::Number(open_tab(&mut conn, &sentence)?.tab.unwrap_or(0));
    let run = Request::Run {
        tab: tab.clone(),
        command: SETUP.into(),
        colors: false,
        max_lines: Some(200),
        within_ms: Some(180_000),
        wait: true,
    };
    let ran = ask(&mut conn, &sentence, run);
    let _ = ask(&mut conn, &sentence, Request::CloseTab { tab, without_asking: true });
    match ran? {
        Output::Ran(r) => Ok(r.output.into_iter().filter(|l| !l.trim().is_empty()).collect()),
        _ => Err(("The server answered something unexpected.".into(), 1)),
    }
}

/// `ctx list agents`: ctx-fence's list, which is the machine's record of them.
pub fn list(format: Format) -> Out {
    let mut out = Out::default();
    let mut cmd = std::process::Command::new("ctx-fence");
    cmd.args(["list", "agents"]);
    if format != Format::Text {
        cmd.args(["as", "json"]);
    }
    let got = match cmd.output() {
        Ok(o) => o,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            out.err("There are no agents: ctx-fence, which keeps their accounts, isn't installed here.");
            out.ctx_error = true;
            return out.code(1);
        }
        Err(e) => {
            out.err(format!("Couldn't run ctx-fence: {e}"));
            out.ctx_error = true;
            return out.code(1);
        }
    };
    let text = String::from_utf8_lossy(&got.stdout);
    match (format, serde_json::from_str::<serde_json::Value>(&text)) {
        (Format::Toon, Ok(v)) => out.line(toon::encode(&v)),
        _ => out.stdout.push_str(&text),
    }
    out.stderr.push_str(&String::from_utf8_lossy(&got.stderr));
    out.ctx_error = !got.status.success();
    out.code(got.status.code().unwrap_or(1))
}
