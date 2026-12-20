//! Agent sessions from every harness in one format (SPEC.md § Sessions): reading them, listing
//! them, showing and following them, and the blind form a reviewer model sees.
//!
//! Each harness keeps its own records; a module per harness reads them into [`Session`]:
//! [`claude`] (Claude Code JSONL), [`pi`] (pi JSONL), [`antigravity`] (Antigravity CLI's SQLite and
//! protobuf), [`codex`] (Codex rollouts) and [`native`] (files already in this format: ctx's own
//! recordings and ctx-harness).

pub mod antigravity;
pub mod blind;
pub mod claude;
pub mod codex;
pub mod native;
pub mod pb;
pub mod pi;
pub mod render;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// The format's version, in every header.
pub const FORMAT: u32 = 1;

/// Who started a subagent's session.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct Parent {
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

/// The first line: what the session is and how it ran. Fields a harness doesn't record are left
/// out, never guessed.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct Header {
    pub format: u32,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness_version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub params: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<Parent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// One line after the header.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Message {
        role: Role,
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        t: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Thinking {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        t: Option<String>,
    },
    ToolCall {
        id: String,
        /// The common kind (see [`Tool`]).
        tool: Tool,
        /// The harness's own name for the tool.
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        input: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        t: Option<String>,
    },
    ToolResult {
        id: String,
        output: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        t: Option<String>,
    },
    Usage {
        #[serde(skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_read_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Subagent {
        id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        agent_type: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        session: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    System,
}

/// What a tool call does, whatever the harness calls it.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Tool {
    Shell,
    Read,
    Write,
    Edit,
    Search,
    Web,
    Agent,
    Todo,
    Other,
}

impl Tool {
    /// The kind of a harness's tool, from its name.
    pub fn of(name: &str) -> Tool {
        let n = name.to_ascii_lowercase();
        let n = n.rsplit("__").next().unwrap_or(&n);
        match n {
            "bash" | "shell" | "run_command" | "exec_command" | "local_shell" | "run_shell_command" | "command"
            | "terminal" | "powershell" => Tool::Shell,
            "read" | "read_file" | "view_file" | "view" | "cat" | "notebookread" | "list_dir" | "ls"
            | "read_many_files" => Tool::Read,
            "write" | "write_file" | "create_file" | "write_to_file" => Tool::Write,
            "edit"
            | "edit_file"
            | "multiedit"
            | "replace"
            | "apply_patch"
            | "str_replace"
            | "replace_file_content"
            | "notebookedit"
            | "multi_replace_file_content" => Tool::Edit,
            "grep" | "glob" | "search" | "find" | "grep_search" | "find_by_name" | "codebase_search"
            | "search_files" => Tool::Search,
            "webfetch" | "websearch" | "web_fetch" | "web_search" | "search_web" | "read_url" | "fetch"
            | "read_url_content" | "execute_url" => Tool::Web,
            "agent" | "task" | "invoke_subagent" | "subagent" | "spawn_agent" | "run_subagent" => Tool::Agent,
            "todowrite" | "todo_write" | "update_plan" | "todoread" | "manage_task" => Tool::Todo,
            _ => Tool::Other,
        }
    }
}

/// A session: its header and events, in order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Session {
    pub header: Header,
    pub events: Vec<Event>,
}

impl Session {
    /// JSON Lines: the header, then one event per line.
    pub fn to_jsonl(&self) -> String {
        let mut out = String::new();
        let mut h = serde_json::to_value(&self.header).unwrap_or(Value::Null);
        if let Value::Object(m) = &mut h {
            let mut with_type = Map::new();
            with_type.insert("type".into(), "session".into());
            with_type.extend(std::mem::take(m));
            *m = with_type;
        }
        out.push_str(&h.to_string());
        out.push('\n');
        for e in &self.events {
            out.push_str(&serde_json::to_string(e).unwrap_or_default());
            out.push('\n');
        }
        out
    }

    /// Parse JSON Lines in this format (lines that aren't events are skipped).
    pub fn from_jsonl(text: &str) -> Option<Session> {
        let mut lines = text.lines().filter(|l| !l.trim().is_empty());
        let first: Value = serde_json::from_str(lines.next()?).ok()?;
        if first.get("type").and_then(Value::as_str) != Some("session") {
            return None;
        }
        let header: Header = serde_json::from_value(first).ok()?;
        let events = lines.filter_map(|l| serde_json::from_str(l).ok()).collect();
        Some(Session { header, events })
    }

