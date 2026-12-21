//! PAM, both ways round.
//!
//! - `ctx-fence pam-session` ([`session`]): run by `pam_exec` at the start of a fenced account's
//!   session (sshd's, and the helper's own PAM service `ctx-fence`). Makes the account's runtime
//!   folder, where ctx keeps its socket, and refuses an account that is locked or removed.
//! - [`Session`]: the helper opening a session for an account it starts a tab as, the way sshd
//!   does for a login, so the same modules run (the account's slice, private /tmp, secrets). The
//!   library is loaded when needed (`libpam.so.0`; `libpam.2.dylib` on macOS), so building needs
//!   no PAM headers.

use crate::config::{self, Desired, Kind, State};
use crate::sys::{Fail, Res};
use std::ffi::{CStr, CString, c_char, c_int, c_void};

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
    own_folder(&dir, a.uid, 0o700, true)?;
    // Its door folder, in a folder everyone may make things in: one someone else made first is
    // refused, never taken over (what's inside could be theirs).
    if std::path::Path::new(crate::door::DOORS).is_dir() {
        own_folder(&crate::door::door_dir(a.uid), a.uid, 0o711, false)?;
    }
    Ok(0)
}

/// Make `dir` (if missing) the account's folder with `mode`. `take`: one that is there already
/// becomes the account's (root's own folder tree); otherwise it must be the account's already.
fn own_folder(dir: &std::path::Path, uid: u32, mode: u32, take: bool) -> Res<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
            return Err(Fail::failed(format!("{} isn't a folder", dir.display())));
        }
        Ok(m) if !take && m.uid() != uid => {
            return Err(Fail::failed(format!("{} belongs to someone else (uid {})", dir.display(), m.uid())));
        }
        Ok(_) => {}
        Err(_) => std::fs::create_dir(dir).map_err(|e| Fail::failed(format!("{}: {e}", dir.display())))?,
    }
    std::os::unix::fs::lchown(dir, Some(uid), Some(uid)).map_err(|e| Fail::failed(e.to_string()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).map_err(|e| Fail::failed(e.to_string()))
}

const PAM_SUCCESS: c_int = 0;
const PAM_TTY: c_int = 3;
const PAM_RUSER: c_int = 8;
const PAM_CONV_ERR: c_int = 19;

#[repr(C)]
struct Conv {
    conv: extern "C" fn(c_int, *mut *const c_void, *mut *mut c_void, *mut c_void) -> c_int,
    appdata: *mut c_void,
}

/// No prompts: the helper has checked the caller, and nobody is there to answer.
extern "C" fn no_prompts(_: c_int, _: *mut *const c_void, _: *mut *mut c_void, _: *mut c_void) -> c_int {
    PAM_CONV_ERR
}

static CONV: Conv = Conv { conv: no_prompts, appdata: std::ptr::null_mut() };
// SAFETY: CONV is never written; PAM only reads it.
unsafe impl Sync for Conv {}

type Start = unsafe extern "C" fn(*const c_char, *const c_char, *const Conv, *mut *mut c_void) -> c_int;
type Handle = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type SetItem = unsafe extern "C" fn(*mut c_void, c_int, *const c_void) -> c_int;
type EnvList = unsafe extern "C" fn(*mut c_void) -> *mut *mut c_char;
type Strerror = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;

struct Lib {
    start: Start,
    end: Handle,
    set_item: SetItem,
    acct_mgmt: Handle,
    open_session: Handle,
    close_session: Handle,
    getenvlist: EnvList,
    strerror: Strerror,
}

