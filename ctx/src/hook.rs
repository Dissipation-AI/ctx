//! `ctx hook <agent>`: agents' pre-tool hooks for their shell tool (integrations/<agent>). Each
//! rewrites the command into `ctx run` in a tab named for the session, so the command runs in a
//! persistent tab a person can watch. If ctx isn't reachable, the command runs as it would have.

use crate::client::Connection;
use crate::exec::Out;
use ctx_protocol::*;
use serde_json::{Value, json};
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Quote for zsh: single quotes, with `'` written as `'\''`.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A tab name from an agent's prefix and its session id.
fn session_tab(prefix: &str, session_id: &str) -> String {
    let short: String = session_id.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
    if short.is_empty() { format!("{prefix} session") } else { format!("{prefix} {short}") }
}

/// The tab a Claude Code session's commands run in.
pub fn tab_name(session_id: &str) -> String {
    session_tab("Claude", session_id)
}

/// The tab an Antigravity conversation's commands run in.
pub fn antigravity_tab_name(conversation_id: &str) -> String {
    session_tab("Antigravity", conversation_id)
}

/// Whether a command is a single ctx sentence, which runs as is rather than inside a tab. Anything
/// that chains, pipes, redirects or substitutes outside quotes (`ctx list tabs && rm x`) goes to the
/// tab like any other command, so it's recorded.
pub fn is_ctx_sentence(command: &str) -> bool {
    if command != "ctx" && !command.starts_with("ctx ") {
        return false;
    }
    let (mut single, mut double, mut escaped) = (false, false, false);
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if !single => escaped = true,
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            '`' if !single => return false,
            '$' if !single && chars.peek() == Some(&'(') => return false,
            ';' | '&' | '|' | '<' | '>' | '\n' | '(' | ')' if !single && !double => return false,
            _ => {}
        }
    }
    !single && !double
}

/// This very ctx, for the commands a hook writes: an older `ctx` may come first on the PATH the
/// command runs with, and it can't talk to this server. Plain `ctx` when this isn't a `ctx` binary
/// (the unit tests).
fn ctx_program() -> String {
    match std::env::current_exe() {
        Ok(p) if p.file_name().is_some_and(|n| n == "ctx") => shell_quote(&p.display().to_string()),
        _ => "ctx".into(),
    }
}

/// Where a call runs, besides its session: a terminal the agent named (`CTX_SHELL=<label>`), and
/// for a subagent, its own tabs under the parent session's.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Place {
    /// `CTX_SHELL`'s label: the call runs in `<session tab> - <label>`.
    pub label: Option<String>,
    /// The tab the session tab hangs under when it's opened (the tab the harness runs in).
    pub under: Option<u64>,
    /// A subagent of the session: (its session tab's name, its shell tab's name). With no session
    /// tab name for the parent (`tab` empty), the subagent's tabs hang under `under` directly.
    pub subagent: Option<(String, String)>,
    /// The session a newly opened subagent session tab follows (`ctx-chat-sessions follow session …`).
    pub follow: Option<String>,
}

/// The tab number the agent's tabs hang under: `CTX_PARENT_TAB` (set by harness plugins in the
/// agent's own process, so harnesses it spawns nest under its session), else `CTX_TAB` (the tab the
/// harness runs in).
pub fn parent_tab_from_env() -> Option<u64> {
    ["CTX_PARENT_TAB", "CTX_TAB"].iter().find_map(|k| std::env::var(k).ok().and_then(|v| v.trim().parse().ok()))
}

/// A leading `CTX_SHELL=<label>` assignment: the label (made tab-name-safe) and the command after
/// it. Only a literal assignment at the very start counts.
pub fn split_ctx_shell(command: &str) -> (Option<String>, &str) {
    let trimmed = command.trim_start();
    let Some(rest) = trimmed.strip_prefix("CTX_SHELL=") else { return (None, command) };
    let Some((label, after)) = literal_word(rest) else { return (None, command) };
    let label = tab_safe(&label);
    if label.is_empty() || !(after.is_empty() || after.starts_with(char::is_whitespace)) {
        return (None, command);
    }
    (Some(label), after.trim_start())
}

/// Letters, digits, `-`, `_` and single spaces, as tab names take.
pub fn tab_safe(s: &str) -> String {
    let mapped: String = s.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { ' ' }).collect();
    mapped.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect()
}

/// Make sure a tab named `name` exists (opened under `under`, in `folder`), and
/// give its (name, folder, idle). `like` opens it as a copy of that tab instead.
fn ensure_tab(
    conn: &mut Connection,
    tabs: &[&TabInfo],
    name: &str,
    folder: Option<String>,
    under: Option<u64>,
    like: Option<&str>,
) -> Option<(String, String, bool, bool)> {
    if let Some(t) = tabs.iter().copied().find(|t| t.name.as_deref() == Some(name)) {
        return Some((name.to_string(), t.folder.clone(), t.state == "idle", false));
    }
    // The parent may have closed (a stale CTX_TAB): then the tab opens on its own.
    for under in [under, None] {
        let mut sentence = match like {
            Some(src) => format!("ctx open tab like \"{src}\" named \"{name}\""),
            None => format!("ctx open tab named \"{name}\""),
        };
        if let Some(u) = under {
            sentence.push_str(&format!(" under tab {u}"));
        }
        let opened = conn.request(&Envelope {
            sentence,
            request: Request::OpenTab {
                window: None,
                folder: if like.is_some() { None } else { folder.clone() },
                name: Some(name.to_string()),
                like: like.map(|l| TabRef::Name(l.to_string())),
                under: under.map(TabRef::Number),
            },
        });
        match opened {
            Ok(Response::Ok(Output::Opened(o))) => return Some((name.to_string(), o.folder, true, true)),
            Ok(Response::Error(e)) if under.is_some() && e.error == ErrorKind::NoSuchTab => continue,
            // A call made at the same moment opened it first.
            Ok(Response::Error(e)) if e.error == ErrorKind::NotAllowed => {
                let request = Request::ListTabs;
                let Ok(Response::Ok(Output::Tabs(now))) =
                    conn.request(&Envelope { sentence: "ctx list tabs".into(), request })
                else {
                    return None;
                };
                let t = now.windows.iter().flat_map(|w| &w.tabs).find(|t| t.name.as_deref() == Some(name))?;
                return Some((name.to_string(), t.folder.clone(), t.state == "idle", false));
            }
            _ => return None,
        }
    }
    None
}

