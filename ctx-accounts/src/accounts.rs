//! What the OS says about an account: whether it's locked, and what runs as it.

#[cfg(not(target_os = "macos"))]
use std::ffi::CString;
#[cfg(target_os = "macos")]
use std::process::Command;

#[cfg(target_os = "macos")]
fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let o = Command::new(program).args(args).output().map_err(|e| format!("couldn't run {program}: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    } else {
        Err(format!("{program} {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim()))
    }
}

/// The marker macOS's directory keeps for a disabled account.
#[cfg(target_os = "macos")]
const DISABLED: &str = ";DisabledUser;";

/// Whether the account is locked (the OS refuses every way into it). `None`: this process can't tell (Linux keeps
/// expiry dates in /etc/shadow, which only root reads; macOS may hide the attribute from others).
pub fn is_locked(name: &str) -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        let out = run("dscl", &[".", "-read", &format!("/Users/{name}"), "AuthenticationAuthority"]);
        match out {
            Ok(text) if text.contains(DISABLED) => Some(true),
            Ok(text) if text.contains("AuthenticationAuthority:") => Some(false),
            // No such attribute (dscl says so on stderr and still exits 0): an account without one
            // isn't disabled. Only root can be sure it is missing: other accounts may not be shown
            // it (GitHub's macOS 15 runner: a disabled agent's attribute read as "No such key" to
            // its admin, as ";DisabledUser;" to root), so they ask the helper.
            // SAFETY: geteuid has no preconditions.
            Ok(_) => (unsafe { libc::geteuid() } == 0).then_some(false),
            Err(_) => None,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let n = CString::new(name).ok()?;
        // SAFETY: getspnam returns static storage or null; read at once.
        let expire = unsafe {
            let sp = libc::getspnam(n.as_ptr());
            if sp.is_null() {
                return None;
            }
            (*sp).sp_expire
        };
        let today = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() / 86_400;
        // -1: never expires. shadow(5): an expiry date is the day the account stops working.
        // 0 is ambiguous there, but pam_unix (what logins and su go through) treats it as
        // expired, so it counts as locked.
        Some(expire >= 0 && (expire as u64) <= today)
    }
}

/// The processes running as `uid`: whose real, effective or saved user id is it (any of them
/// lets the account signal it). Zombies included. Readable by anyone on macOS; on Linux, with
/// `hidepid`, only root sees other accounts' processes.
pub fn processes_of(uid: u32) -> Vec<i32> {
    #[cfg(target_os = "macos")]
    {
        // libproc.h: PROC_ALL_PIDS, PROC_UID_ONLY (effective), PROC_RUID_ONLY (real). The saved
        // id has no filter of its own: every process's BSD info has it.
        fn list(kind: u32, arg: u32) -> Vec<i32> {
            // SAFETY: a null buffer asks for the size needed, in bytes.
            let need = unsafe { libc::proc_listpids(kind, arg, std::ptr::null_mut(), 0) };
            if need <= 0 {
                return Vec::new();
            }
            // Room for processes started since.
            let mut buf = vec![0i32; need as usize / size_of::<i32>() + 256];
            // SAFETY: a buffer of the size given, in bytes.
            let n = unsafe {
                libc::proc_listpids(kind, arg, buf.as_mut_ptr().cast(), (buf.len() * size_of::<i32>()) as libc::c_int)
            };
            buf.truncate(n.max(0) as usize / size_of::<i32>());
            buf.retain(|p| *p > 0);
            buf
        }
        let mut out: Vec<i32> = list(4, uid);
        out.extend(list(5, uid));
        for pid in list(1, 0) {
            // SAFETY: a zeroed struct of the size given.
            let saved = unsafe {
                let mut info: libc::proc_bsdinfo = std::mem::zeroed();
                let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
                (libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) == size)
                    .then_some(info.pbi_svuid)
            };
            if saved == Some(uid) {
                out.push(pid);
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }
    #[cfg(not(target_os = "macos"))]
    {
        // kill(-1, 0) can't answer this on Linux: it succeeds whenever any process exists.
        let mut out = Vec::new();
        for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
            let Ok(status) = std::fs::read_to_string(e.path().join("status")) else { continue };
            let ids = status.lines().find_map(|l| l.strip_prefix("Uid:")).unwrap_or_default();
            // Real, effective, saved, file system.
            if ids.split_whitespace().take(3).any(|id| id.parse() == Ok(uid)) {
                out.push(pid);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_of_an_account() {
        // SAFETY: getuid, getpid.
        let (me, pid) = unsafe { (libc::getuid(), libc::getpid()) };
        assert!(processes_of(me).contains(&pid));
        // An id no account has runs nothing.
        assert!(processes_of(4_000_000_000).is_empty());
    }
}
