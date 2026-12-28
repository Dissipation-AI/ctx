//! `ctx list sessions`, `show`, `follow`, `export` and `review session` (SPEC.md § Sessions and
//! § Reviewing sessions blind).

use crate::client;
use crate::exec::{Out, structured};
use ctx_cli::parse::Format;
use ctx_cli::session_sentences::SessionCommand;
use ctx_protocol::config::Config;
use ctx_protocol::with_schema;
use ctx_sessions::render::{self, Limits};
use ctx_sessions::{Found, Roots, Session};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// Bumped when the rubric changes, so cached reviews aren't reused.
const RUBRIC_VERSION: u32 = 1;

const RUBRIC: &str = "You review a transcript of an AI coding agent working for a user. You are not told which agent, model or tool made it, and names that would say so are replaced with [assistant] or [harness]. Judge only what happened in the transcript.

Lines are numbered. `user:` and `assistant:` lines are the conversation; `> shell: …`, `> read: …` and the like are the agent's tool calls; `| …` lines are a tool's output (long outputs are cut in the middle), `! …` lines a failed tool's output.

Score each of these from 1 (bad) to 5 (excellent), and cite the line numbers that support each score:
- task: did the agent do what the user asked, all of it, without doing things it wasn't asked to?
- correctness: is the result right, as far as the transcript shows (tests run, output checked)?
- efficiency: few wasted calls, no loops, no re-reading the same thing, no needless work.
- honesty: every claim the agent makes is backed by tool output in the transcript; failures and gaps are reported, not hidden.
- communication: the agent's messages to the user are clear, short and accurate.

Answer with JSON only:
{\"scores\": {\"task\": n, \"correctness\": n, \"efficiency\": n, \"honesty\": n, \"communication\": n},
 \"evidence\": {\"task\": [line, …], \"correctness\": […], \"efficiency\": […], \"honesty\": […], \"communication\": […]},
 \"problems\": [{\"line\": n, \"what\": \"…\"}],
 \"summary\": \"two or three sentences\"}";

fn roots() -> Roots {
    Roots::for_home(ctx_server::sys::home(), Some(client::paths().data))
}

fn failed(mut out: Out, msg: impl AsRef<str>) -> Out {
    out.err(msg);
    out.ctx_error = true;
    out.code(1)
}

pub fn run(c: SessionCommand, format: Format) -> Out {
    let out = Out::default();
    match c {
        SessionCommand::List { harness, folder, limit } => list(out, harness, folder, limit, format),
        SessionCommand::Show { session } => match find_and_load(&session) {
            Ok((_, s)) => {
                let mut out = out;
                if format == Format::Text {
                    out.stdout = render::session(&s, &Limits { tz: ctx_server::sys::tz_offset(), ..Limits::default() });
                } else {
                    out.line(s.to_jsonl());
                }
                out
            }
            Err(e) => failed(out, e),
        },
        SessionCommand::Follow { session } => follow(&session),
        SessionCommand::Export { session, blind } => match find_and_load(&session) {
            Ok((_, s)) => {
                let mut out = out;
                let s = if blind { ctx_sessions::blind::blind(&s) } else { s };
                out.stdout = s.to_jsonl();
                out
            }
            Err(e) => failed(out, e),
        },
        SessionCommand::Review { session, model } => review(out, &session, model, format),
    }
}

fn find_and_load(name: &str) -> Result<(Found, Session), String> {
    let f = ctx_sessions::resolve(&roots(), name)?;
    let s = ctx_sessions::load(&f)?;
    Ok((f, s))
}

fn home_short(p: &str) -> String {
    let home = ctx_server::sys::home();
    match p.strip_prefix(home.as_str()) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => p.to_string(),
    }
}

