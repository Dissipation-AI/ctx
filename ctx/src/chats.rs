//! ctx-chat-sessions, the program that reads every harness's sessions and keeps them as .chat files,
//! where it's installed (its own repository). ctx works without it: the hooks tell it when there may
//! be something to save, and a subagent's session tab runs its `follow session`.

use crate::hook::shell_quote;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub const PROGRAM: &str = "ctx-chat-sessions";

/// The program: from the PATH, else where it installs itself (a hook's PATH may be a bare one).
fn program() -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|d| d.is_absolute())
        .chain(["/usr/local/bin", "/usr/bin"].map(PathBuf::from))
        .map(|d| d.join(PROGRAM))
        .find(|p| p.is_file())
}

/// Start a save of what's new, and don't wait for it: a harness waits for its hooks. The save
/// itself waits two seconds, because a harness may write a turn's last lines after its hook.
pub fn save_soon() {
    let Some(program) = program() else { return };
    let mut c = Command::new("/bin/sh");
    c.args(["-c", "sleep 2; exec \"$0\" save new sessions"]).arg(program).current_dir("/");
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe. A session of its own outlives the harness and its tab.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let _ = c.spawn();
}

/// What a subagent's session tab runs: its transcript as it grows, or where to get that.
pub fn follow_command(session: &str) -> String {
    match program() {
        Some(p) => format!("{} follow session {}", shell_quote(&p.display().to_string()), shell_quote(session)),
        None => {
            format!("echo 'To see the transcript here, install {PROGRAM}: https://github.com/Dissipation-AI/{PROGRAM}'")
        }
    }
}