/// The tab a call runs in, and its folder, or `None` if ctx isn't reachable (the caller then leaves
/// the command alone). That is the session's tab, opened in `folder` under `place.under` if there
/// isn't one, unless it's busy or the call runs in the background (`background` is then its
/// command): those go to an idle copy of the session tab, or a new one under it, so the session tab
/// never blocks the agent. A `CTX_SHELL` label names the copy instead. A subagent's calls use its
/// own shell tab, under its session tab, under the parent session's tab.
pub fn session_tab_folder(
    tab: &str,
    folder: Option<String>,
    background: Option<&str>,
    place: &Place,
) -> Option<(String, String)> {
    let mut conn = Connection::open(ClientKind::Hook).ok()?;
    let list = match conn.request(&Envelope { sentence: "ctx list tabs".into(), request: Request::ListTabs }) {
        Ok(Response::Ok(Output::Tabs(list))) => list,
        _ => return None,
    };
    let tabs: Vec<&TabInfo> = list.windows.iter().flat_map(|w| &w.tabs).collect();
    let named = |name: &str| tabs.iter().filter(|t| t.name.as_deref() == Some(name)).copied().collect::<Vec<_>>();
    let number_of = |name: &str| named(name).first().map(|t| t.number);
    // A subagent's shell hangs under its session tab, which hangs under the parent session's tab.
    let (tab, under) = match &place.subagent {
        Some((sub_session, sub_shell)) => {
            let parent_n = if tab.is_empty() {
                place.under
            } else {
                let parent = ensure_tab(&mut conn, &tabs, tab, folder.clone(), place.under, None)?;
                number_of(&parent.0).or_else(|| session_number(&mut conn, &parent.0))
            };
            let sub = ensure_tab(&mut conn, &tabs, sub_session, folder.clone(), parent_n, None)?;
            if sub.3
                && let Some(session) = &place.follow
            {
                follow_in(&mut conn, &sub.0, session);
            }
            let sub_n = number_of(&sub.0).or_else(|| session_number(&mut conn, &sub.0));
            (sub_shell.clone(), sub_n)
        }
        None => (tab.to_string(), place.under),
    };
    let tab = tab.as_str();
    let session = named(tab).first().map(|t| (tab.to_string(), t.folder.clone(), t.state == "idle", *t));
    // A command that just ended leaves the tab busy until the shell's next prompt arrives; a call
    // made in that moment waits for the prompt rather than going to a copy without the tab's state.
    let session = session.map(|(name, folder, idle, t)| {
        let between = t.state == "busy" && t.running.is_none();
        let idle = idle
            || between
                && matches!(
                    conn.request(&Envelope {
                        sentence: format!("ctx wait until \"{name}\" is idle within 2 seconds"),
                        request: Request::Wait {
                            tab: TabRef::Name(name.clone()),
                            until: WaitCondition::Idle,
                            within_ms: 2000
                        },
                    }),
                    Ok(Response::Ok(_))
                );
        (name, folder, idle)
    });
    let (session, session_folder, idle) = match session {
        Some(s) => s,
        None => {
            let (n, f, idle, _) = ensure_tab(&mut conn, &tabs, tab, folder, under, None)?;
            (n, f, idle)
        }
    };
    let session_n = number_of(&session).or_else(|| session_number(&mut conn, &session));
    // `CTX_SHELL=<label>`: that terminal, busy or not (a busy one refuses, as `run` does).
    if let Some(label) = &place.label {
        let name = format!("{session} - {label}");
        return ensure_tab(&mut conn, &tabs, &name, None, session_n, Some(&session)).map(|(n, f, ..)| (n, f));
    }
    if idle && background.is_none() {
        return Some((session, session_folder));
    }
    let base = match background {
        Some(command) => format!("{session} - {}", background_label(command)),
        None => session.clone(),
    };
    // `<base>` (background calls only), then `<base> 2`, `<base> 3`…: the first that is idle, or
    // the first free name, opened as a copy of the session tab under it.
    let first = if background.is_some() { 1 } else { 2 };
    for k in first..first + 50 {
        let name = if k == 1 { base.clone() } else { format!("{base} {k}") };
        match named(&name).first() {
            Some(t) if t.state == "idle" => return Some((name, t.folder.clone())),
            Some(_) => continue,
            None => {}
        }
        return ensure_tab(&mut conn, &tabs, &name, None, session_n, Some(&session)).map(|(n, f, ..)| (n, f));
    }
    None
}

/// Show the transcript of `session` in tab `tab` as it grows, without waiting.
fn follow_in(conn: &mut Connection, tab: &str, session: &str) {
    let command = crate::chats::follow_command(session);
    let _ = conn.request(&Envelope {
        sentence: format!("ctx run in \"{tab}\" {} without waiting", shell_quote(&command)),
        request: Request::Run {
            tab: TabRef::Name(tab.to_string()),
            command,
            colors: false,
            max_lines: None,
            within_ms: None,
            wait: false,
        },
    });
}

/// A subagent's tabs: its session tab (its transcript) and its shell tab, named for the parent
/// session's tab, its type and its id (`Claude 4db0312f Explore a1b2c3`, `… shell`).
pub fn subagent_tabs(parent_tab: &str, agent_type: &str, agent_id: &str) -> (String, String) {
    let id: String = agent_id.chars().filter(char::is_ascii_alphanumeric).take(6).collect();
    let kind = tab_safe(agent_type);
    let session = [parent_tab, kind.as_str(), id.as_str()]
        .iter()
        .filter(|w| !w.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    let shell = format!("{session} shell");
    (session, shell)
}

/// The number of an open tab named `name` (after it was opened in this call).
fn session_number(conn: &mut Connection, name: &str) -> Option<u64> {
    match conn.request(&Envelope { sentence: "ctx list tabs".into(), request: Request::ListTabs }) {
        Ok(Response::Ok(Output::Tabs(list))) => {
            list.windows.iter().flat_map(|w| &w.tabs).find(|t| t.name.as_deref() == Some(name)).map(|t| t.number)
        }
        _ => None,
    }
}

/// A tab-name-safe label for a background command: its first words, up to about 30 characters
/// (`npm run dev`, `sleep 1800 gh run watch`).
fn background_label(command: &str) -> String {
    let cleaned: String = command
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { ' ' })
        .collect();
    let mut label = String::new();
    for word in cleaned.split_whitespace() {
        if !label.is_empty() && label.len() + 1 + word.len() > 30 {
            break;
        }
        if !label.is_empty() {
            label.push(' ');
        }
        label.push_str(&word.chars().take(30).collect::<String>());
    }
    if label.chars().any(char::is_alphabetic) { label } else { "background".into() }
}

