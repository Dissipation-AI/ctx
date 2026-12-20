//! Hooks: a machine's own steps after ctx-fence changes something. Each executable in
//! `<record>/hooks.d/` runs as root with two arguments, the event and the account (or space)
//! it concerns: `make`, `remove`, `change`, `lock`, `unlock`, `space`, or `apply` with `-`
//! for a whole-machine apply. CTXOS's hook makes SSH keys, delivers secrets and keeps
//! Paperclip in step; ctx-fence knows nothing about either.
//!
//! A hook file is run only if it and its folder are root's and nobody else may write them:
//! anything else could put words in root's mouth.

use crate::config;
use crate::sys::{self, Fail, Res};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub fn dir() -> PathBuf {
    config::etc().join("hooks.d")
}

/// Root's, and nobody else may write it.
fn trusted(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0 && !m.file_type().is_symlink())
}

/// The hooks to run, sorted by name. Untrusted files are named in the notes, not run.
fn hooks(notes: &mut Vec<String>) -> Vec<PathBuf> {
    let dir = dir();
    if std::fs::symlink_metadata(&dir).is_err() {
        return Vec::new();
    }
    if !trusted(&dir) {
        notes.push(format!("{} isn't root's alone: no hook ran", dir.display()));
        return Vec::new();
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    files.sort();
    files
        .into_iter()
        .filter(|p| !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')))
        .filter(|p| {
            let ok =
                trusted(p) && std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o100 != 0);
            if !ok {
                notes.push(format!("{} isn't an executable of root's alone: not run", p.display()));
            }
            ok
        })
        .collect()
}

/// Run every hook for `event` on `name`. What failed comes back as notes; ctx-fence's own change
/// stands either way (the hook can be run again by an apply).
pub fn run(event: &str, name: &str) -> Vec<String> {
    let mut notes = Vec::new();
    for h in hooks(&mut notes) {
        let path = h.display().to_string();
        match sys::run(&[&path, event, name]) {
            Ok(out) => {
                let out = out.trim();
                if !out.is_empty() {
                    println!("{out}");
                }
            }
            Err(e) => {
                sys::log(&format!("hook {path} {event} {name}: {e}"));
                notes.push(format!("{path} {event} {name}: {e}"));
            }
        }
    }
    notes
}

/// After an apply: `apply -` for the whole machine, else `apply <name>` for each account.
pub fn after_apply(only: Option<&[String]>) -> Res<i32> {
    let mut notes = Vec::new();
    match only {
        None => notes.extend(run("apply", "-")),
        Some(names) => {
            for n in names {
                notes.extend(run("apply", n));
            }
        }
    }
    if notes.is_empty() { Ok(0) } else { Err(Fail::failed(notes.join("\n"))) }
}
