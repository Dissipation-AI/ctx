//! What a viewer (CTX.app or `ctx attach`) does with what an agent hands to your session: links
//! open in your browser, documents open from a copy that can't run, text goes to your clipboard.
//!
//! The agent's own server passes it on, and the agent controls that server, so every rule is
//! applied here, in your account.

use crate::Handed;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

/// Files over this size aren't handed over.
pub const MAX_FILE: u64 = 64 * 1024 * 1024;

/// Do what the account `from` asks, or say why not. `runtime`: your private runtime folder, where
/// copies of files go. This waits for the program that opens things, so not on a UI thread.
pub fn take(what: &Handed, file: Option<OwnedFd>, from: &str, runtime: &Path) -> Result<String, String> {
    match what {
        Handed::Link(url) => {
            if !is_link(url) || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err("Only web and mail links open in the person's session.".into());
            }
            open(url)?;
            Ok(format!("Opened {url} for the agent \"{from}\"."))
        }
        Handed::File { name } => {
            let name = handed_name(name);
            if !opens_safely(&name) {
                return Err(format!(
                    "\"{name}\" isn't a document, picture, sound or video, so it doesn't open in the person's session (programs, scripts and apps never do). Put it in a shared folder and tell them."
                ));
            }
            let bytes = read_file(file.ok_or("the file didn't come with the request")?.into(), &name)?;
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            let dir = runtime.join("handed").join(now.as_nanos().to_string());
            let path = dir.join(&name);
            let keep = || -> std::io::Result<()> {
                std::fs::create_dir_all(&dir)?;
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
                std::fs::OpenOptions::new().write(true).create_new(true).mode(0o400).open(&path)?.write_all(&bytes)
            };
            keep().map_err(|e| format!("couldn't keep the file to open: {e}"))?;
            open(&path.display().to_string())?;
            Ok(format!("Opened {name} for the agent \"{from}\" (a copy in {}).", dir.display()))
        }
        Handed::Clipboard(text) => {
            copy(text)?;
            Ok(format!("Copied {} characters to the clipboard for the agent \"{from}\".", text.chars().count()))
        }
    }
}

/// A web or mail link.
pub fn is_link(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://") || l.starts_with("mailto:")
}

/// A handed file's contents. Whoever handed it over still has it open and could make it a pipe
/// that never ends, or change it: only a plain file, and never more than the limit.
fn read_file(f: File, name: &str) -> Result<Vec<u8>, String> {
    let m = f.metadata().map_err(|e| format!("{name}: {e}"))?;
    if !m.is_file() {
        return Err(format!("{name} isn't a file; only files and links can be opened in the person's session."));
    }
    let mut bytes = Vec::new();
    f.take(MAX_FILE + 1).read_to_end(&mut bytes).map_err(|e| format!("{name}: {e}"))?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(format!("{name} is over 64 MB; put it in a shared folder instead."));
    }
    Ok(bytes)
}

/// A handed file's name: its last part, no leading dots, something even if empty.
fn handed_name(name: &str) -> String {
    let clean: String = crate::peer::clean_text(name).chars().filter(|c| !c.is_control()).collect();
    let base = clean.rsplit('/').next().unwrap_or("").trim_start_matches('.').trim();
    if base.is_empty() { "file".into() } else { base.to_string() }
}

/// Kinds of file that open in a viewer or editor, never run: documents, pictures, sound and video.
/// (An allow list: a new kind of runnable file must not slip through.)
fn opens_safely(name: &str) -> bool {
    const KINDS: &[&str] = &[
        "pdf", "txt", "md", "markdown", "csv", "tsv", "json", "log", "rtf", "html", "htm", "xml", "yaml", "yml",
        "toml", "tex", "bib", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "pages", "numbers",
        "key", "epub", "png", "jpg", "jpeg", "gif", "webp", "heic", "tiff", "tif", "bmp", "svg", "ico", "mp3", "m4a",
        "wav", "aac", "flac", "ogg", "mp4", "m4v", "mov", "webm", "mkv", "avi", "ics", "vcf", "eml",
    ];
    name.rsplit_once('.').is_some_and(|(_, ext)| KINDS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// Open a link or file in the person's session (`open` on macOS, `xdg-open` on Linux).
fn open(what: &str) -> Result<(), String> {
    if let Some(r) = to_log(&format!("open {what}")) {
        return r;
    }
    let program = if cfg!(target_os = "macos") { "/usr/bin/open" } else { "xdg-open" };
    let mut c = Command::new(program);
    // Neither a link (checked) nor an absolute path starts with a dash; xdg-open knows no "--".
    if cfg!(target_os = "macos") {
        c.arg("--");
    }
    let status = c
        .arg(what)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("couldn't run {program}: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("{program} couldn't open it")) }
}

/// Put text on the person's clipboard (`pbcopy`; on Linux `wl-copy`, else `xclip`).
fn copy(text: &str) -> Result<(), String> {
    if let Some(r) = to_log(&format!("copy {text}")) {
        return r;
    }
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("/usr/bin/pbcopy", &[])]
    } else {
        &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"])]
    };
    let mut last = String::from("no clipboard program");
    for (program, args) in candidates {
        let child =
            Command::new(program).args(*args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        match child {
            Ok(mut c) => {
                if let Some(mut i) = c.stdin.take() {
                    let _ = i.write_all(text.as_bytes());
                }
                return match c.wait() {
                    Ok(s) if s.success() => Ok(()),
                    _ => Err(format!("{program} failed")),
                };
            }
            Err(e) => last = format!("couldn't run {program}: {e}"),
        }
    }
    Err(last)
}

/// Tests: with `CTX_HAND_LOG` set, what agents hand over is written there instead of reaching
/// the session (so a test run never takes over your clipboard or opens windows).
fn to_log(line: &str) -> Option<Result<(), String>> {
    let path = std::env::var_os("CTX_HAND_LOG").filter(|p| !p.is_empty())?;
    let r = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| writeln!(f, "{line}"))
        .map_err(|e| e.to_string());
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_kinds_that_never_run_are_opened() {
        for ok in ["a.pdf", "B.PNG", "notes.md"] {
            assert!(opens_safely(ok), "{ok}");
        }
        for no in ["a.command", "a.app", "a.sh", "a", "a.pdf.scpt", "a.webloc", "a.desktop", "a.terminal"] {
            assert!(!opens_safely(no), "{no}");
        }
        assert_eq!(handed_name("../../.ssh/x.pdf"), "x.pdf");
        assert_eq!(handed_name("..."), "file");
        assert_eq!(handed_name("a\u{202e}fdp.txt"), "afdp.txt");
    }

    #[test]
    fn a_link_must_be_a_web_or_mail_one() {
        let r = |l: &str| take(&Handed::Link(l.into()), None, "b", Path::new("/nonexistent"));
        for no in ["file:///etc/passwd", "ssh://x", "javascript:1", "https://a\nb", "-a Terminal"] {
            assert!(r(no).is_err(), "{no}");
        }
    }

    #[test]
    fn a_folder_or_a_missing_descriptor_is_refused() {
        let what = Handed::File { name: "x.txt".into() };
        assert!(take(&what, None, "b", Path::new("/nonexistent")).is_err());
        let folder: OwnedFd = File::open("/").unwrap().into();
        assert!(take(&what, Some(folder), "b", Path::new("/nonexistent")).unwrap_err().contains("isn't a file"));
    }
}
