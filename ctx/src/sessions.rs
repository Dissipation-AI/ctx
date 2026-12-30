//! `ctx list sessions`, `show`, `follow`, and `export session` (SPEC.md § Sessions).

use crate::client;
use crate::exec::{Out, structured};
use ctx_cli::parse::Format;
use ctx_cli::session_sentences::SessionCommand;
use ctx_protocol::with_schema;
use ctx_sessions::render::{self, Limits};
use ctx_sessions::{Found, Roots, Session};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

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
        SessionCommand::Export { session } => match find_and_load(&session) {
            Ok((_, s)) => {
                let mut out = out;
                out.stdout = s.to_jsonl();
                out
            }
            Err(e) => failed(out, e),
        },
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
