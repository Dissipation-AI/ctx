//! `ctx-fence pam-session`: run by `pam_exec` at the start of a fenced account's session (sshd's,
//! and the helper's own PAM service `ctx-fence`). Makes the account's runtime folder, where ctx
//! keeps its socket, and refuses an account that is locked or removed.

use crate::config::{self, Desired, Kind, State};
use crate::sys::{Fail, Res};

pub fn session() -> Res<i32> {
    use std::os::unix::fs::PermissionsExt;
    if std::env::var("PAM_TYPE").ok().as_deref() != Some("open_session") {
        return Ok(0);
    }
    let user = std::env::var("PAM_USER").map_err(|_| Fail::usage("PAM_USER isn't set"))?;
    if !config::valid_name(&user) || !config::etc().join("agents.d").join(format!("{user}.toml")).exists() {
        return Ok(0);
    }
    let (_, a) = Desired::load_one(&config::etc(), &user).map_err(Fail::config)?;
    if a.state != State::Active || crate::plan::lock_path(&a.name).exists() {
        return Err(Fail::noperm(format!("{user} is locked or removed")));
    }
    if a.kind == Kind::Human {
        return Ok(0);
    }
    let dir = crate::door::runtime_dir(&user);
    let parent = dir.parent().ok_or_else(|| Fail::failed("no parent"))?;
    std::fs::create_dir_all(parent).map_err(|e| Fail::failed(e.to_string()))?;
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755)).ok();
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
            return Err(Fail::failed(format!("{} isn't a folder", dir.display())));
        }
        Ok(_) => {}
        Err(_) => std::fs::create_dir(&dir).map_err(|e| Fail::failed(format!("{}: {e}", dir.display())))?,
    }
    std::os::unix::fs::lchown(&dir, Some(a.uid), Some(a.uid)).map_err(|e| Fail::failed(e.to_string()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| Fail::failed(e.to_string()))?;
    Ok(0)
}
