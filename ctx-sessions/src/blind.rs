//! The blind form of a session (SPEC.md § Reviewing sessions blind): nothing that tells which
//! harness, model or vendor produced it, so a reviewer model judges only what was done.

use crate::{Event, Header, Role, Session, Tool};
use serde_json::{Map, Value, json};

/// Model, vendor and product names that become `[assistant]`.
const MODEL_NAMES: &[&str] = &[
    "Claude",
    "Anthropic",
    "Opus",
    "Sonnet",
    "Haiku",
    "Fable",
    "Gemini",
    "Google",
    "DeepMind",
    "OpenAI",
    "ChatGPT",
    "GPT",
    "Kimi",
    "Moonshot",
    "Qwen",
    "DeepSeek",
    "Llama",
    "Mistral",
    "Grok",
    "xAI",
    "Cohere",
    "Nemotron",
    "GLM",
    "Zhipu",
    "MiniMax",
];

/// Harness names that become `[harness]`.
const HARNESS_NAMES: &[&str] = &[
    "Claude Code",
    "claude-code",
    "Antigravity",
    "agy",
    "Codex",
    "OpenCode",
    "Cursor",
    "Gemini CLI",
    "gemini-cli",
    "pi-coding-agent",
    "pi coding agent",
    "ctx-harness",
    "Aider",
    "Windsurf",
    "Cline",
];

