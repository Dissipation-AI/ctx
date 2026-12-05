//! pi: `~/.pi/agent/sessions/<folder>/<time>_<id>.jsonl`.

use crate::{Event, Found, Header, Role, Session, Tool, push_model, text_of};
use serde_json::Value;
use std::path::Path;

pub fn find(home: &Path) -> Vec<Found> {
    let mut out = Vec::new();
    for dir in crate::dirs(&home.join(".pi/agent/sessions")) {
        for f in crate::files(&dir, ".jsonl") {
            let Some(stem) = f.file_stem().and_then(|s| s.to_str()) else { continue };
            let id = stem.rsplit_once('_').map(|(_, id)| id).unwrap_or(stem).to_string();
            let Some((ms, bytes)) = crate::stat(&f) else { continue };
            out.push(Found { id, harness: "pi".into(), path: f, modified_ms: ms, bytes, parent: None, native: false });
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
    let mut h = Header { format: crate::FORMAT, harness: Some("pi".into()), ..Default::default() };
    let mut events = Vec::new();
    for line in text.lines() {
        let Ok(d) = serde_json::from_str::<Value>(line) else { continue };
        let t = d.get("timestamp").and_then(Value::as_str).map(str::to_string);
        if let Some(t) = &t {
            if h.started.is_none() {
                h.started = Some(t.clone());
            }
            h.ended = Some(t.clone());
        }
        match d.get("type").and_then(Value::as_str) {
            Some("session") => {
                h.id = d["id"].as_str().unwrap_or("").into();
                h.cwd = d.get("cwd").and_then(Value::as_str).map(str::to_string);
                if let Some(v) = d.get("version") {
                    h.params.insert("session_format".into(), v.clone());
                }
            }
            Some("model_change") => {
                let m = d["modelId"].as_str().map(|m| match d["provider"].as_str() {
                    Some(p) => format!("{p}/{m}"),
                    None => m.to_string(),
                });
                push_model(&mut h.models, m.as_deref());
            }
            Some("thinking_level_change") => {
                if let Some(l) = d.get("thinkingLevel") {
                    h.params.insert("thinking".into(), l.clone());
                }
            }
            Some("session_info") => {
                if let Some(n) = d.get("name").and_then(Value::as_str) {
                    h.title = Some(n.into());
                }
            }
            Some("message") => message(&d["message"], t, &mut h, &mut events),
            _ => {}
        }
    }
    Session { header: h, events }
}

fn message(m: &Value, t: Option<String>, h: &mut Header, events: &mut Vec<Event>) {
    match m.get("role").and_then(Value::as_str) {
        Some("system") => {
            if let Some(sections) = m.get("sections").and_then(Value::as_object)
                && !h.params.contains_key("system_prompt")
            {
                let prompt: Vec<String> = sections.values().filter_map(Value::as_str).map(str::to_string).collect();
                h.params.insert("system_prompt".into(), prompt.join("\n\n").into());
            }
            if let Some(tools) = m.get("toolsAdded").and_then(Value::as_array) {
                let names: Vec<Value> = tools.iter().filter_map(|t| t.get("name").cloned()).collect();
                h.params.entry("tools").or_insert_with(|| names.into());
            }
        }
        Some("user") => {
            let text = text_of(&m["content"]);
            if !text.trim().is_empty() {
                events.push(Event::Message { role: Role::User, text, t, model: None });
            }
        }
        Some("assistant") => {
            let model = m.get("model").and_then(Value::as_str).map(|x| match m["provider"].as_str() {
                Some(p) => format!("{p}/{x}"),
                None => x.to_string(),
            });
            push_model(&mut h.models, model.as_deref());
            for b in m["content"].as_array().into_iter().flatten() {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let text = b["text"].as_str().unwrap_or("").to_string();
                        if !text.trim().is_empty() {
                            events.push(Event::Message {
                                role: Role::Assistant,
                                text,
                                t: t.clone(),
                                model: model.clone(),
                            });
                        }
                    }
                    Some("thinking") => {
                        let text = b["thinking"].as_str().unwrap_or("");
                        if !text.trim().is_empty() {
                            events.push(Event::Thinking { text: text.into(), t: t.clone() });
                        }
                    }
                    Some("toolCall") => {
                        let name = b["name"].as_str().unwrap_or("").to_string();
                        events.push(Event::ToolCall {
                            id: b["id"].as_str().unwrap_or("").into(),
                            tool: Tool::of(&name),
                            name: Some(name),
                            input: b["arguments"].clone(),
                            t: t.clone(),
                        });
                    }
                    _ => {}
                }
            }
            if let Some(err) = m.get("errorMessage").and_then(Value::as_str) {
                events.push(Event::Message {
                    role: Role::System,
                    text: format!("error: {}", err.chars().take(500).collect::<String>()),
                    t: t.clone(),
                    model: None,
                });
            }
            if let Some(u) = m.get("usage") {
                events.push(Event::Usage {
                    input_tokens: u.get("input").and_then(Value::as_u64),
                    output_tokens: u.get("output").and_then(Value::as_u64),
                    cache_read_tokens: u.get("cacheRead").and_then(Value::as_u64),
                    model,
                });
            }
        }
        Some("toolResult") => events.push(Event::ToolResult {
            id: m["toolCallId"].as_str().unwrap_or("").into(),
            output: text_of(&m["content"]),
            error: m.get("isError").and_then(Value::as_bool).unwrap_or(false),
            t,
        }),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pi_session_becomes_events() {
        let text = [
            r#"{"type":"session","version":3,"id":"p1","timestamp":"2026-11-03T08:21:31Z","cwd":"/w"}"#,
            r#"{"type":"model_change","provider":"google","modelId":"gemini-x"}"#,
            r#"{"type":"thinking_level_change","thinkingLevel":"high"}"#,
            r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"go"}]}}"#,
            r#"{"type":"message","message":{"role":"assistant","provider":"google","model":"gemini-x","content":[{"type":"toolCall","id":"bash:1","name":"bash","arguments":{"command":"ls"}}],"usage":{"input":3,"output":1}}}"#,
            r#"{"type":"message","message":{"role":"toolResult","toolCallId":"bash:1","toolName":"bash","content":[{"type":"text","text":"a"}],"isError":false}}"#,
        ]
        .join("\n");
        let s = parse(&text);
        assert_eq!(s.header.id, "p1");
        assert_eq!(s.header.models, vec!["google/gemini-x"]);
        assert_eq!(s.header.params["thinking"], "high");
        assert!(matches!(&s.events[1], Event::ToolCall { tool: Tool::Shell, .. }));
        assert!(matches!(&s.events[3], Event::ToolResult { output, .. } if output == "a"));
    }
}