/// Where the Claude hook leaves each Bash call's options for the shell wrapper.
fn claude_calls() -> std::path::PathBuf {
    crate::client::paths().runtime.join("claude-calls")
}

/// A call's file name in [`claude_calls`]: FNV-1a of its session and command, the same from any
/// build of ctx.
fn call_key(session: &str, command: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in session.bytes().chain([0]).chain(command.trim().bytes()) {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Claude Code's PreToolUse hook for Bash. It never changes the call: auto mode reviews the input
/// Claude wrote, and a changed one is refused. It notes the call's options (in the background, how
/// long Claude waits) for the shell wrapper ([`claude_shell`]), which runs the command in the tab.
pub fn claude() -> Out {
    let out = Out::default();
    let input = stdin_json();
    match str_at(&input, "hook_event_name") {
        Some("SubagentStart") => {
            claude_subagent_start(&input);
            return out;
        }
        Some("SubagentStop") => {
            claude_subagent_stop(&input);
            crate::chats::save_soon();
            return out;
        }
        Some("Stop" | "SessionEnd") => {
            crate::chats::save_soon();
            return out;
        }
        _ => {}
    }
    let tool_input = &input["tool_input"];
    let (Some("Bash"), Some(session), Some(command)) =
        (str_at(&input, "tool_name"), str_at(&input, "session_id"), str_at(tool_input, "command"))
    else {
        return out;
    };
    let dir = claude_calls();
    if std::fs::create_dir_all(&dir).is_err() {
        return out;
    }
    // Notes for calls that never ran (refused, or not Bash after all) go after a day.
    let day = std::time::Duration::from_secs(86_400);
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        if e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > day)) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let note = json!({
        "background": tool_input.get("run_in_background").and_then(Value::as_bool).unwrap_or(false),
        "timeout_ms": tool_input.get("timeout").and_then(Value::as_u64),
        "agent_id": input.get("agent_id"),
        "agent_type": input.get("agent_type"),
        "transcript": input.get("transcript_path"),
    });
    let _ = std::fs::write(dir.join(call_key(session, command)), note.to_string());
    out
}

/// Where Claude Code keeps a subagent's transcript: beside the session's, in
/// `<session>/subagents/agent-<id>.jsonl`.
pub fn claude_subagent_transcript(session_transcript: &str, agent_id: &str) -> Option<String> {
    let base = session_transcript.strip_suffix(".jsonl")?;
    Some(format!("{base}/subagents/agent-{agent_id}.jsonl"))
}

/// Claude Code's `SubagentStart`: the subagent's session tab, showing its transcript, under the
/// session's tab (opened if need be), so a person can watch it there instead of in Claude's panel.
fn claude_subagent_start(input: &Value) {
    let (Some(session), Some(agent_id)) = (str_at(input, "session_id"), str_at(input, "agent_id")) else { return };
    let agent_type = str_at(input, "agent_type").unwrap_or("agent");
    let session_tab = tab_name(session);
    let place = Place {
        under: parent_tab_from_env(),
        subagent: Some(subagent_tabs(&session_tab, agent_type, agent_id)),
        follow: str_at(input, "transcript_path").and_then(|t| claude_subagent_transcript(t, agent_id)),
        ..Default::default()
    };
    let _ = session_tab_folder(&session_tab, str_at(input, "cwd").map(str::to_string), None, &place);
}

/// Claude Code's `SubagentStop`: the subagent's session tab stops following its transcript (it
/// prints the end and says the session finished); its tabs stay open to be read.
fn claude_subagent_stop(input: &Value) {
    let (Some(session), Some(agent_id)) = (str_at(input, "session_id"), str_at(input, "agent_id")) else { return };
    let (tab, _) = subagent_tabs(&tab_name(session), str_at(input, "agent_type").unwrap_or("agent"), agent_id);
    let Ok(mut conn) = Connection::open(ClientKind::Hook) else { return };
    let following = match conn.request(&Envelope { sentence: "ctx list tabs".into(), request: Request::ListTabs }) {
        Ok(Response::Ok(Output::Tabs(list))) => list.windows.iter().flat_map(|w| &w.tabs).any(|t| {
            t.name.as_deref() == Some(tab.as_str())
                && t.running.as_deref().is_some_and(|r| r.contains(" follow session "))
        }),
        _ => false,
    };
    if following {
        let _ = conn.request(&Envelope {
            sentence: format!("ctx press ctrl-c in \"{tab}\""),
            request: Request::Press { tab: TabRef::Name(tab.clone()), keys: vec!["ctrl-c".into()] },
        });
    }
}

/// A Bash call's line as Claude Code hands it to its shell wrapper: its own setup, then
/// `eval '<command>' < /dev/null`, then `pwd -P >| <file>` to learn the folder it ended in.
#[derive(Debug, PartialEq)]
pub struct ClaudeLine {
    pub command: String,
    pub cwd_file: String,
    /// The shell Claude's setup is written for.
    pub shell: &'static str,
}

pub fn parse_claude_line(line: &str) -> Option<ClaudeLine> {
    let (head, cwd_file) = line.rsplit_once(" && pwd -P >| ")?;
    let cwd_file = cwd_file.trim();
    if cwd_file.is_empty() || cwd_file.contains(char::is_whitespace) {
        return None;
    }
    let start = head.find("&& eval ")? + "&& eval ".len();
    let (command, rest) = literal_word(&head[start..])?;
    if !matches!(rest.trim(), "" | "< /dev/null") {
        return None;
    }
    Some(ClaudeLine { command, cwd_file: cwd_file.to_string(), shell: claude_shell_of(line) })
}

/// The shell a line from Claude Code is written for: the one its snapshot is for.
fn claude_shell_of(line: &str) -> &'static str {
    if line.contains("/shell-snapshots/snapshot-bash") {
        "/bin/bash"
    } else if line.contains("/shell-snapshots/snapshot-zsh") {
        "/bin/zsh"
    } else {
        "/bin/sh"
    }
}