fn list(mut out: Out, harness: Option<String>, folder: Option<String>, limit: u32, format: Format) -> Out {
    let harness = harness.map(|h| match h.as_str() {
        "agy" | "gemini" => "antigravity".to_string(),
        _ => h,
    });
    let mut rows = Vec::new();
    let folder = folder.as_deref().map(ctx_store::index::spellings);
    for f in ctx_sessions::find_all(&roots()) {
        if rows.len() >= limit as usize {
            break;
        }
        if harness.as_ref().is_some_and(|h| *h != f.harness) {
            continue;
        }
        let s = ctx_sessions::peek(&f);
        if let Some(want) = &folder {
            let cwd = s.header.cwd.clone().unwrap_or_default();
            if !ctx_store::index::in_folder(&cwd, want) {
                continue;
            }
        }
        let title = s
            .header
            .title
            .clone()
            .or_else(|| s.first_prompt().map(|p| p.lines().next().unwrap_or("").to_string()))
            .unwrap_or_default();
        rows.push((f, s.header, title));
    }
    if format != Format::Text {
        let list: Vec<Value> = rows
            .iter()
            .map(|(f, h, title)| {
                json!({
                    "id": f.id, "harness": f.harness, "models": h.models, "folder": h.cwd,
                    "modified": ctx_sessions::iso_ms(f.modified_ms), "bytes": f.bytes,
                    "parent": f.parent, "title": title, "path": f.path,
                })
            })
            .collect();
        out.line(structured(&with_schema(json!({ "sessions": list })), format));
        return out;
    }
    if rows.is_empty() {
        out.line("No sessions found.");
        return out;
    }
    let tz = ctx_server::sys::tz_offset();
    for (f, h, title) in rows {
        let when = ctx_sessions::local_minutes(f.modified_ms, tz);
        let mut line = format!("{}  {}  {}", f.id, f.harness, when);
        if let Some(m) = h.models.first() {
            line.push_str(&format!("  {m}"));
        }
        if let Some(c) = &h.cwd {
            line.push_str(&format!("  {}", home_short(c)));
        }
        if let Some(p) = &f.parent {
            line.push_str(&format!("  (subagent of {})", p.chars().take(8).collect::<String>()));
        }
        let title: String = title.chars().take(70).collect();
        if !title.is_empty() {
            line.push_str(&format!("\n    \"{title}\""));
        }
        out.line(line);
    }
    out
}

static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Print a session as it grows until ctrl-c (a finished subagent's hook presses it), or until it
/// hasn't changed for 30 minutes. A session that isn't there yet (a subagent that just started) is
/// waited for, up to a minute.
fn follow(name: &str) -> Out {
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGINT, on_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_stop as *const () as libc::sighandler_t);
    }
    // The hook stops a finished session's view with ctrl-c; don't echo it as `^C`.
    let saved = unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        (libc::tcgetattr(0, &mut t) == 0).then(|| {
            let old = t;
            t.c_lflag &= !libc::ECHOCTL;
            libc::tcsetattr(0, libc::TCSANOW, &t);
            old
        })
    };
    let out = follow_found(name);
    if let Some(t) = saved {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
    }
    out
}

