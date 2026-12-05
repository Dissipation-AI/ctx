//! Claude Code: `~/.claude/projects/<project>/<session>.jsonl`, and each subagent's transcript in
//! `<session>/subagents/agent-<id>.jsonl`.

use crate::{Event, Found, Header, Parent, Role, Session, Tool, push_model, text_of};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::Path;

pub fn find(home: &Path) -> Vec<Found> {
    let mut out = Vec::new();
    for project in crate::dirs(&home.join(".claude/projects")) {
        for f in crate::files(&project, ".jsonl") {
            let Some(id) = f.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
            let Some((ms, bytes)) = crate::stat(&f) else { continue };
            out.push(Found {
                id: id.clone(),
                harness: "claude".into(),
                path: f.clone(),
                modified_ms: ms,
                bytes,
                parent: None,
                native: false,
            });
            for sub in crate::files(&project.join(&id).join("subagents"), ".jsonl") {
                let Some(sub_id) = sub.file_stem().and_then(|s| s.to_str()).and_then(|s| s.strip_prefix("agent-"))
                else {
                    continue;
                };
                let Some((ms, bytes)) = crate::stat(&sub) else { continue };
                out.push(Found {
                    id: sub_id.to_string(),
                    harness: "claude".into(),
                    path: sub.clone(),
                    modified_ms: ms,
                    bytes,
                    parent: Some(id.clone()),
                    native: false,
                });
            }
        }
    }
    out
}

pub fn load(path: &Path) -> Result<Session, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    let mut s = parse(&text);
    s.header.source = Some(path.display().to_string());
    if s.header.id.is_empty() {
        s.header.id = path.file_stem().and_then(|x| x.to_str()).unwrap_or("").trim_start_matches("agent-").to_string();
    }
    Ok(s)
}

/// A Claude Code transcript, as text.
pub fn parse(text: &str) -> Session {
    let mut h = Header { format: crate::FORMAT, harness: Some("claude".into()), ..Default::default() };
    let mut events = Vec::new();
    let mut usage_seen: HashSet<String> = HashSet::new();
    let mut agent_id: Option<String> = None;
    let mut session_id: Option<String> = None;
    for line in text.lines() {
        let Ok(d) = serde_json::from_str::<Value>(line) else { continue };
        let t = d.get("timestamp").and_then(Value::as_str).map(str::to_string);
        if let Some(t) = &t {
            if h.started.is_none() {
                h.started = Some(t.clone());
            }
            h.ended = Some(t.clone());
        }
        if h.cwd.is_none() {
            h.cwd = d.get("cwd").and_then(Value::as_str).map(str::to_string);
        }
        if h.harness_version.is_none() {
            h.harness_version = d.get("version").and_then(Value::as_str).map(str::to_string);
        }
        if session_id.is_none() {
            session_id = d.get("sessionId").and_then(Value::as_str).map(str::to_string);
        }
        if agent_id.is_none() {
            agent_id = d.get("agentId").and_then(Value::as_str).map(str::to_string);
        }
        if let Some(m) = d.get("permissionMode").and_then(Value::as_str) {
            h.params.entry("permission_mode").or_insert_with(|| m.into());
        }
        match d.get("type").and_then(Value::as_str) {
            Some("api-request") => api_params(&mut h.params, &d["params"], d.get("querySource")),
            Some("api-request-blob") => {
                if d["message"]["role"] == "system" && !h.params.contains_key("system_prompt") {
                    let prompt = text_of(&d["message"]["content"]);
                    if !prompt.is_empty() {
                        h.params.insert("system_prompt".into(), prompt.into());
                    }
                }
            }
            Some("custom-title" | "summary") => {
                if let Some(title) = d.get("customTitle").or_else(|| d.get("summary")).and_then(Value::as_str) {
                    h.title = Some(title.to_string());
                }
            }
            Some("user") if d.get("isMeta").and_then(Value::as_bool) != Some(true) => {
                user_line(&d, t, &mut events);
            }
            Some("assistant") => {
                let m = &d["message"];
                let model = m.get("model").and_then(Value::as_str);
                push_model(&mut h.models, model);
                for b in m["content"].as_array().into_iter().flatten() {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            let text = b["text"].as_str().unwrap_or("").to_string();
                            if !text.trim().is_empty() {
                                events.push(Event::Message {
                                    role: Role::Assistant,
                                    text,
                                    t: t.clone(),
                                    model: model.map(str::to_string),
                                });
                            }
                        }
                        Some("thinking") => {
                            let text = b["thinking"].as_str().unwrap_or("");
                            if !text.trim().is_empty() {
                                events.push(Event::Thinking { text: text.into(), t: t.clone() });
                            }
                        }
                        Some("tool_use") => {
                            let name = b["name"].as_str().unwrap_or("").to_string();
                            events.push(Event::ToolCall {
                                id: b["id"].as_str().unwrap_or("").into(),
                                tool: Tool::of(&name),
                                name: Some(name),
                                input: b["input"].clone(),
                                t: t.clone(),
                            });
                        }
                        _ => {}
                    }
                }
                let id = m.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                if let Some(u) = m.get("usage").filter(|_| usage_seen.insert(id)) {
                    events.push(Event::Usage {
                        input_tokens: u.get("input_tokens").and_then(Value::as_u64),
                        output_tokens: u.get("output_tokens").and_then(Value::as_u64),
                        cache_read_tokens: u.get("cache_read_input_tokens").and_then(Value::as_u64),
                        model: model.map(str::to_string),
                    });
                }
            }
            _ => {}
        }
    }
    match (agent_id, session_id) {
        (Some(a), Some(s)) => {
            h.id = a.clone();
            h.parent = Some(Parent { session: s, agent_id: Some(a) });
        }
        (None, Some(s)) => h.id = s,
        (Some(a), None) => h.id = a,
        (None, None) => {}
    }
    Session { header: h, events }
}

