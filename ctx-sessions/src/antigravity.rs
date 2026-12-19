//! Antigravity CLI: one SQLite file per conversation in `~/.gemini/antigravity-cli/conversations/`,
//! a row per step whose payload is protobuf (read here without the schema), and a summary row per
//! conversation (title, folder, parent conversation, agent name) in `conversation_summaries.db`.
//!
//! Field paths, found by reading real records (Antigravity CLI 1.5, 2026-12):
//! - every step: `1` step type, `5.1.1` seconds since 1970;
//! - type 14, the user's message: `19.2`;
//! - type 15, the model's turn: `20.1` its reply, `20.3` its reasoning, `20.7` each tool call
//!   (`1` id, `2` name, `3` arguments as JSON);
//! - type 132, a tool's result: `5.4` the call (as above); in the tool's own field (140 for most):
//!   `2.1` the output as text, or `2.7` a `file://` URI of a file holding it;
//! - type 101: a reminder Antigravity adds (left out);
//! - `gen_metadata`: `1.19` the model's id, `1.21` its display name.

use crate::{Event, Found, Header, Parent, Role, Session, Tool, pb};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn root(home: &Path) -> PathBuf {
    home.join(".gemini/antigravity-cli")
}

fn open(path: &Path) -> Option<Connection> {
    let c =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let _ = c.busy_timeout(std::time::Duration::from_millis(500));
    Some(c)
}

/// A conversation's summary row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub title: String,
    pub parent: Option<String>,
    pub agent_name: Option<String>,
    pub workspace: Option<String>,
}

/// Every conversation's summary, by id.
pub fn summaries(home: &Path) -> HashMap<String, Summary> {
    let mut out = HashMap::new();
    let Some(c) = open(&root(home).join("conversation_summaries.db")) else { return out };
    let Ok(mut st) = c.prepare(
        "select conversation_id, title, parent_conversation_id, agent_name, workspace_uris from conversation_summaries",
    ) else {
        return out;
    };
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1).unwrap_or_default(),
            r.get::<_, String>(2).unwrap_or_default(),
            r.get::<_, String>(3).unwrap_or_default(),
            r.get::<_, String>(4).unwrap_or_default(),
        ))
    });
    for (id, title, parent, agent, ws) in rows.into_iter().flatten().flatten() {
        let workspace = first_folder(&ws);
        out.insert(
            id,
            Summary {
                title,
                parent: (!parent.is_empty()).then_some(parent),
                agent_name: (!agent.is_empty()).then_some(agent),
                workspace,
            },
        );
    }
    out
}

/// One conversation's summary.
pub fn summary(home: &Path, id: &str) -> Option<Summary> {
    let c = open(&root(home).join("conversation_summaries.db"))?;
    c.query_row(
        "select title, parent_conversation_id, agent_name, workspace_uris from conversation_summaries where conversation_id = ?1",
        [id],
        |r| {
            let parent: String = r.get(1).unwrap_or_default();
            let agent: String = r.get(2).unwrap_or_default();
            Ok(Summary {
                title: r.get(0).unwrap_or_default(),
                parent: (!parent.is_empty()).then_some(parent),
                agent_name: (!agent.is_empty()).then_some(agent),
                workspace: first_folder(&r.get::<_, String>(3).unwrap_or_default()),
            })
        },
    )
    .ok()
}