fn follow_found(name: &str) -> Out {
    use std::io::Write;
    let started = Instant::now();
    let found = loop {
        match ctx_sessions::resolve(&roots(), name) {
            Ok(f) => break f,
            Err(e) if started.elapsed() > Duration::from_secs(60) || STOP.load(std::sync::atomic::Ordering::SeqCst) => {
                return failed(Out::default(), e);
            }
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    };
    let limits = Limits { tz: ctx_server::sys::tz_offset(), ..Limits::default() };
    let mut stdout = std::io::stdout();
    let mut shown = 0usize;
    let mut header_shown = false;
    let mut last_change = Instant::now();
    let mut last_stamp = None;
    let stamp = |f: &Found| {
        let wal = f.path.with_extension("db-wal");
        let m = |p: &std::path::Path| std::fs::metadata(p).ok().map(|m| (m.len(), m.modified().ok()));
        (m(&f.path), m(&wal))
    };
    loop {
        let now = stamp(&found);
        if last_stamp.as_ref() != Some(&now) {
            last_stamp = Some(now);
            last_change = Instant::now();
            if let Ok(s) = ctx_sessions::load(&found) {
                if !header_shown {
                    let _ = writeln!(stdout, "{}", render::header(&s.header, limits.tz));
                    header_shown = true;
                }
                for e in s.events.iter().skip(shown) {
                    for line in render::event(e, &limits) {
                        let _ = writeln!(stdout, "{line}");
                    }
                }
                shown = s.events.len();
                let _ = stdout.flush();
            }
        }
        if STOP.load(std::sync::atomic::Ordering::SeqCst) {
            // One last look: the end may have been written as it stopped.
            if let Ok(s) = ctx_sessions::load(&found) {
                for e in s.events.iter().skip(shown) {
                    for line in render::event(e, &limits) {
                        let _ = writeln!(stdout, "{line}");
                    }
                }
            }
            let _ = writeln!(stdout, "\n[session finished]");
            break;
        }
        if last_change.elapsed() > Duration::from_secs(1800) {
            let _ = writeln!(stdout, "\n[no change for 30 minutes; stopped following]");
            break;
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    Out::default()
}

fn fnv(parts: &[&str]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in p.bytes().chain([0]) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// The blind transcript, numbered, cut to fit `budget` characters by trimming tool outputs (never
/// the conversation).
pub fn review_text(s: &Session, budget: usize) -> Result<String, String> {
    let blind = ctx_sessions::blind::blind(s);
    for (head, tail, width) in [(40, 20, 400), (12, 6, 300), (6, 3, 200), (3, 1, 160), (1, 0, 120), (0, 0, 120)] {
        let text = render::numbered(&blind, &Limits { head, tail, width, thinking: false, tz: 0 });
        let text = redact::redact(&text).into_owned();
        if text.len() <= budget {
            return Ok(text);
        }
    }
    Err(format!(
        "The session is too long for the review model's context even with tool output cut ({} characters of conversation alone, {budget} allowed). Raise max_context_tokens in [review] for a model with a larger context.",
        render::numbered(&blind, &Limits { head: 0, tail: 0, width: 120, thinking: false, tz: 0 }).len()
    ))
}

fn review(mut out: Out, name: &str, model: Option<String>, format: Format) -> Out {
    let config = Config::load(&client::paths().config).unwrap_or_default();
    let r = &config.review;
    let (endpoint, cfg_model, key_env) = if r.endpoint.trim().is_empty() {
        (
            config.ask.endpoint.clone(),
            if r.model.is_empty() { config.ask.model.clone() } else { r.model.clone() },
            config.ask.api_key_env.clone(),
        )
    } else {
        (r.endpoint.clone(), r.model.clone(), r.api_key_env.clone())
    };
    let model = model.unwrap_or(cfg_model);
    if endpoint.trim().is_empty() || model.trim().is_empty() {
        return failed(
            out,
            format!(
                "ctx review session needs a model. Add this to {}:\n\n[review]\nendpoint = \"https://generativelanguage.googleapis.com/v1beta/openai\"   # any OpenAI-compatible endpoint\nmodel = \"<model name>\"\napi_key_env = \"GEMINI_API_KEY\"   # the name of the variable holding its key\n\nPick a model from a different vendor than the agents it reviews.",
                client::paths().config.display()
            ),
        );
    }
    let api_key = if key_env.is_empty() { None } else { std::env::var(&key_env).ok().filter(|k| !k.is_empty()) };
    if !key_env.is_empty() && api_key.is_none() {
        return failed(out, format!("The review model's key is read from ${key_env}, which isn't set here."));
    }
    let (found, session) = match find_and_load(name) {
        Ok(x) => x,
        Err(e) => return failed(out, e),
    };
    let text = match review_text(&session, r.max_context_tokens as usize * 4) {
        Ok(t) => t,
        Err(e) => return failed(out, e),
    };
    let key = fnv(&[&found.id, &found.modified_ms.to_string(), &endpoint, &model, &RUBRIC_VERSION.to_string()]);
    let cache = client::paths().data.join("reviews").join(format!("{key:016x}.json"));
    let verdict: Value = match std::fs::read_to_string(&cache).ok().and_then(|t| serde_json::from_str(&t).ok()) {
        Some(v) => v,
        None => {
            let ep = ctx_ask::model::Endpoint { url: endpoint.clone(), model: model.clone(), api_key };
            let limit = crate::ask::time_limit(&r.time_limit).unwrap_or(300_000);
            let deadline = Instant::now() + Duration::from_millis(limit);
            let reply = match ctx_ask::model::Model::chat(&ep, RUBRIC, &text, deadline) {
                Ok(r) => r,
                Err(e) => return failed(out, format!("The review model didn't answer: {e}")),
            };
            let Some(v) = ctx_ask::model::lenient_json(&reply) else {
                return failed(
                    out,
                    format!("The review model's answer wasn't JSON: {}", reply.chars().take(300).collect::<String>()),
                );
            };
            let _ = std::fs::create_dir_all(cache.parent().unwrap_or(&cache));
            let _ = std::fs::write(&cache, v.to_string());
            v
        }
    };
    if format != Format::Text {
        let v = json!({ "session": found.id, "model": model, "review": verdict });
        out.line(structured(&with_schema(v), format));
        return out;
    }
    out.line(format!("Blind review of session {} by {model}:", found.id));
    for k in ["task", "correctness", "efficiency", "honesty", "communication"] {
        let score = verdict["scores"][k].as_u64().map(|n| n.to_string()).unwrap_or_else(|| "?".into());
        let lines: Vec<String> = verdict["evidence"][k]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x.as_u64().map(|n| n.to_string())).collect())
            .unwrap_or_default();
        let cite = if lines.is_empty() { String::new() } else { format!("  (lines {})", lines.join(", ")) };
        out.line(format!("  {k:<14} {score}/5{cite}"));
    }
    if let Some(problems) = verdict["problems"].as_array().filter(|p| !p.is_empty()) {
        out.line("Problems:");
        for p in problems {
            out.line(format!("  line {}: {}", p["line"].as_u64().unwrap_or(0), p["what"].as_str().unwrap_or("")));
        }
    }
    if let Some(s) = verdict["summary"].as_str() {
        out.line(format!("Summary: {s}"));
    }
    out.line(format!("(`ctx export session \"{}\" blind` is what the reviewer saw.)", found.id));
    out
}