fn lib() -> Result<Lib, String> {
    #[cfg(target_os = "macos")]
    const NAME: &CStr = c"/usr/lib/libpam.2.dylib";
    #[cfg(not(target_os = "macos"))]
    const NAME: &CStr = c"libpam.so.0";
    // SAFETY: dlopen/dlsym with NUL-terminated names; each symbol is cast to its C signature.
    unsafe {
        let h = libc::dlopen(NAME.as_ptr(), libc::RTLD_NOW);
        if h.is_null() {
            return Err(format!("couldn't load PAM ({})", NAME.to_string_lossy()));
        }
        let sym = |n: &CStr| {
            let p = libc::dlsym(h, n.as_ptr());
            if p.is_null() { Err(format!("PAM has no {}", n.to_string_lossy())) } else { Ok(p) }
        };
        Ok(Lib {
            start: std::mem::transmute::<*mut c_void, Start>(sym(c"pam_start")?),
            end: std::mem::transmute::<*mut c_void, Handle>(sym(c"pam_end")?),
            set_item: std::mem::transmute::<*mut c_void, SetItem>(sym(c"pam_set_item")?),
            acct_mgmt: std::mem::transmute::<*mut c_void, Handle>(sym(c"pam_acct_mgmt")?),
            open_session: std::mem::transmute::<*mut c_void, Handle>(sym(c"pam_open_session")?),
            close_session: std::mem::transmute::<*mut c_void, Handle>(sym(c"pam_close_session")?),
            getenvlist: std::mem::transmute::<*mut c_void, EnvList>(sym(c"pam_getenvlist")?),
            strerror: std::mem::transmute::<*mut c_void, Strerror>(sym(c"pam_strerror")?),
        })
    }
}

/// An open PAM session for an account; closed (and ended) when dropped.
pub struct Session {
    lib: Lib,
    h: *mut c_void,
    open: bool,
}

impl Session {
    /// `pam_start(service, user)`, the terminal and the asker named, the account checked
    /// (`pam_acct_mgmt`: an expired, that is locked, account fails here too), the session opened.
    pub fn open(service: &str, user: &str, tty: Option<&str>, asker: &str) -> Result<Session, String> {
        let lib = lib()?;
        let c = |s: &str| CString::new(s).map_err(|_| "a NUL in a PAM item".to_string());
        let (service, user) = (c(service)?, c(user)?);
        let mut h = std::ptr::null_mut();
        // SAFETY: valid C strings and a static conversation; h receives the handle.
        let r = unsafe { (lib.start)(service.as_ptr(), user.as_ptr(), &CONV, &mut h) };
        if r != PAM_SUCCESS || h.is_null() {
            return Err(format!("pam_start failed ({r})"));
        }
        let mut s = Session { lib, h, open: false };
        if let Some(t) = tty {
            let t = c(t)?;
            // SAFETY: PAM copies the string.
            s.check(unsafe { (s.lib.set_item)(s.h, PAM_TTY, t.as_ptr().cast()) }, "pam_set_item(PAM_TTY)")?;
        }
        let asker = c(asker)?;
        // SAFETY: as above.
        s.check(unsafe { (s.lib.set_item)(s.h, PAM_RUSER, asker.as_ptr().cast()) }, "pam_set_item(PAM_RUSER)")?;
        // SAFETY: a live handle.
        s.check(unsafe { (s.lib.acct_mgmt)(s.h, 0) }, "the account check")?;
        // SAFETY: a live handle.
        s.check(unsafe { (s.lib.open_session)(s.h, 0) }, "opening the session")?;
        s.open = true;
        Ok(s)
    }

    fn check(&self, r: c_int, what: &str) -> Result<(), String> {
        if r == PAM_SUCCESS {
            return Ok(());
        }
        // SAFETY: pam_strerror returns a static string.
        let why = unsafe { CStr::from_ptr((self.lib.strerror)(self.h, r)) }.to_string_lossy().into_owned();
        Err(format!("{what} failed: {why}"))
    }

    /// What the session's modules put in the environment (`name=value`).
    pub fn env(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        // SAFETY: pam_getenvlist returns a malloc'd, NULL-terminated array of malloc'd strings,
        // each freed here after copying.
        unsafe {
            let list = (self.lib.getenvlist)(self.h);
            if list.is_null() {
                return out;
            }
            let mut p = list;
            while !(*p).is_null() {
                let kv = CStr::from_ptr(*p).to_string_lossy().into_owned();
                if let Some((k, v)) = kv.split_once('=') {
                    out.push((k.to_string(), v.to_string()));
                }
                libc::free((*p).cast());
                p = p.add(1);
            }
            libc::free(list.cast());
        }
        out
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: the handle is live until pam_end.
        unsafe {
            if self.open {
                (self.lib.close_session)(self.h, 0);
            }
            (self.lib.end)(self.h, PAM_SUCCESS);
        }
    }
}
