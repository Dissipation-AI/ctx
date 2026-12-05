//! Sessions already in this format: ctx's recordings of harnesses that save nothing
//! (`<data>/sessions/<harness>/<id>.jsonl`) and ctx-harness's own sessions.

use crate::{Event, Found, Header, Session};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub fn find(root: &Path) -> Vec<Found> {
    let mut out = Vec::new();
    for dir in crate::dirs(root) {
        let harness = dir.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        for f in crate::files(&dir, ".jsonl") {
            let Some(id) = f.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
            let Some((ms, bytes)) = crate::stat(&f) else { continue };
            // A recording in the harness's own format (pi's plugin writes pi's) is read as that.
            let native = first_line(&f).is_some_and(|l| l.contains("\"format\""));
            out.push(Found { id, harness: harness.clone(), path: f, modified_ms: ms, bytes, parent: None, native });
        }
    }
    out
}

/// Sessions written in this format straight into `dir` by one harness (ctx-harness's own).
pub fn find_flat(dir: &Path, harness: &str) -> Vec<Found> {
    let mut out = Vec::new();
    for f in crate::files(dir, ".jsonl") {
        let Some(id) = f.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        let Some((ms, bytes)) = crate::stat(&f) else { continue };
        // A subagent names its parent in its header.
        let parent =
            first_line(&f).and_then(|l| Session::from_jsonl(&l)).and_then(|s| s.header.parent.map(|p| p.session));
        out.push(Found { id, harness: harness.into(), path: f, modified_ms: ms, bytes, parent, native: true });
    }
    out
}

fn first_line(path: &Path) -> Option<String> {
    use std::io::BufRead;
    let f = std::fs::File::open(path).ok()?;
    let mut line = String::new();
    std::io::BufReader::new(f).take(64 * 1024).read_line(&mut line).ok()?;
    Some(line)
}

/// A file in this format outside the usual folders.
pub fn found_at(path: &Path) -> Option<Found> {
    let text = std::fs::read_to_string(path).ok()?;
    let s = Session::from_jsonl(text.lines().next()?)?;
    let (ms, bytes) = crate::stat(path)?;
    Some(Found {
        id: s.header.id,
        harness: s.header.harness.unwrap_or_else(|| "unknown".into()),
        path: path.to_path_buf(),
        modified_ms: ms,
        bytes,
        parent: s.header.parent.map(|p| p.session),
        native: true,
    })
}

pub fn load(path: &Path) -> Result<Session, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    let mut s = Session::from_jsonl(&text).ok_or_else(|| format!("{} isn't a ctx session file", path.display()))?;
    s.header.source.get_or_insert_with(|| path.display().to_string());
    Ok(s)
}

/// Appends a session as it happens: the header first, then events, one line each, flushed as they
/// come so `ctx follow session` sees them.
pub struct Recorder {
    file: std::fs::File,
    pub path: PathBuf,
}

impl Recorder {
    /// Start (or continue) `<root>/<harness>/<id>.jsonl`.
    pub fn open(root: &Path, header: &Header) -> std::io::Result<Recorder> {
        let harness = header.harness.as_deref().unwrap_or("unknown");
        let dir = root.join(harness);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.jsonl", header.id));
        let fresh = !path.exists();
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
        let mut r = Recorder { file, path };
        if fresh {
            let line = Session { header: header.clone(), events: Vec::new() }.to_jsonl();
            r.file.write_all(line.as_bytes())?;
        }
        Ok(r)
    }

    pub fn push(&mut self, e: &Event) -> std::io::Result<()> {
        let mut line = serde_json::to_string(e).map_err(std::io::Error::other)?;
        line.push('\n');
        self.file.write_all(line.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Role, Roots};

    #[test]
    fn recordings_are_found_and_read_back() {
        let root = std::env::temp_dir().join(format!("ctx-sessions-native-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let header = Header { format: 1, id: "r1".into(), harness: Some("pi".into()), ..Default::default() };
        let mut r = Recorder::open(&root.join("sessions"), &header).unwrap();
        r.push(&Event::Message { role: Role::User, text: "hi".into(), t: None, model: None }).unwrap();
        drop(r);
        let mut r = Recorder::open(&root.join("sessions"), &header).unwrap();
        r.push(&Event::Message { role: Role::Assistant, text: "yo".into(), t: None, model: None }).unwrap();
        let roots = Roots::for_home(root.join("nohome"), Some(root.clone()));
        let f = crate::resolve(&roots, "r1").unwrap();
        assert_eq!(f.harness, "pi");
        let s = crate::load(&f).unwrap();
        assert_eq!(s.events.len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
