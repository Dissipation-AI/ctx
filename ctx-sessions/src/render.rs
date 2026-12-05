//! Sessions as text a person (or a reviewer model) reads: the conversation, each tool call on one
//! line, and a bounded slice of each output.

use crate::{Event, Header, Role, Session, Tool};
use serde_json::Value;

/// How much of each tool output to show: first and last lines.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub head: usize,
    pub tail: usize,
    /// Longest line kept, in characters.
    pub width: usize,
    pub thinking: bool,
    /// Seconds east of UTC, for times shown.
    pub tz: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { head: 8, tail: 4, width: 400, thinking: true, tz: 0 }
    }
}

/// The header as one or two lines.
pub fn header(h: &Header, tz: i64) -> String {
    let mut parts = vec![format!("session {}", h.id)];
    if let Some(name) = &h.harness {
        parts.push(match &h.harness_version {
            Some(v) => format!("{name} {v}"),
            None => name.clone(),
        });
    }
    if !h.models.is_empty() {
        parts.push(h.models.join(", "));
    }
    if let Some(a) = &h.agent_type {
        parts.push(format!("subagent {a}"));
    }
    if let Some(c) = &h.cwd {
        parts.push(c.clone());
    }
    if let Some(s) = &h.started {
        let at = crate::parse_iso_ms(s).map(|ms| crate::local_minutes(ms, tz));
        parts.push(format!("started {}", at.unwrap_or_else(|| s.get(..16).unwrap_or(s).replace('T', " "))));
    }
    let mut out = parts.join(" · ");
    if let Some(p) = &h.parent {
        out.push_str(&format!("\nstarted by session {}", p.session));
    }
    if let Some(t) = &h.title {
        out.push_str(&format!("\n\"{t}\""));
    }
    out
}

/// One event as lines of text (empty for events not shown).
pub fn event(e: &Event, l: &Limits) -> Vec<String> {
    match e {
        Event::Message { role, text, .. } => {
            let who = match role {
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::System => "system",
            };
            let mut lines = vec![String::new()];
            // A system prompt is long and the same every time: its first line and its size.
            if *role == Role::System && text.lines().count() > 3 {
                let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
                lines.push(format!("system: {} … ({} lines)", clip(first, l.width), text.lines().count()));
                return lines;
            }
            for (i, line) in text.trim_end().lines().enumerate() {
                lines.push(if i == 0 {
                    format!("{who}: {}", clip(line, l.width * 4))
                } else {
                    format!("  {}", clip(line, l.width * 4))
                });
            }
            lines
        }
        Event::Thinking { text, .. } if l.thinking => {
            let all: Vec<&str> = text.trim().lines().filter(|x| !x.trim().is_empty()).collect();
            let mut lines: Vec<String> =
                all.iter().take(3).map(|x| format!("  (thinking) {}", clip(x, l.width))).collect();
            if all.len() > 3 {
                lines.push(format!("  (thinking) … {} more lines", all.len() - 3));
            }
            lines
        }
        Event::ToolCall { tool, name, input, .. } => {
            vec![format!("  > {}", call_line(*tool, name.as_deref(), input, l.width))]
        }
        Event::ToolResult { output, error, .. } => {
            let mut lines = Vec::new();
            let all: Vec<&str> = output.trim_end().lines().collect();
            let mark = if *error { "  ! " } else { "  | " };
            if all.is_empty() {
                lines.push(format!("{mark}(no output)"));
            } else if all.len() <= l.head + l.tail + 1 {
                lines.extend(all.iter().map(|x| format!("{mark}{}", clip(x, l.width))));
            } else {
                lines.extend(all[..l.head].iter().map(|x| format!("{mark}{}", clip(x, l.width))));
                lines.push(format!("{mark}… {} more lines …", all.len() - l.head - l.tail));
                lines.extend(all[all.len() - l.tail..].iter().map(|x| format!("{mark}{}", clip(x, l.width))));
            }
            lines
        }
        Event::Subagent { id, agent_type, .. } => {
            vec![format!(
                "  (started subagent {}{id})",
                agent_type.as_ref().map(|a| format!("{a} ")).unwrap_or_default()
            )]
        }
        _ => Vec::new(),
    }
}

/// A whole session.
pub fn session(s: &Session, l: &Limits) -> String {
    let mut out = header(&s.header, l.tz);
    out.push('\n');
    for e in &s.events {
        for line in event(e, l) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

/// The session with every line numbered, for a reviewer to cite.
pub fn numbered(s: &Session, l: &Limits) -> String {
    session(s, l).lines().enumerate().map(|(i, line)| format!("{:>5}  {line}\n", i + 1)).collect()
}

/// A tool call on one line: `shell: cargo test`, `read: src/main.rs`, or the name and arguments.
fn call_line(tool: Tool, name: Option<&str>, input: &Value, width: usize) -> String {
    let field = |keys: &[&str]| -> Option<String> {
        let o = input.as_object()?;
        keys.iter().find_map(|k| {
            o.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| match v {
                Value::String(s) => s.clone(),
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "),
                other => other.to_string(),
            })
        })
    };
    let kind = match tool {
        Tool::Shell => "shell",
        Tool::Read => "read",
        Tool::Write => "write",
        Tool::Edit => "edit",
        Tool::Search => "search",
        Tool::Web => "web",
        Tool::Agent => "agent",
        Tool::Todo => "todo",
        Tool::Other => name.unwrap_or("tool"),
    };
    let detail = match tool {
        Tool::Shell => field(&["command", "commandline", "cmd"]),
        Tool::Read | Tool::Write | Tool::Edit => {
            field(&["file_path", "path", "absolutepath", "targetfile", "filepath", "file", "directorypath"])
        }
        Tool::Search => field(&["pattern", "query", "regex", "glob"]),
        Tool::Web => field(&["url", "query", "uri"]),
        Tool::Agent => field(&["description", "prompt", "task"]),
        _ => None,
    };
    let detail = detail.unwrap_or_else(|| input.to_string());
    let first = detail.lines().next().unwrap_or("");
    let more = detail.lines().count().saturating_sub(1);
    let mut s = format!("{kind}: {}", clip(first, width));
    if more > 0 {
        s.push_str(&format!(" (+{more} lines)"));
    }
    s
}

fn clip(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        return s.to_string();
    }
    let mut out: String = s.chars().take(width).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn calls_and_outputs_are_short() {
        let s = Session {
            header: Header { format: 1, id: "s".into(), harness: Some("pi".into()), ..Default::default() },
            events: vec![
                Event::Message { role: Role::User, text: "list".into(), t: None, model: None },
                Event::ToolCall {
                    id: "1".into(),
                    tool: Tool::Shell,
                    name: Some("bash".into()),
                    input: json!({"command": "seq 100"}),
                    t: None,
                },
                Event::ToolResult {
                    id: "1".into(),
                    output: (1..=100).map(|i| i.to_string()).collect::<Vec<_>>().join("\n"),
                    error: false,
                    t: None,
                },
            ],
        };
        let text = session(&s, &Limits::default());
        assert!(text.contains("user: list"), "{text}");
        assert!(text.contains("  > shell: seq 100"), "{text}");
        assert!(text.contains("  | … 88 more lines …"), "{text}");
        assert!(text.contains("  | 100\n"), "{text}");
        assert!(numbered(&s, &Limits::default()).starts_with("    1  session s · pi"));
    }
}