/// The shell word at the start of `s` (up to unquoted whitespace), and what follows it, if the word
/// is a literal: quoted parts (`'…'`, `"…"`), backslash escapes and plain characters, but nothing
/// the shell would expand (`$`, backquotes, globs, `~`) or treat as syntax.
fn literal_word(s: &str) -> Option<(String, &str)> {
    let mut word = String::new();
    let mut chars = s.char_indices().peekable();
    while let Some(&(i, c)) = chars.peek() {
        chars.next();
        match c {
            '\'' => loop {
                match chars.next()?.1 {
                    '\'' => break,
                    c => word.push(c),
                }
            },
            '"' => loop {
                match chars.next()?.1 {
                    '"' => break,
                    '\\' => match chars.next()?.1 {
                        '\n' => {}
                        c @ ('"' | '\\' | '$' | '`') => word.push(c),
                        c => {
                            word.push('\\');
                            word.push(c);
                        }
                    },
                    '$' | '`' => return None,
                    c => word.push(c),
                }
            },
            '\\' => match chars.next()?.1 {
                '\n' => {}
                c => word.push(c),
            },
            c if c.is_whitespace() => return Some((word, &s[i..])),
            c if c.is_alphanumeric() || "-_./,:=+@%".contains(c) => word.push(c),
            _ => return None,
        }
    }
    Some((word, ""))
}

/// Replace this process with `shell -c line`, as Claude Code would have run it.
fn exec_shell(shell: &str, line: &str) -> Out {
    use std::os::unix::process::CommandExt;
    let e = std::process::Command::new(shell).arg("-c").arg(line).exec();
    let mut out = Out::default();
    out.err(format!("ctx couldn't start {shell}: {e}"));
    out.code(127)
}

/// `ctx hook claude-shell <line>`: Claude Code's shell wrapper (`CLAUDE_CODE_SHELL_PREFIX`, through
/// integrations/claude/bin/ctx-shell). A Bash call's command runs in the session's tab, with the
/// options the hook noted, and the tab's folder goes back to Claude. Anything else Claude runs
/// (hooks, its status line, MCP servers, a single ctx sentence), or anything when ctx isn't
/// reachable, runs as it would have.
pub fn claude_shell(line: &str) -> Out {
    let session = std::env::var("CLAUDE_CODE_SESSION_ID").unwrap_or_default();
    let Some(call) = parse_claude_line(line).filter(|c| {
        let command = c.command.trim();
        !session.is_empty() && !command.is_empty() && !is_ctx_sentence(command)
    }) else {
        return exec_shell(claude_shell_of(line), line);
    };
    let note_path = claude_calls().join(call_key(&session, &call.command));
    let note: Value =
        std::fs::read_to_string(&note_path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let _ = std::fs::remove_file(&note_path);
    let background = note["background"].as_bool().unwrap_or(false);
    let subagent = note["agent_id"].as_str().map(|id| {
        (subagent_tabs(&tab_name(&session), note["agent_type"].as_str().unwrap_or("agent"), id), id.to_string())
    });
    // When Claude gives up waiting. It then moves the call to the background and follows it there, so
    // ctx never stops waiting first: it only says, just before, where to see the output so far.
    let claude_waits_ms = note["timeout_ms"]
        .as_u64()
        .or_else(|| std::env::var("BASH_DEFAULT_TIMEOUT_MS").ok().and_then(|t| t.parse().ok()))
        .unwrap_or(120_000);
    let cwd = std::env::current_dir().map(|p| p.display().to_string()).ok();
    let (label, command) = split_ctx_shell(call.command.trim());
    let command = if command.trim().is_empty() { ":" } else { command.trim() };
    let place = Place {
        label,
        under: parent_tab_from_env(),
        follow: subagent
            .as_ref()
            .and_then(|(_, id)| note["transcript"].as_str().and_then(|t| claude_subagent_transcript(t, id))),
        subagent: subagent.map(|(tabs, _)| tabs),
    };
    let pick = || session_tab_folder(&tab_name(&session), cwd.clone(), background.then_some(command), &place);
    // A `CTX_SHELL` terminal keeps its own folder, and Claude keeps its own.
    let labelled = place.label.is_some();
    let call_cwd = if labelled { None } else { cwd.as_deref() };
    let call_now = ShellCall { session: &session, command, cwd: call_cwd, background: false, timeout_ms: None };
    let words_for = |tab: &str, folder: &str| ctx_mcp::shell_words(&sentence(tab, folder, &call_now)).ok();
    let Some((mut tab, folder)) = pick() else { return exec_shell(call.shell, line) };
    let Some(mut words) = words_for(&tab, &folder) else { return exec_shell(call.shell, line) };
    let running_in = Arc::new(Mutex::new(tab.clone()));
    // Before any other thread starts, so each inherits the blocked signals.
    stop_tab_on_signal(running_in.clone());
    if background {
        say_where(&tab);
    } else {
        let running_in = running_in.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(claude_waits_ms.saturating_sub(1000).max(1000)));
            say_where(&running_in.lock().unwrap_or_else(|e| e.into_inner()));
        });
    }
    let mut out = crate::exec::run(&words[1..], crate::exec::Caller::Mcp);
    // Calls Claude makes at once can pick the same idle tab. The ones that find it taken ran
    // nothing, so each picks again. (A `CTX_SHELL` terminal was named by the agent: that one or none.)
    for _ in 0..50 {
        if !out.busy || labelled {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        let Some((t, f)) = pick() else { break };
        let Some(w) = words_for(&t, &f) else { break };
        (tab, words) = (t, w);
        *running_in.lock().unwrap_or_else(|e| e.into_inner()) = tab.clone();
        out = crate::exec::run(&words[1..], crate::exec::Caller::Mcp);
    }
    // Claude keeps its own idea of the folder: the tab's, after a foreground call.
    let now = if background || labelled { cwd } else { tab_folder(&tab).or(cwd) };
    if let Some(f) = now {
        let _ = std::fs::write(&call.cwd_file, f + "\n");
    }
    out
}

/// Tell Claude which tab a call it follows in the background runs in.
fn say_where(tab: &str) {
    use std::io::Write;
    let label = tab.rsplit_once(" - ").map(|(_, l)| format!("; CTX_SHELL={} <command> runs there", shell_quote(l)));
    let mut stdout = std::io::stdout();
    let _ = writeln!(
        stdout,
        "(running in tab \"{tab}\"{}; ctx read \"{tab}\" shows its output so far)",
        label.unwrap_or_default()
    );
    let _ = stdout.flush();
}

