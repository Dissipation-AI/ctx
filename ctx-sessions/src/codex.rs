//! OpenAI Codex CLI: rollouts in `~/.codex/sessions/<yyyy>/<mm>/<dd>/rollout-<time>-<id>.jsonl`.
//! Each line is `{timestamp, type, payload}`: `session_meta`, `turn_context` (model, effort,
//! approval and sandbox policy), `response_item` (messages, reasoning, function calls and their
//! output) and `event_msg` (token counts, among UI events).

use crate::{Event, Found, Header, Role, Session, Tool, push_model, text_of};
use serde_json::Value;
use std::path::Path;

pub fn find(home: &Path) -> Vec<Found> {
    let mut out = Vec::new();
    let root = home.join(".codex/sessions");
    for y in crate::dirs(&root) {
        for m in crate::dirs(&y) {
            for d in crate::dirs(&m) {
                for f in crate::files(&d, ".jsonl") {
                    let Some(stem) = f.file_stem().and_then(|s| s.to_str()) else { continue };
                    // rollout-2026-12-05T10-00-00-<uuid>: the id is the last five dash-separated groups.
                    let parts: Vec<&str> = stem.split('-').collect();
                    let id = if parts.len() > 5 { parts[parts.len() - 5..].join("-") } else { stem.to_string() };
                    let Some((ms, bytes)) = crate::stat(&f) else { continue };
                    out.push(Found {
                        id,
                        harness: "codex".into(),
                        path: f,
                        modified_ms: ms,
                        bytes,
                        parent: None,
                        native: false,
                    });
                }
            }
        }
    }
    out
}

pub fn load(path: &Path) -> Result<Session, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    let mut s = parse(&text);
    s.header.source = Some(path.display().to_string());
    Ok(s)
}

pub fn parse(text: &str) -> Session {
    let mut h = Header { format: crate::FORMAT, harness: Some("codex".into()), ..Default::default() };
    let mut events = Vec::new();
    let mut model: Option<String> = None;
    for line in text.lines() {
        let Ok(d) = serde_json::from_str::<Value>(line) else { continue };
        let t = d.get("timestamp").and_then(Value::as_str).map(str::to_string);
        if let Some(t) = &t {
            if h.started.is_none() {
                h.started = Some(t.clone());
            }
            h.ended = Some(t.clone());
        }
        let p = &d["payload"];
        match d.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                h.id = p["id"].as_str().unwrap_or("").into();
                h.cwd = p.get("cwd").and_then(Value::as_str).map(str::to_string);
                h.harness_version = p.get("cli_version").and_then(Value::as_str).map(str::to_string);
                if let Some(i) = p.get("instructions").and_then(Value::as_str) {
                    h.params.insert("system_prompt".into(), i.into());
                }
            }
            Some("turn_context") => {
                model = p.get("model").and_then(Value::as_str).map(str::to_string);
                push_model(&mut h.models, model.as_deref());
                for k in ["effort", "approval_policy", "sandbox_policy", "summary"] {
                    if let Some(v) = p.get(k).filter(|v| !v.is_null()) {
                        h.params.entry(k).or_insert_with(|| v.clone());
                    }
                }
            }
            Some("response_item") => match p.get("type").and_then(Value::as_str) {
                Some("message") => {
                    let role = match p["role"].as_str() {
                        Some("user") => Role::User,
                        Some("assistant") => Role::Assistant,
                        _ => continue,
                    };
                    let text = text_of(&p["content"]);
                    // Codex sends its environment and instructions as user messages in tags.
                    if text.trim().is_empty() || role == Role::User && text.trim_start().starts_with('<') {
                        continue;
                    }
                    let m = (role == Role::Assistant).then(|| model.clone()).flatten();
                    events.push(Event::Message { role, text, t, model: m });
                }
                Some("reasoning") => {
                    let text = text_of(&p["summary"]);
                    if !text.trim().is_empty() {
                        events.push(Event::Thinking { text, t });
                    }
                }
                Some("function_call" | "custom_tool_call" | "local_shell_call") => {
                    let name = p["name"].as_str().unwrap_or("shell").to_string();
                    let input = match p.get("arguments").and_then(Value::as_str) {
                        Some(a) => serde_json::from_str(a).unwrap_or_else(|_| Value::String(a.into())),
                        None => p.get("input").or_else(|| p.get("action")).cloned().unwrap_or(Value::Null),
                    };
                    events.push(Event::ToolCall {
                        id: p["call_id"].as_str().unwrap_or("").into(),
                        tool: Tool::of(&name),
                        name: Some(name),
                        input,
                        t,
                    });
                }
                Some("function_call_output" | "custom_tool_call_output" | "local_shell_call_output") => {
                    let output = match &p["output"] {
                        Value::String(s) => serde_json::from_str::<Value>(s)
                            .ok()
                            .and_then(|v| v.get("output").and_then(Value::as_str).map(str::to_string))
                            .unwrap_or_else(|| s.clone()),
                        other => text_of(other),
                    };
                    events.push(Event::ToolResult {
                        id: p["call_id"].as_str().unwrap_or("").into(),
                        output,
                        error: false,
                        t,
                    });
                }
                _ => {}
            },
            Some("event_msg") if p.get("type").and_then(Value::as_str) == Some("token_count") => {
                let u = &p["info"]["last_token_usage"];
                if u.is_object() {
                    events.push(Event::Usage {
                        input_tokens: u.get("input_tokens").and_then(Value::as_u64),
                        output_tokens: u.get("output_tokens").and_then(Value::as_u64),
                        cache_read_tokens: u.get("cached_input_tokens").and_then(Value::as_u64),
                        model: model.clone(),
                    });
                }
            }
            _ => {}
        }
    }
    Session { header: h, events }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rollout_becomes_events() {
        let text = [
            r#"{"timestamp":"2026-12-01T00:00:00Z","type":"session_meta","payload":{"id":"c1","cwd":"/w","cli_version":"0.142.2"}}"#,
            r#"{"timestamp":"2026-12-01T00:00:00Z","type":"turn_context","payload":{"model":"gpt-x","effort":"high","approval_policy":"on-request"}}"#,
            r#"{"timestamp":"2026-12-01T00:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>x</environment_context>"}]}}"#,
            r#"{"timestamp":"2026-12-01T00:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"list files"}]}}"#,
            r#"{"timestamp":"2026-12-01T00:00:02Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\"]}","call_id":"k1"}}"#,
            r#"{"timestamp":"2026-12-01T00:00:03Z","type":"response_item","payload":{"type":"function_call_output","call_id":"k1","output":"{\"output\":\"a\\n\",\"metadata\":{}}"}}"#,
            r#"{"timestamp":"2026-12-01T00:00:04Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"one file"}]}}"#,
        ]
        .join("\n");
        let s = parse(&text);
        assert_eq!(s.header.id, "c1");
        assert_eq!(s.header.params["effort"], "high");
        assert_eq!(s.events.len(), 4);
        assert!(matches!(&s.events[2], Event::ToolResult { output, .. } if output == "a\n"));
        assert!(matches!(&s.events[3], Event::Message { model: Some(m), .. } if m == "gpt-x"));
    }
}