/// The first folder in a list of workspace URIs (JSON, or `file://…` separated by commas).
fn first_folder(uris: &str) -> Option<String> {
    let first = match serde_json::from_str::<Value>(uris) {
        Ok(Value::Array(a)) => a.first().and_then(Value::as_str).map(str::to_string),
        _ => uris.split([',', '\n']).next().map(str::to_string),
    }?;
    let path = first.trim().strip_prefix("file://").unwrap_or(first.trim()).to_string();
    (!path.is_empty()).then(|| percent_decode(&path))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(h) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(h);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn find(home: &Path) -> Vec<Found> {
    let dir = root(home).join("conversations");
    let files = crate::files(&dir, ".db");
    if files.is_empty() {
        return Vec::new();
    }
    let sums = summaries(home);
    let mut out = Vec::new();
    for f in files {
        let Some(id) = f.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        // The write-ahead log holds the newest steps.
        let wal = f.with_extension("db-wal");
        let Some((ms, bytes)) = crate::stat(&f) else { continue };
        let ms = crate::stat(&wal).map_or(ms, |(w, _)| w.max(ms));
        let parent = sums.get(&id).and_then(|s| s.parent.clone());
        out.push(Found { id, harness: "antigravity".into(), path: f, modified_ms: ms, bytes, parent, native: false });
    }
    out
}

pub fn load(path: &Path) -> Result<Session, String> {
    let c = open(path).ok_or_else(|| format!("can't open {}", path.display()))?;
    let id = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
    let mut h = Header {
        format: crate::FORMAT,
        id: id.clone(),
        harness: Some("antigravity".into()),
        source: Some(path.display().to_string()),
        ..Default::default()
    };
    // .../.gemini/antigravity-cli/conversations/<id>.db → the home it's under.
    if let Some(home) = path.ancestors().nth(4)
        && let Some(s) = summary(home, &id)
    {
        h.title = (!s.title.is_empty()).then_some(s.title);
        h.cwd = s.workspace;
        h.agent_type = s.agent_name;
        h.parent = s.parent.map(|p| Parent { session: p, agent_id: Some(id.clone()) });
    }
    if let Ok(mut st) = c.prepare("select data from gen_metadata order by idx") {
        let rows = st.query_map([], |r| r.get::<_, Vec<u8>>(0));
        for d in rows.into_iter().flatten().flatten() {
            crate::push_model(&mut h.models, pb::text(&d, &[1, 19]).as_deref());
            if let Some(name) = pb::text(&d, &[1, 21]) {
                h.params.entry("model_name").or_insert_with(|| name.into());
            }
        }
    }
    let mut st = c
        .prepare("select idx, step_payload from steps order by idx")
        .map_err(|e| format!("{} isn't an Antigravity conversation: {e}", path.display()))?;
    let rows: Vec<(i64, Vec<u8>)> = st
        .query_map([], |r| Ok((r.get(0)?, r.get::<_, Option<Vec<u8>>>(1)?.unwrap_or_default())))
        .map_err(|e| e.to_string())?
        .flatten()
        .collect();
    let mut events = Vec::new();
    for (_, p) in &rows {
        step(p, &mut h, &mut events);
    }
    Ok(Session { header: h, events })
}

/// Events from one step's payload.
pub fn step(p: &[u8], h: &mut Header, events: &mut Vec<Event>) {
    let t = pb::uint(p, &[5, 1, 1]).map(|s| crate::iso_ms(s as i64 * 1000));
    if let Some(t) = &t {
        if h.started.is_none() {
            h.started = Some(t.clone());
        }
        h.ended = Some(t.clone());
    }
    match pb::uint(p, &[1]) {
        Some(14) => {
            if let Some(text) = pb::text(p, &[19, 2]).filter(|s| !s.trim().is_empty()) {
                events.push(Event::Message { role: Role::User, text, t, model: None });
            }
        }
        Some(15) => {
            if let Some(text) = pb::text(p, &[20, 3]).filter(|s| !s.trim().is_empty()) {
                events.push(Event::Thinking { text, t: t.clone() });
            }
            if let Some(text) = pb::text(p, &[20, 1]).filter(|s| !s.trim().is_empty()) {
                events.push(Event::Message {
                    role: Role::Assistant,
                    text,
                    t: t.clone(),
                    model: h.models.first().cloned(),
                });
            }
            for call in pb::all(p, &[20, 7]) {
                let name = pb::text(call, &[2]).unwrap_or_default();
                let args = pb::text(call, &[3]).unwrap_or_default();
                events.push(Event::ToolCall {
                    id: pb::text(call, &[1]).unwrap_or_default(),
                    tool: Tool::of(&name),
                    name: Some(name),
                    input: serde_json::from_str(&args).unwrap_or(Value::String(args)),
                    t: t.clone(),
                });
            }
        }
        Some(101) | None => {}
        Some(_) => {
            let Some(id) = pb::text(p, &[5, 4, 1]) else { return };
            let (output, error) = command_output(&result_text(p));
            events.push(Event::ToolResult { id, output, error, t });
        }
    }
}

/// A command's own output from Antigravity's report of it (times, exit code, a note that a hook
/// changed the call, then `Command output:`), and whether it failed.
fn command_output(report: &str) -> (String, bool) {
    let Some((head, output)) = report.split_once("Command output:\n") else { return (report.to_string(), false) };
    let code = head
        .split("exited with code ")
        .nth(1)
        .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|n| n.parse::<i32>().ok());
    let mut output = output.replace("\r\n", "\n").trim_end().to_string();
    if let Some(c) = code.filter(|c| *c != 0) {
        output.push_str(&format!("\n(exit status {c})"));
    }
    (output, code.is_some_and(|c| c != 0))
}