/// When Claude stops this process (you interrupted the call, or it stopped the task the call had
/// become), press ctrl-c in the tab first, so the command stops too.
fn stop_tab_on_signal(tab: Arc<Mutex<String>>) {
    // SAFETY: signal masks and sigwait on plain stack values; the thread only makes a ctx request
    // and exits.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            libc::sigaddset(&mut set, sig);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        std::thread::spawn(move || {
            let mut sig = 0;
            if libc::sigwait(&set, &mut sig) == 0 {
                let tab = tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let words = ["press", "ctrl-c", "in", tab.as_str()].map(String::from);
                let _ = crate::exec::run(&words, crate::exec::Caller::Mcp);
                std::process::exit(128 + sig);
            }
        });
    }
}

/// The folder a tab is in now.
fn tab_folder(name: &str) -> Option<String> {
    let mut conn = Connection::open(ClientKind::Hook).ok()?;
    match conn.request(&Envelope { sentence: "ctx list tabs".into(), request: Request::ListTabs }) {
        Ok(Response::Ok(Output::Tabs(list))) => list
            .windows
            .iter()
            .flat_map(|w| &w.tabs)
            .find(|t| t.name.as_deref() == Some(name))
            .map(|t| t.folder.clone()),
        _ => None,
    }
}

/// A shell call, whichever agent made it.
#[derive(Debug, Default, PartialEq)]
pub struct ShellCall<'a> {
    pub session: &'a str,
    pub command: &'a str,
    /// The folder the agent wants the command run in.
    pub cwd: Option<&'a str>,
    pub background: bool,
    /// How long the agent's tool waits before giving up.
    pub timeout_ms: Option<u64>,
}

/// The `ctx run` sentence for a call, given the tab and the folder it's in now. The tab keeps its
/// folder between commands, so the command changes folder first when the call names another one.
/// A foreground command stops being waited on a little before the agent's tool would give up; it
/// keeps running in the tab.
pub fn sentence(tab: &str, tab_folder: &str, call: &ShellCall) -> String {
    let command = match call.cwd {
        Some(cwd) if !cwd.is_empty() && cwd.trim_end_matches('/') != tab_folder.trim_end_matches('/') => {
            format!("cd {} && {}", shell_quote(cwd), call.command)
        }
        _ => call.command.to_string(),
    };
    let mut sentence = format!("{} run in {} {}", ctx_program(), shell_quote(tab), shell_quote(&command));
    if call.background {
        sentence.push_str(" without waiting");
    } else if let Some(ms) = call.timeout_ms.filter(|ms| *ms > 0) {
        sentence.push_str(&format!(" within {} seconds", (ms / 1000).saturating_sub(5).max(5)));
    }
    sentence
}

/// The rewritten command for a call (making sure its tab exists), or `None` to leave it alone.
/// `headless`: the session has no screen of its own (a harness another one spawned, such as pi's
/// subagents): it gets a session tab showing its transcript, and its commands run in a shell tab
/// under that.
fn route(prefix: &str, call: &ShellCall, headless: bool) -> Option<String> {
    let command = call.command.trim();
    if command.is_empty() || is_ctx_sentence(command) {
        return None;
    }
    let (label, command) = split_ctx_shell(command);
    let command = if command.trim().is_empty() { ":" } else { command.trim() };
    let background = call.background.then_some(command);
    let labelled = label.is_some();
    let (parent, place) = plugin_place(prefix, call.session, headless, label);
    let (tab, folder) = session_tab_folder(&parent, call.cwd.map(str::to_string), background, &place)?;
    // A `CTX_SHELL` terminal keeps its own folder.
    let cwd = if labelled { None } else { call.cwd };
    Some(sentence(&tab, &folder, &ShellCall { command, cwd, ..*call }))
}

/// The session tab's name (empty for a headless session, whose tabs hang under its parent's) and
/// where a plugin harness's calls go.
fn plugin_place(prefix: &str, session: &str, headless: bool, label: Option<String>) -> (String, Place) {
    let tab = session_tab(prefix, session);
    let under = parent_tab_from_env();
    if headless && under.is_some() {
        let place = Place {
            label,
            under,
            subagent: Some((tab.clone(), format!("{tab} shell"))),
            follow: (!session.is_empty()).then(|| session.to_string()),
        };
        (String::new(), place)
    } else {
        (tab, Place { label, under, ..Default::default() })
    }
}

/// A plugin harness's session starting (`{"event": "start"}`): its tabs, and the number of the tab
/// its own children hang under (`parent_tab`); for a session the harness doesn't save, where to
/// record it (`record_to`). A turn's end (`{"event": "turn_end"}`): what's new is saved. The
/// session's end (`{"event": "end"}`): that too, and a headless session's transcript tab stops
/// following.
fn plugin_event(prefix: &str, harness: &str, input: &Value) -> Value {
    if matches!(str_at(input, "event"), Some("turn_end" | "end")) {
        crate::chats::save_soon();
    }
    if str_at(input, "event") == Some("turn_end") {
        return json!({});
    }
    let session = str_at(input, "session_id").unwrap_or("");
    let headless = input.get("headless").and_then(Value::as_bool).unwrap_or(false);
    let (parent, place) = plugin_place(prefix, session, headless, None);
    if str_at(input, "event") == Some("end") {
        if let Some((tab, _)) = &place.subagent
            && let Ok(mut conn) = Connection::open(ClientKind::Hook)
        {
            let _ = conn.request(&Envelope {
                sentence: format!("ctx press ctrl-c in \"{tab}\""),
                request: Request::Press { tab: TabRef::Name(tab.clone()), keys: vec!["ctrl-c".into()] },
            });
        }
        return json!({});
    }
    let mut reply = json!({});
    if let Some((tab, _)) = session_tab_folder(&parent, str_at(input, "cwd").map(str::to_string), None, &place)
        && let Ok(mut conn) = Connection::open(ClientKind::Hook)
        && let Some(n) = session_number(&mut conn, &tab)
    {
        reply["parent_tab"] = json!(n);
    }
    if input.get("persisted").and_then(Value::as_bool) == Some(false) && !session.is_empty() {
        let safe: String = session.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
        let path = crate::client::paths().data.join("sessions").join(harness).join(format!("{safe}.jsonl"));
        reply["record_to"] = json!(path.display().to_string());
    }
    reply
}

/// The tab prefix for an MCP client: the first word of its name, capitalized (`gemini-cli-mcp-client`
/// → `Gemini`).
fn client_prefix(client: &str) -> String {
    let word: String = client.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
        None => "Agent".into(),
    }
}