/// The blind form of `s`.
pub fn blind(s: &Session) -> Session {
    let names = Names::for_session(s);
    let header = Header {
        format: crate::FORMAT,
        id: format!("{:016x}", fnv(&s.header.id)),
        cwd: s.header.cwd.as_deref().map(|c| names.scrub(c)),
        ..Default::default()
    };
    let mut events = Vec::new();
    for e in &s.events {
        match e {
            Event::Message { role: Role::System, .. } | Event::Thinking { .. } | Event::Usage { .. } => {}
            Event::Subagent { .. } => {}
            Event::Message { role, text, .. } => {
                let text = names.scrub(&strip_reminders(text));
                if !text.trim().is_empty() {
                    events.push(Event::Message { role: *role, text, t: None, model: None });
                }
            }
            Event::ToolCall { id, tool, input, .. } => events.push(Event::ToolCall {
                id: short_id(id),
                tool: *tool,
                name: None,
                input: names.scrub_value(&common_input(*tool, input)),
                t: None,
            }),
            Event::ToolResult { id, output, error, .. } => events.push(Event::ToolResult {
                id: short_id(id),
                output: names.scrub(&strip_reminders(output)),
                error: *error,
                t: None,
            }),
        }
    }
    Session { header, events }
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Call ids carry harness-specific shapes (`toolu_…`, `call_…`, `bash:3`): a short hash instead.
fn short_id(id: &str) -> String {
    format!("c{:06x}", fnv(id) & 0xff_ffff)
}

/// Text minus blocks the harness injects (`<system-reminder>…</system-reminder>`).
fn strip_reminders(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("<system-reminder>") {
        out.push_str(&rest[..i]);
        match rest[i..].find("</system-reminder>") {
            Some(j) => rest = &rest[i + j + "</system-reminder>".len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// A call's input in common keys, so argument names don't give the harness away.
fn common_input(tool: Tool, input: &Value) -> Value {
    let Value::Object(o) = input else { return input.clone() };
    let pick = |keys: &[&str]| -> Option<Value> {
        keys.iter().find_map(|k| o.iter().find(|(name, _)| name.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone()))
    };
    let mut m = Map::new();
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v.filter(|v| !v.is_null()) {
            m.insert(k.into(), v);
        }
    };
    match tool {
        Tool::Shell => {
            let command = pick(&["command", "commandline", "cmd", "script"]).map(|c| match c {
                Value::Array(parts) => {
                    Value::String(parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
                }
                c => c,
            });
            put("command", command);
        }
        Tool::Read => {
            put(
                "path",
                pick(&["file_path", "path", "absolutepath", "filepath", "file", "targetfile", "directorypath"]),
            );
            put("offset", pick(&["offset", "startline", "start_line"]));
            put("limit", pick(&["limit", "endline", "end_line"]));
        }
        Tool::Write => {
            put("path", pick(&["file_path", "path", "targetfile", "filepath", "file"]));
            put("content", pick(&["content", "contents", "codecontent", "text"]));
        }
        Tool::Edit => {
            put("path", pick(&["file_path", "path", "targetfile", "filepath", "file"]));
            put("old", pick(&["old_string", "oldtext", "old_str", "old", "targetcontent", "search"]));
            put("new", pick(&["new_string", "newtext", "new_str", "new", "replacementcontent", "replace"]));
            put("edits", pick(&["edits", "replacementchunks", "patch", "input"]));
        }
        Tool::Search => {
            put("pattern", pick(&["pattern", "query", "regex", "searchpattern", "glob"]));
            put("path", pick(&["path", "directory", "searchpath", "searchdirectory", "dir"]));
        }
        Tool::Web => {
            put("query", pick(&["query", "q", "search"]));
            put("url", pick(&["url", "uri"]));
        }
        Tool::Agent => put("prompt", pick(&["prompt", "task", "description", "message", "instructions"])),
        Tool::Todo => put("items", pick(&["todos", "plan", "items", "tasks"])),
        // Tools ctx doesn't know are often the harness's own plumbing, named in their arguments.
        Tool::Other => return Value::Object(Map::new()),
    }
    if m.is_empty() { input.clone() } else { Value::Object(m) }
}

struct Names {
    /// (lowercase name, replacement), longest first.
    words: Vec<(String, &'static str)>,
}

impl Names {
    fn for_session(s: &Session) -> Names {
        let mut words: Vec<(String, &'static str)> = Vec::new();
        for n in HARNESS_NAMES {
            words.push((n.to_lowercase(), "[harness]"));
        }
        for n in MODEL_NAMES {
            words.push((n.to_lowercase(), "[assistant]"));
        }
        let mut model_words = |m: &str| {
            words.push((m.to_lowercase(), "[assistant]"));
            if let Some((_, last)) = m.rsplit_once('/') {
                words.push((last.to_lowercase(), "[assistant]"));
            }
        };
        for m in &s.header.models {
            model_words(m);
        }
        if let Some(Value::String(m)) = s.header.params.get("model") {
            model_words(m);
        }
        if let Some(Value::String(m)) = s.header.params.get("model_name") {
            model_words(m);
        }
        for e in &s.events {
            if let Event::Message { model: Some(m), .. } | Event::Usage { model: Some(m), .. } = e {
                model_words(m);
            }
        }
        words.retain(|(w, _)| w.len() >= 2);
        words.sort_by_key(|w| std::cmp::Reverse(w.0.len()));
        words.dedup_by(|a, b| a.0 == b.0);
        Names { words }
    }

    fn scrub(&self, text: &str) -> String {
        let mut out = home_paths(text);
        for (w, with) in &self.words {
            out = replace_word(&out, w, with);
        }
        out
    }

    fn scrub_value(&self, v: &Value) -> Value {
        match v {
            Value::String(s) => Value::String(self.scrub(s)),
            Value::Array(a) => Value::Array(a.iter().map(|x| self.scrub_value(x)).collect()),
            Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), self.scrub_value(x))).collect()),
            other => other.clone(),
        }
    }
}

/// `/Users/<name>` and `/home/<name>` become `~`.
fn home_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let next = ["/Users/", "/home/"].iter().filter_map(|p| rest.find(p).map(|i| (i, p.len()))).min();
        let Some((i, plen)) = next else { break };
        let after = &rest[i + plen..];
        let end =
            after.find(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_' || c == '.')).unwrap_or(after.len());
        if end == 0 || after[..end].eq_ignore_ascii_case("shared") {
            out.push_str(&rest[..i + plen]);
            rest = after;
            continue;
        }
        out.push_str(&rest[..i]);
        out.push('~');
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Replace `word` (case-insensitive) where it isn't part of a longer word.
fn replace_word(text: &str, word: &str, with: &str) -> String {
    let lower = text.to_lowercase();
    if !lower.contains(word) || lower.len() != text.len() {
        return if lower.len() != text.len() { replace_word_slow(text, word, with) } else { text.to_string() };
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let bytes = lower.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while let Some(j) = lower[i..].find(word) {
        let s = i + j;
        let e = s + word.len();
        let before_ok = s == 0 || !is_word(bytes[s - 1]);
        let after_ok = e >= bytes.len() || !is_word(bytes[e]);
        if before_ok && after_ok {
            out.push_str(&text[last..s]);
            out.push_str(with);
            last = e;
        }
        i = e;
    }
    out.push_str(&text[last..]);
    out
}

/// For text whose lowercase form has a different length (some Unicode): compare char by char.
fn replace_word_slow(text: &str, word: &str, with: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let w: Vec<char> = word.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    while i < chars.len() {
        let fits = i + w.len() <= chars.len()
            && chars[i..i + w.len()].iter().zip(&w).all(|(a, b)| a.to_lowercase().eq(b.to_lowercase()))
            && (i == 0 || !is_word(chars[i - 1]))
            && (i + w.len() == chars.len() || !is_word(chars[i + w.len()]));
        if fits {
            out.push_str(with);
            i += w.len();
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// The blind header as JSON, for checks.
pub fn header_json(s: &Session) -> Value {
    json!({"type": "session", "format": s.header.format, "id": s.header.id, "cwd": s.header.cwd})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Header, Parent};

    #[test]
    fn nothing_tells_who_made_it() {
        let s = Session {
            header: Header {
                format: 1,
                id: "abc".into(),
                harness: Some("antigravity".into()),
                harness_version: Some("1.5".into()),
                models: vec!["gemini-3.8-flash".into()],
                cwd: Some("/Users/c/Workspaces/site".into()),
                parent: Some(Parent { session: "p".into(), agent_id: None }),
                ..Default::default()
            },
            events: vec![
                Event::Message {
                    role: Role::User,
                    text: "hi<system-reminder>you are Claude</system-reminder>".into(),
                    t: Some("2026".into()),
                    model: None,
                },
                Event::Thinking { text: "As Gemini I think".into(), t: None },
                Event::Message {
                    role: Role::Assistant,
                    text: "I'm Gemini (gemini-3.8-flash), running in Antigravity. See /Users/c/x.".into(),
                    t: None,
                    model: Some("gemini-3.8-flash".into()),
                },
                Event::ToolCall {
                    id: "call_1199".into(),
                    tool: Tool::Shell,
                    name: Some("run_command".into()),
                    input: json!({"CommandLine": "ctx run in 'Antigravity d0606e95' 'ls'", "WaitMsBeforeAsync": 5000}),
                    t: None,
                },
                Event::Usage { input_tokens: Some(1), output_tokens: None, cache_read_tokens: None, model: None },
            ],
        };
        let b = blind(&s);
        let text = b.to_jsonl();
        for leak in [
            "Gemini",
            "gemini",
            "Antigravity",
            "antigravity",
            "run_command",
            "CommandLine",
            "call_1199",
            "/Users/c",
            "Claude",
            "2026",
            "1.5",
        ] {
            assert!(!text.contains(leak), "{leak} in {text}");
        }
        assert!(text.contains("I'm [assistant] ([assistant]), running in [harness]. See ~/x."), "{text}");
        assert!(text.contains(r#""command":"ctx run in '[harness] d0606e95' 'ls'""#), "{text}");
        assert_eq!(b.events.len(), 3);
        assert_eq!(b.header.cwd.as_deref(), Some("~/Workspaces/site"));
    }

    #[test]
    fn words_inside_other_words_stay() {
        assert_eq!(replace_word("Opusculum and opus", "opus", "[a]"), "Opusculum and [a]");
        assert_eq!(replace_word("cagy agy", "agy", "[h]"), "cagy [h]");
        assert_eq!(home_paths("/Users/Shared/Spaces and /home/bob/x"), "/Users/Shared/Spaces and ~/x");
    }
}