    /// The first thing the user asked, for titles.
    pub fn first_prompt(&self) -> Option<&str> {
        self.events.iter().find_map(|e| match e {
            Event::Message { role: Role::User, text, .. } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
    }
}

/// A session found on disk, before it's read whole.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Found {
    pub id: String,
    pub harness: String,
    pub path: PathBuf,
    /// Last change, Unix milliseconds.
    pub modified_ms: i64,
    pub bytes: u64,
    /// Set for a subagent: the parent session's id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Already in this format (ctx's recordings, ctx-harness), whatever the harness.
    #[serde(skip)]
    pub native: bool,
}

/// Where each harness keeps its sessions, under a home folder, and ctx's own recordings.
#[derive(Debug, Clone)]
pub struct Roots {
    pub home: PathBuf,
    /// ctx's data folder: recordings are in `<data>/sessions/<harness>/`.
    pub data: Option<PathBuf>,
}

impl Roots {
    pub fn for_home(home: impl Into<PathBuf>, data: Option<PathBuf>) -> Roots {
        Roots { home: home.into(), data }
    }
}

/// Every session on disk, newest first.
pub fn find_all(roots: &Roots) -> Vec<Found> {
    let mut all = Vec::new();
    all.extend(claude::find(&roots.home));
    all.extend(pi::find(&roots.home));
    all.extend(antigravity::find(&roots.home));
    all.extend(codex::find(&roots.home));
    all.extend(native::find_flat(&roots.home.join(".ctx-harness/sessions"), "ctx-harness"));
    if let Some(d) = &roots.data {
        all.extend(native::find(&d.join("sessions")));
    }
    all.sort_by_key(|f| std::cmp::Reverse(f.modified_ms));
    all
}

/// A session by its id, a unique prefix of it, or its file's path.
pub fn resolve(roots: &Roots, name: &str) -> Result<Found, String> {
    let p = Path::new(name);
    if p.is_file() {
        let found = find_all(roots).into_iter().find(|f| same_file(&f.path, p));
        return found
            .or_else(|| antigravity::found_at(p))
            .or_else(|| native::found_at(p))
            .ok_or_else(|| format!("{name} isn't a session ctx can read."));
    }
    let all = find_all(roots);
    if let Some(f) = all.iter().find(|f| f.id == name) {
        return Ok(f.clone());
    }
    let matches: Vec<&Found> = all.iter().filter(|f| f.id.starts_with(name)).collect();
    match matches.len() {
        0 => Err(format!("There's no session \"{name}\". `ctx list sessions` shows them.")),
        1 => Ok(matches[0].clone()),
        n => Err(format!(
            "\"{name}\" starts {n} sessions' ids ({}…); give more of it.",
            matches.iter().take(3).map(|f| f.id.as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Read a session whole.
pub fn load(found: &Found) -> Result<Session, String> {
    if found.native {
        return native::load(&found.path);
    }
    let s = match found.harness.as_str() {
        "claude" => claude::load(&found.path),
        "pi" => pi::load(&found.path),
        "antigravity" => antigravity::load(&found.path),
        "codex" => codex::load(&found.path),
        _ => native::load(&found.path),
    }?;
    Ok(s)
}

/// The start of a session, cheaply: enough for its folder, models and first prompt.
pub fn peek(found: &Found) -> Session {
    if found.harness == "antigravity" && !found.native {
        return antigravity::load(&found.path).unwrap_or_default();
    }
    let mut buf = Vec::new();
    if let Ok(f) = std::fs::File::open(&found.path) {
        use std::io::Read;
        let _ = f.take(256 * 1024).read_to_end(&mut buf);
    }
    let text = String::from_utf8_lossy(&buf);
    let text = match text.rfind('\n') {
        Some(i) => &text[..i],
        None => &text[..],
    };
    let mut s = if found.native {
        Session::from_jsonl(text).unwrap_or_default()
    } else {
        match found.harness.as_str() {
            "claude" => claude::parse(text),
            "pi" => pi::parse(text),
            "codex" => codex::parse(text),
            _ => Session::default(),
        }
    };
    if s.header.id.is_empty() {
        s.header.id = found.id.clone();
    }
    s.header.harness.get_or_insert_with(|| found.harness.clone());
    s
}

/// Last-modified time of a file in Unix milliseconds, and its size.
pub(crate) fn stat(path: &Path) -> Option<(i64, u64)> {
    let m = std::fs::metadata(path).ok()?;
    let ms = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    Some((ms, m.len()))
}

/// Files in `dir` (not recursive) whose names end with `suffix`.
pub(crate) fn files(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    rd.flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(suffix)))
        .collect()
}

/// Sub-folders of `dir`.
pub(crate) fn dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()
}

/// An ISO time from Unix milliseconds.
pub fn iso_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3600, rem % 3600 / 60, rem % 60, ms.rem_euclid(1000))
}

/// Unix milliseconds from `2026-12-05T22:41:03.123Z` (or with a `+hh:mm` offset).
pub fn parse_iso_ms(s: &str) -> Option<i64> {
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    let mut rest = &s[19..];
    let mut ms = 0;
    if let Some(f) = rest.strip_prefix('.') {
        let digits: String = f.chars().take_while(char::is_ascii_digit).collect();
        ms = format!("{:0<3}", &digits[..digits.len().min(3)]).parse().unwrap_or(0);
        rest = &f[digits.len()..];
    }
    let offset = match rest.as_bytes().first() {
        Some(b'+' | b'-') if rest.len() >= 6 => {
            let sign = if rest.starts_with('-') { -1 } else { 1 };
            sign * (rest[1..3].parse::<i64>().ok()? * 3600 + rest[4..6].parse::<i64>().ok()? * 60)
        }
        _ => 0,
    };
    let days = days_from_civil(y, mo as u32, d as u32);
    Some(((days * 86_400 + h * 3600 + mi * 60 + se) - offset) * 1000 + ms)
}

/// `2026-12-05 15:41` in a time zone `tz` seconds east of UTC.
pub fn local_minutes(ms: i64, tz: i64) -> String {
    let secs = ms.div_euclid(1000) + tz;
    let (y, m, d) = civil(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", rem / 3600, rem % 3600 / 60)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Days since 1970-01-01 to (year, month, day).
fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Text of a content value that is a string or a list of `{type: text, text}` blocks.
pub(crate) fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| match p {
                Value::String(s) => Some(s.clone()),
                Value::Object(o) => match o.get("type").and_then(Value::as_str) {
                    Some("text" | "input_text" | "output_text") => {
                        o.get("text").and_then(Value::as_str).map(str::to_string)
                    }
                    Some("image") => Some("[image]".into()),
                    _ => o.get("text").and_then(Value::as_str).map(str::to_string),
                },
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub(crate) fn push_model(models: &mut Vec<String>, m: Option<&str>) {
    if let Some(m) = m.filter(|m| !m.is_empty() && !m.starts_with('<'))
        && !models.iter().any(|x| x == m)
    {
        models.push(m.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_round_trip() {
        for ms in [0, 1_764_972_377_143, 1_800_000_000_999] {
            assert_eq!(parse_iso_ms(&iso_ms(ms)), Some(ms));
        }
        assert_eq!(parse_iso_ms("2026-11-23T21:36:31-07:00"), parse_iso_ms("2026-11-24T04:36:31Z"));
        assert_eq!(local_minutes(parse_iso_ms("2026-12-05T22:41:00Z").unwrap(), -7 * 3600), "2026-12-05 15:41");
    }

    #[test]
    fn tools_are_classified_whatever_the_harness_calls_them() {
        assert_eq!(Tool::of("Bash"), Tool::Shell);
        assert_eq!(Tool::of("run_command"), Tool::Shell);
        assert_eq!(Tool::of("Read"), Tool::Read);
        assert_eq!(Tool::of("edit_file"), Tool::Edit);
        assert_eq!(Tool::of("mcp__ctx__shell"), Tool::Shell);
        assert_eq!(Tool::of("invoke_subagent"), Tool::Agent);
        assert_eq!(Tool::of("frobnicate"), Tool::Other);
    }

    #[test]
    fn jsonl_round_trips() {
        let s = Session {
            header: Header { format: FORMAT, id: "x".into(), harness: Some("pi".into()), ..Default::default() },
            events: vec![
                Event::Message { role: Role::User, text: "hi".into(), t: None, model: None },
                Event::ToolCall {
                    id: "1".into(),
                    tool: Tool::Shell,
                    name: Some("bash".into()),
                    input: serde_json::json!({"command": "ls"}),
                    t: None,
                },
                Event::ToolResult { id: "1".into(), output: "a\n".into(), error: false, t: None },
            ],
        };
        let text = s.to_jsonl();
        assert!(text.starts_with("{\"type\":\"session\",\"format\":1,\"id\":\"x\""), "{text}");
        assert_eq!(Session::from_jsonl(&text).unwrap(), s);
        assert_eq!(s.first_prompt(), Some("hi"));
    }

    #[test]
    fn iso_times() {
        assert_eq!(iso_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_ms(1_796_508_377_143), "2026-12-05T22:06:17.143Z");
    }
}