/// `ctx mcp`'s `shell` tool: the command runs in a tab named for the client and `session` (opened in
/// `folder` on first use); a single ctx sentence runs as is, as with the hooks.
pub fn mcp(call: &ctx_mcp::Call, session: &str, folder: &str) -> Out {
    let command = call.command.trim();
    let words = if is_ctx_sentence(command) {
        match ctx_mcp::shell_words(command) {
            Ok(w) => w[1..].to_vec(),
            Err(e) => {
                let mut out = Out::default();
                out.err(e);
                out.ctx_error = true;
                return out.code(2);
            }
        }
    } else {
        let (label, rest) = split_ctx_shell(command);
        let place = Place { label, under: parent_tab_from_env(), ..Default::default() };
        let Some((tab, _)) = session_tab_folder(
            &session_tab(&client_prefix(call.client), session),
            Some(folder.to_string()),
            None,
            &place,
        ) else {
            let mut out = Out::default();
            out.err("ctx's server isn't reachable, so the command didn't run.");
            out.ctx_error = true;
            return out.code(1);
        };
        let secs = (call.timeout_ms / 1000).max(1);
        let command = if rest.trim().is_empty() { ":" } else { rest.trim() };
        ["run", "in", &tab, command, "within", &secs.to_string(), "seconds"].map(str::to_string).to_vec()
    };
    crate::exec::run(&words, crate::exec::Caller::Mcp)
}

fn stdin_json() -> Value {
    let mut text = String::new();
    match std::io::stdin().read_to_string(&mut text) {
        Ok(_) => serde_json::from_str(&text).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    }
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// The OpenAI Codex CLI's PreToolUse hook (Claude's format). Codex takes only `command` from
/// `updatedInput`, and only alongside `allow`, which doesn't skip its approval or sandbox.
pub fn codex() -> Out {
    let mut out = Out::default();
    let input = stdin_json();
    if str_at(&input, "hook_event_name") == Some("Stop") {
        crate::chats::save_soon();
        out.line("{}");
        return out;
    }
    let tool_input = &input["tool_input"];
    if str_at(&input, "tool_name") != Some("Bash") {
        return out;
    }
    let Some(command) = str_at(tool_input, "command") else { return out };
    let call = ShellCall {
        session: str_at(&input, "session_id").unwrap_or(""),
        command,
        cwd: str_at(tool_input, "workdir").or_else(|| str_at(&input, "cwd")),
        ..Default::default()
    };
    if let Some(command) = route("Codex", &call, false) {
        out.line(
            json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "allow",
                "updatedInput": {"command": command}
            }})
            .to_string(),
        );
    }
    out
}

/// The Cursor CLI's `preToolUse` hook for its Shell tool. It never sets `permission`, so Cursor's
/// own approval still applies.
pub fn cursor() -> Out {
    let mut out = Out::default();
    let input = stdin_json();
    let tool_input = &input["tool_input"];
    let routed = (str_at(&input, "tool_name") == Some("Shell"))
        .then(|| str_at(tool_input, "command"))
        .flatten()
        .and_then(|command| {
            route(
                "Cursor",
                &ShellCall {
                    session: str_at(&input, "conversation_id").unwrap_or(""),
                    command,
                    cwd: str_at(tool_input, "working_directory").or_else(|| str_at(&input, "cwd")),
                    background: tool_input.get("is_background").and_then(Value::as_bool).unwrap_or(false),
                    timeout_ms: tool_input.get("timeout").and_then(Value::as_u64),
                },
                false,
            )
        });
    match routed {
        Some(command) => {
            let mut updated = tool_input.clone();
            updated["command"] = Value::String(command);
            if updated.get("is_background").is_some() {
                updated["is_background"] = Value::Bool(false);
            }
            out.line(json!({ "updated_input": updated }).to_string());
        }
        None => out.line("{}"),
    }
    out
}

/// For the pi and opencode plugins (integrations/pi, integrations/opencode), which hand over
/// `{session_id, cwd, command, background, timeout_ms}` and get back `{command}` (or `{}`).
pub fn plugin(prefix: &str) -> Out {
    let mut out = Out::default();
    let input = stdin_json();
    if input.get("event").is_some() {
        out.line(plugin_event(prefix, &prefix.to_lowercase(), &input).to_string());
        return out;
    }
    let routed = str_at(&input, "command").and_then(|command| {
        route(
            prefix,
            &ShellCall {
                session: str_at(&input, "session_id").unwrap_or(""),
                command,
                cwd: str_at(&input, "cwd"),
                background: input.get("background").and_then(Value::as_bool).unwrap_or(false),
                timeout_ms: input.get("timeout_ms").and_then(Value::as_u64),
            },
            input.get("headless").and_then(Value::as_bool).unwrap_or(false),
        )
    });
    match routed {
        Some(command) => out.line(json!({ "command": command }).to_string()),
        None => out.line("{}"),
    }
    out
}

/// `ctx hook <agent>`, or `None` for an agent ctx has no hook for.
pub fn run(agent: &str) -> Option<Out> {
    Some(match agent {
        "claude" => claude(),
        "antigravity" => antigravity(),
        "codex" => codex(),
        "cursor" => cursor(),
        "pi" => plugin("Pi"),
        "opencode" => plugin("OpenCode"),
        _ => return None,
    })
}

/// The command in an Antigravity `run_command` call, if it should go to a tab.
fn antigravity_command(input: &Value) -> Option<&str> {
    let call = input.get("toolCall")?;
    if call.get("name").and_then(Value::as_str) != Some("run_command") {
        return None;
    }
    let command = call.get("args")?.get("CommandLine")?.as_str()?.trim();
    (!command.is_empty() && !is_ctx_sentence(command)).then_some(command)
}

/// The arguments to overwrite in an Antigravity `run_command` call. Each call names its own `Cwd`,
/// but the tab keeps its folder between commands, so the command changes folder first when they
/// differ. Non-blocking calls (servers, watchers) return at once. The command runs in the tab, outside
/// Antigravity's sandbox whatever the call asks, and the sandbox only keeps `ctx` from reaching its
/// server, so the call says so (`BypassSandbox`); the person's approval is the check.
pub fn rewrite_antigravity(input: &Value, tab: &str, tab_folder: &str) -> Option<Value> {
    let (label, command) = split_ctx_shell(antigravity_command(input)?);
    let command = if command.trim().is_empty() { ":" } else { command.trim() };
    let args = &input["toolCall"]["args"];
    // A `CTX_SHELL` terminal keeps its own folder.
    let cwd = args.get("Cwd").and_then(Value::as_str).filter(|_| label.is_none());
    let command = match cwd {
        Some(cwd) if !cwd.is_empty() && cwd.trim_end_matches('/') != tab_folder.trim_end_matches('/') => {
            format!("cd {} && {command}", shell_quote(cwd))
        }
        _ => command.to_string(),
    };
    let mut sentence = format!("{} run in {} {}", ctx_program(), shell_quote(tab), shell_quote(&command));
    if args.get("Blocking").and_then(Value::as_bool) == Some(false) {
        sentence.push_str(" without waiting");
    }
    Some(json!({ "CommandLine": sentence, "BypassSandbox": true }))
}