/// A tool result's output: inline text, or the file Antigravity wrote it to.
fn result_text(p: &[u8]) -> String {
    for f in pb::fields(p).into_iter().filter(|f| !matches!(f, 1..=5)) {
        if let Some(text) = pb::text(p, &[f, 2, 1]).filter(|s| !s.is_empty()) {
            return text;
        }
        if let Some(uri) = pb::text(p, &[f, 2, 7])
            && let Some(path) = uri.strip_prefix("file://")
            && let Ok(text) = std::fs::read_to_string(percent_decode(path))
        {
            return text;
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(n: u32, body: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        let mut key = (n << 3 | 2) as u64;
        loop {
            let b = (key & 0x7f) as u8;
            key >>= 7;
            if key == 0 {
                v.push(b);
                break;
            }
            v.push(b | 0x80);
        }
        let mut len = body.len() as u64;
        loop {
            let b = (len & 0x7f) as u8;
            len >>= 7;
            if len == 0 {
                v.push(b);
                break;
            }
            v.push(b | 0x80);
        }
        v.extend(body);
        v
    }

    #[test]
    fn steps_become_events() {
        let mut h = Header::default();
        let mut ev = Vec::new();
        let mut user = vec![0x08, 14];
        user.extend(field(19, &field(2, b"compress these")));
        step(&user, &mut h, &mut ev);
        let mut call = field(1, b"call_1");
        call.extend(field(2, b"run_command"));
        call.extend(field(3, br#"{"CommandLine":"ls"}"#));
        let mut turn = vec![0x08, 15];
        let mut body = field(3, b"Looking first");
        body.extend(field(7, &call));
        turn.extend(field(20, &body));
        step(&turn, &mut h, &mut ev);
        let mut result = vec![0x08, 0x84, 0x01];
        result.extend(field(5, &field(4, &field(1, b"call_1"))));
        result.extend(field(140, &field(2, &field(1, b"a.mov\n"))));
        step(&result, &mut h, &mut ev);
        assert!(matches!(&ev[0], Event::Message { role: Role::User, text, .. } if text == "compress these"));
        assert!(matches!(&ev[1], Event::Thinking { .. }));
        assert!(matches!(&ev[2], Event::ToolCall { tool: Tool::Shell, input, .. } if input["CommandLine"] == "ls"));
        assert!(matches!(&ev[3], Event::ToolResult { output, .. } if output == "a.mov\n"));
        let (out, failed) = command_output(
            "A pre-tool hook changed it.\n\nCreated At: x\nCommand exited with code 1.\n\nCommand output:\nnope\n",
        );
        assert_eq!((out.as_str(), failed), ("nope\n(exit status 1)", true));
        assert_eq!(first_folder(r#"["file:///Users/c/My%20Dir"]"#).as_deref(), Some("/Users/c/My Dir"));
    }
}