fn user_line(d: &Value, t: Option<String>, events: &mut Vec<Event>) {
    let content = &d["message"]["content"];
    if let Value::String(s) = content {
        if !s.trim().is_empty() {
            events.push(Event::Message { role: Role::User, text: s.clone(), t, model: None });
        }
        return;
    }
    let mut texts = Vec::new();
    for b in content.as_array().into_iter().flatten() {
        match b.get("type").and_then(Value::as_str) {
            Some("tool_result") => {
                let id = b["tool_use_id"].as_str().unwrap_or("").to_string();
                events.push(Event::ToolResult {
                    id: id.clone(),
                    output: text_of(&b["content"]),
                    error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                    t: t.clone(),
                });
                if let Some(agent) = d["toolUseResult"].get("agentId").and_then(Value::as_str) {
                    events.push(Event::Subagent {
                        id: agent.to_string(),
                        agent_type: d["toolUseResult"].get("agentType").and_then(Value::as_str).map(str::to_string),
                        session: Some(agent.to_string()),
                    });
                }
            }
            Some("text") => texts.push(b["text"].as_str().unwrap_or("").to_string()),
            Some("image") => texts.push("[image]".into()),
            _ => {}
        }
    }
    let text = texts.join("\n");
    if !text.trim().is_empty() {
        events.push(Event::Message { role: Role::User, text, t, model: None });
    }
}

/// How the model was asked to run: model, thinking, effort, token limit (first request wins).
fn api_params(params: &mut Map<String, Value>, p: &Value, source: Option<&Value>) {
    let mut put = |k: &str, v: Option<&Value>| {
        if let Some(v) = v.filter(|v| !v.is_null()) {
            params.entry(k).or_insert_with(|| v.clone());
        }
    };
    put("model", p.get("model"));
    put("max_tokens", p.get("max_tokens"));
    put("thinking", p.get("thinking"));
    put("temperature", p.get("temperature"));
    put("effort", p.get("output_config").and_then(|o| o.get("effort")));
    put("query_source", source);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transcript_becomes_events() {
        let text = [
            r#"{"type":"user","sessionId":"s1","cwd":"/w","version":"2.1.3","timestamp":"2026-12-01T00:00:00Z","permissionMode":"default","message":{"role":"user","content":"fix it"}}"#,
            r#"{"type":"api-request","params":{"model":"claude-x","max_tokens":10,"output_config":{"effort":"high"}}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-01T00:00:01Z","message":{"id":"m1","model":"claude-x","content":[{"type":"thinking","thinking":"hmm"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}],"usage":{"input_tokens":5,"output_tokens":2}}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-01T00:00:01Z","message":{"id":"m1","model":"claude-x","content":[{"type":"text","text":"done"}],"usage":{"input_tokens":5,"output_tokens":2}}}"#,
            r#"{"type":"user","timestamp":"2026-12-01T00:00:02Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"a\nb","is_error":false}]}}"#,
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"meta"}}"#,
        ]
        .join("\n");
        let s = parse(&text);
        assert_eq!(s.header.id, "s1");
        assert_eq!(s.header.models, vec!["claude-x"]);
        assert_eq!(s.header.params["effort"], "high");
        assert_eq!(s.header.params["permission_mode"], "default");
        assert_eq!(s.header.cwd.as_deref(), Some("/w"));
        let kinds: Vec<&str> = s
            .events
            .iter()
            .map(|e| match e {
                Event::Message { .. } => "message",
                Event::Thinking { .. } => "thinking",
                Event::ToolCall { .. } => "call",
                Event::ToolResult { .. } => "result",
                Event::Usage { .. } => "usage",
                Event::Subagent { .. } => "subagent",
            })
            .collect();
        assert_eq!(kinds, ["message", "thinking", "call", "usage", "message", "result"]);
    }
}