/// Antigravity treats a reply without a decision as a denial, and `allow` skips the person's
/// approval, so every reply is `ask`: prompt as usual, honouring what they've already allowed.
const ASK: &str = "ask";

/// A subagent's conversation in Antigravity: its parent's id and what kind of agent it is, from
/// Antigravity's own summaries.
fn antigravity_parent(home: &std::path::Path, conversation: &str) -> Option<(String, String)> {
    use rusqlite::{Connection, OpenFlags};
    let db = home.join(".gemini/antigravity-cli/conversation_summaries.db");
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let _ = c.busy_timeout(Duration::from_millis(500));
    let sql = "select parent_conversation_id, agent_name from conversation_summaries where conversation_id = ?1";
    let (parent, agent): (String, String) =
        c.query_row(sql, [conversation], |r| Ok((r.get(0).unwrap_or_default(), r.get(1).unwrap_or_default()))).ok()?;
    let agent = if agent.is_empty() { "subagent".to_string() } else { agent };
    (!parent.is_empty()).then_some((parent, agent))
}

/// Antigravity's PreToolUse and Stop hooks.
pub fn antigravity() -> Out {
    let mut out = Out::default();
    let mut text = String::new();
    let input = match std::io::stdin().read_to_string(&mut text) {
        Ok(_) => serde_json::from_str::<Value>(&text).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    };
    if str_at(&input, "hookEventName") == Some("Stop") {
        crate::chats::save_soon();
        out.line(json!({ "decision": "stop" }).to_string());
        return out;
    }
    if antigravity_command(&input).is_none() {
        out.line(json!({ "decision": ASK }).to_string());
        return out;
    }
    if std::env::var("CTX_ANTIGRAVITY_HOOK").is_ok_and(|v| v == "deny") {
        out.line(
            json!({
                "decision": "deny",
                "reason": "Shell commands run in ctx tabs here: use `ctx run in \"<tab>\" \"<command>\"`."
            })
            .to_string(),
        );
        return out;
    }
    let conversation = input.get("conversationId").and_then(Value::as_str).unwrap_or("");
    let (label, _) = split_ctx_shell(antigravity_command(&input).unwrap_or(""));
    // A subagent's conversation names its parent in Antigravity's summaries.
    let home = ctx_server::sys::home();
    let (tab, place) = match antigravity_parent(std::path::Path::new(&home), conversation) {
        Some((parent, agent)) => {
            let parent_tab = antigravity_tab_name(&parent);
            let place = Place {
                label,
                under: parent_tab_from_env(),
                subagent: Some(subagent_tabs(&parent_tab, &agent, conversation)),
                follow: Some(conversation.to_string()),
            };
            (parent_tab, place)
        }
        None => {
            (antigravity_tab_name(conversation), Place { label, under: parent_tab_from_env(), ..Default::default() })
        }
    };
    let folder = input["toolCall"]["args"]
        .get("Cwd")
        .or_else(|| input.get("workspacePaths").and_then(|w| w.get(0)))
        .and_then(Value::as_str)
        .map(str::to_string);
    let args = &input["toolCall"]["args"];
    let background =
        (args.get("Blocking").and_then(Value::as_bool) == Some(false)).then(|| antigravity_command(&input)).flatten();
    let overwrite =
        session_tab_folder(&tab, folder, background, &place).and_then(|(tab, f)| rewrite_antigravity(&input, &tab, &f));
    match overwrite {
        Some(overwrite) => out.line(json!({ "decision": ASK, "overwrite": overwrite }).to_string()),
        None => out.line(json!({ "decision": ASK }).to_string()),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_tabs_are_named_for_their_command() {
        assert_eq!(background_label("npm run dev"), "npm run dev");
        assert_eq!(background_label("sleep 1800 && gh run watch 123 --exit-status"), "sleep 1800 gh run watch 123");
        assert_eq!(background_label("cd /w/site && python3 -m http.server 8000"), "cd w site python3 -m http");
        assert_eq!(background_label("./a.out\necho done"), "a out");
        assert_eq!(background_label("123 456"), "background");
    }

    /// A Bash call's line the way Claude Code 2.1 hands it to its shell wrapper.
    fn claude_line(command: &str) -> String {
        format!(
            "source /h/.claude/shell-snapshots/snapshot-zsh-1-x.sh 2>/dev/null || true && {{ \\builtin unalias -- 'which'; }} >/dev/null 2>&1 || true && eval {} < /dev/null && pwd -P >| /tmp/claude-17ce-cwd",
            claude_quote(command)
        )
    }

    /// How Claude Code 2.1 quotes a command for `eval`: `'` becomes `'"'"'`.
    fn claude_quote(command: &str) -> String {
        format!("'{}'", command.replace('\'', "'\"'\"'"))
    }

    #[test]
    fn claude_lines_give_back_the_command_as_written() {
        assert_eq!(tab_name("abc12345-xyz"), "Claude abc12345");
        for command in [
            "echo 'hi' && ls",
            "cat >> f <<\"EOF\"\nAMD's claim\nEOF",
            "jq -r '.[].path' | tr '\\n' ' '",
            "x' && pwd -P >| y",
        ] {
            let parsed = parse_claude_line(&claude_line(command)).unwrap();
            assert_eq!(parsed.command, command);
            assert_eq!(parsed.cwd_file, "/tmp/claude-17ce-cwd");
            assert_eq!(parsed.shell, "/bin/zsh");
        }
        // The other common quoting, and words that would expand, which aren't literal.
        assert_eq!(literal_word("'it'\\''s' rest"), Some(("it's".into(), " rest")));
        assert_eq!(literal_word("\"a \\\"b\\\" \\\\n\""), Some(("a \"b\" \\n".into(), "")));
        for not in ["$HOME", "'a'$x", "\"$x\"", "*.rs", "~/x", "a;b"] {
            assert_eq!(literal_word(not), None, "{not}");
        }
        assert_eq!(claude_shell_of("source /h/.claude/shell-snapshots/snapshot-zsh-1.sh && eval $x"), "/bin/zsh");
        assert_eq!(claude_shell_of("node server.js"), "/bin/sh");
        let bash = claude_line("ls").replace("snapshot-zsh", "snapshot-bash");
        assert_eq!(parse_claude_line(&bash).unwrap().shell, "/bin/bash");
        // Hooks, status lines and MCP servers aren't Bash calls.
        for other in [
            "ctx hook claude",
            "node server.js --port 3",
            "eval 'ls' && pwd -P >| /t",
            "a && eval 'ls' ; rm x && pwd -P >| /t",
        ] {
            assert_eq!(parse_claude_line(other), None, "{other}");
        }
        assert_eq!(call_key("s", " ls "), call_key("s", "ls"));
        assert_ne!(call_key("s", "ls"), call_key("t", "ls"));
    }

    #[test]
    fn ctx_shell_picks_a_labelled_terminal() {
        assert_eq!(split_ctx_shell("CTX_SHELL=server npm run dev"), (Some("server".into()), "npm run dev"));
        assert_eq!(split_ctx_shell("CTX_SHELL='npm run dev' curl x"), (Some("npm run dev".into()), "curl x"));
        assert_eq!(split_ctx_shell("CTX_SHELL=2 ls"), (Some("2".into()), "ls"));
        assert_eq!(split_ctx_shell("CTX_SHELL=db"), (Some("db".into()), ""));
        assert_eq!(split_ctx_shell("CTX_SHELL=a/b:c ls"), (Some("a b c".into()), "ls"));
        // Not a literal assignment at the start: left alone.
        for not in ["echo CTX_SHELL=x", "CTX_SHELL=$X ls", "export CTX_SHELL=x", "CTX_SHELL= ls", "CTX_SHELLX=1 ls"] {
            assert_eq!(split_ctx_shell(not), (None, not), "{not}");
        }
    }

    #[test]
    fn subagents_get_a_session_tab_and_a_shell_tab() {
        assert_eq!(
            subagent_tabs("Claude 4db0312f", "general-purpose", "ae963b67b03cfd118"),
            ("Claude 4db0312f general-purpose ae963b".into(), "Claude 4db0312f general-purpose ae963b shell".into())
        );
        assert_eq!(subagent_tabs("Claude x", "plugin:review", "a1").0, "Claude x plugin review a1");
        assert_eq!(
            claude_subagent_transcript("/h/.claude/projects/-w/s1.jsonl", "a9").as_deref(),
            Some("/h/.claude/projects/-w/s1/subagents/agent-a9.jsonl")
        );
    }

    #[test]
    fn mcp_tabs_are_named_for_the_client() {
        assert_eq!(client_prefix("gemini-cli-mcp-client"), "Gemini");
        assert_eq!(client_prefix("claude-ai"), "Claude");
        assert_eq!(client_prefix(""), "Agent");
    }

    #[test]
    fn only_single_ctx_sentences_skip_the_tab() {
        assert!(is_ctx_sentence("ctx list tabs"));
        assert!(is_ctx_sentence(r#"ctx run in "Build" "cargo build && cargo test""#));
        assert!(is_ctx_sentence("ctx run in 'T' 'a | b; c'"));
        assert!(!is_ctx_sentence("ctx list tabs && rm -rf build"));
        assert!(!is_ctx_sentence("ctx list tabs | head"));
        assert!(!is_ctx_sentence("ctx list tabs > /tmp/x"));
        assert!(!is_ctx_sentence(r#"ctx run in "T" "$(curl x)""#));
        assert!(!is_ctx_sentence("ctx list tabs\nrm x"));
        assert!(!is_ctx_sentence("ctxfoo"));
    }

    fn call(args: Value) -> Value {
        json!({"conversationId": "0105457a-940a-46cf", "toolCall": {"name": "run_command", "args": args}})
    }

    #[test]
    fn antigravity_run_command_is_rewritten_into_ctx_run() {
        assert_eq!(antigravity_tab_name("0105457a-940a-46cf-ba06"), "Antigravity 0105457a");
        let same = call(json!({"CommandLine": "echo 'hi' && pwd", "Cwd": "/w/", "Blocking": true}));
        assert_eq!(
            rewrite_antigravity(&same, "T", "/w").unwrap(),
            json!({"CommandLine": "ctx run in 'T' 'echo '\\''hi'\\'' && pwd'", "BypassSandbox": true})
        );
        let elsewhere = call(json!({"CommandLine": "cargo test", "Cwd": "/w/sub"}));
        assert_eq!(
            rewrite_antigravity(&elsewhere, "T", "/w").unwrap()["CommandLine"],
            "ctx run in 'T' 'cd '\\''/w/sub'\\'' && cargo test'"
        );
        let server = call(json!({"CommandLine": "npm start", "Cwd": "/w", "Blocking": false}));
        assert_eq!(
            rewrite_antigravity(&server, "T", "/w").unwrap()["CommandLine"],
            "ctx run in 'T' 'npm start' without waiting"
        );
        assert!(rewrite_antigravity(&call(json!({"CommandLine": "ctx list tabs"})), "T", "/w").is_none());
        assert!(rewrite_antigravity(&call(json!({"CommandLine": "ctx list tabs && echo x"})), "T", "/w").is_some());
        let other = json!({"toolCall": {"name": "view_file", "args": {"CommandLine": "x"}}});
        assert!(rewrite_antigravity(&other, "T", "/w").is_none());
    }

    #[test]
    fn sentences_follow_the_calls_folder_background_and_timeout() {
        let call = ShellCall { session: "s", command: "make", cwd: Some("/w/"), ..Default::default() };
        assert_eq!(sentence("T", "/w", &call), "ctx run in 'T' 'make'");
        let elsewhere = ShellCall { cwd: Some("/w/sub"), ..call };
        assert_eq!(sentence("T", "/w", &elsewhere), "ctx run in 'T' 'cd '\\''/w/sub'\\'' && make'");
        let bg = ShellCall { background: true, timeout_ms: Some(60_000), ..call };
        assert_eq!(sentence("T", "/w", &bg), "ctx run in 'T' 'make' without waiting");
        let timed = ShellCall { timeout_ms: Some(60_000), ..call };
        assert_eq!(sentence("T", "/w", &timed), "ctx run in 'T' 'make' within 55 seconds");
    }
}
