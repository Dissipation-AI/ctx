//! Access lists: who besides a file's owner may read or write it.
//!
//! ctx expresses every grant as one of four states for an account or a group on a file or folder
//! and everything inside it ([`Access`]). Folders also pass the entry on to what's made inside
//! them later. macOS uses its extended access lists through the system's `acl_*` calls (the
//! same entries `chmod +a` makes and Finder shows); Linux uses POSIX access lists, the same
//! entries `setfacl` makes, written directly as the `system.posix_acl_*` attributes.
//!
//! Only a file's owner (or root) may change its access list. [`apply`] changes what it can and
//! returns the paths it couldn't, so the caller can ask the helper about those.
//!
//! **Never through a link, never by path twice.** Every change goes through a [`Node`]: a file
//! or folder opened once without following links, whose descriptor every later step uses. A
//! folder's contents are opened relative to the folder's own descriptor, one name at a time,
//! never following a link. So someone who can write inside a folder being changed can't swap a
//! file for a link between the check and the change: the change lands on what was checked, or
//! nowhere.
//!
//! **As the file's owner.** Run as root (the helper), each change is made with the file owner's
//! file-system identity (Linux: `setfsuid`; macOS: `pthread_setugid_np`), which drops root's
//! power over other people's files for that one call. The OS then allows the change only
//! because that account owns the file, as if it had made the change itself: even a file that
//! somehow got past every check can only be one its own owner could already change.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

/// Who an entry is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Who {
    User(u32),
    Group(u32),
}

/// What an account or group may do with a file or folder and what's inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Access {
    /// Read files, list folders and pass through them.
    Read,
    /// Read, and also write, make and delete inside.
    Write,
    /// Read, and never write even where the file's own mode would allow it.
    ReadOnly,
    /// Nothing, even where the file's own mode would allow it (a hole inside a shared folder).
    Nothing,
}

/// What [`apply`] did.
#[derive(Debug, Default)]
pub struct Applied {
    /// Files and folders whose access list now says what was asked.
    pub changed: usize,
    /// Ones it couldn't change because someone else owns them.
    pub not_owned: Vec<PathBuf>,
}

// ---------------------------------------------------------------------------------------------
// Nodes: files and folders opened once, without following links
// ---------------------------------------------------------------------------------------------

/// A file or folder, opened without following any link, and what it was when opened. Every
/// change to it goes through this descriptor, so it can't be redirected after the check.
pub struct Node {
    path: PathBuf,
    fd: OwnedFd,
    st: libc::stat,
}

/// One thing inside a folder, as [`Node::each_child`] and [`Node::walk`] find it.
pub enum Entry {
    /// A file or folder.
    Node(Node),
    /// A link (never followed), a device, pipe or socket, or something that went away or
    /// couldn't be opened: left alone.
    Skipped(PathBuf),
}

#[allow(clippy::unnecessary_cast)] // mode_t is u16 on macOS, u32 on Linux.
fn mode_type(st: &libc::stat) -> u32 {
    (st.st_mode as u32) & (libc::S_IFMT as u32)
}

#[allow(clippy::unnecessary_cast)] // mode_t is u16 on macOS, u32 on Linux.
fn is_dir_st(st: &libc::stat) -> bool {
    mode_type(st) == libc::S_IFDIR as u32
}

#[allow(clippy::unnecessary_cast)] // mode_t is u16 on macOS, u32 on Linux.
fn is_file_st(st: &libc::stat) -> bool {
    mode_type(st) == libc::S_IFREG as u32
}

fn fstat(fd: RawFd) -> io::Result<libc::stat> {
    // SAFETY: a zeroed stat buffer filled by fstat.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }
}

fn cstr(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into())
}

impl Node {
    /// Open `path`, which must be absolute and have no link anywhere in it (a link is refused
    /// with `ELOOP`, not followed). Only files and folders.
    pub fn open(path: &Path) -> io::Result<Node> {
        if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} isn't a plain absolute path", path.display()),
            ));
        }
        let fd = imp::open_strict(path).map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                io::Error::new(
                    e.kind(),
                    format!("{} has a link in its path, and ctx doesn't follow links", path.display()),
                )
            } else {
                e
            }
        })?;
        let st = fstat(fd.as_raw_fd())?;
        if !is_dir_st(&st) && !is_file_st(&st) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} isn't a file or folder", path.display()),
            ));
        }
        Ok(Node { path: path.to_path_buf(), fd, st })
    }

    /// [`Node::open`] after resolving `path` as the caller sees it now (links in it followed,
    /// relative to the current folder). For paths the caller names itself.
    pub fn resolve(path: &Path) -> io::Result<Node> {
        Node::open(&std::fs::canonicalize(path)?)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn uid(&self) -> u32 {
        self.st.st_uid
    }
    pub fn gid(&self) -> u32 {
        self.st.st_gid
    }
    /// Hard links to it (a file with more than one is also somewhere else).
    pub fn nlink(&self) -> u64 {
        self.st.st_nlink as u64
    }
    pub fn is_dir(&self) -> bool {
        is_dir_st(&self.st)
    }

    /// `name` inside this folder, opened relative to its descriptor without following a link.
    fn child(&self, name: &CStr) -> Entry {
        let path = self.path.join(OsStr::from_bytes(name.to_bytes()));
        match imp::open_child(self.fd.as_raw_fd(), name) {
            Ok(Some(fd)) => match fstat(fd.as_raw_fd()) {
                Ok(st) if is_dir_st(&st) || is_file_st(&st) => Entry::Node(Node { path, fd, st }),
                _ => Entry::Skipped(path),
            },
            _ => Entry::Skipped(path),
        }
    }

    /// The names in this folder (without `.` and `..`). Unreadable: none.
    fn names(&self) -> Vec<CString> {
        if !self.is_dir() {
            return Vec::new();
        }
        let mut out = Vec::new();
        // SAFETY: a new descriptor for reading the folder, handed to fdopendir, which owns it
        // until closedir; readdir's entries are copied out at once.
        unsafe {
            let d =
                libc::openat(self.fd.as_raw_fd(), c".".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
            if d < 0 {
                return out;
            }
            let dir = libc::fdopendir(d);
            if dir.is_null() {
                libc::close(d);
                return out;
            }
            loop {
                let e = libc::readdir(dir);
                if e.is_null() {
                    break;
                }
                let name = CStr::from_ptr((*e).d_name.as_ptr());
                if name != c"." && name != c".." {
                    out.push(name.to_owned());
                }
            }
            libc::closedir(dir);
        }
        out
    }

    /// Each thing directly inside this folder, one at a time.
    pub fn each_child(&self, f: &mut dyn FnMut(Entry)) {
        for name in self.names() {
            f(self.child(&name));
        }
    }

    /// Everything inside this folder (not the folder itself), depth first: `f` sees each entry,
    /// then the walk goes into it if it's a folder. Links are reported, never followed.
    pub fn walk(&self, f: &mut dyn FnMut(&Entry)) {
        for name in self.names() {
            let e = self.child(&name);
            f(&e);
            if let Entry::Node(n) = &e
                && n.is_dir()
            {
                n.walk(f);
            }
        }
    }

    /// Set `who`'s access on this file or folder alone (not what's inside). `None` removes
    /// `who`'s entries. `inside` marks the entry as passed on from a parent, as the OS marks
    /// entries a new file takes from its folder.
    pub fn set(&self, who: Who, access: Option<Access>, inside: bool) -> io::Result<()> {
        as_owner(&self.st, || imp::set(self.fd.as_raw_fd(), &self.st, who, access, inside))
    }

    /// Let `who` pass through this folder (search, no listing), without passing it on to what's
    /// inside. A grant it has here already is kept.
    pub fn allow_passing(&self, who: Who) -> io::Result<()> {
        as_owner(&self.st, || imp::allow_passing(self.fd.as_raw_fd(), &self.st, who))
    }

    /// Search on this folder for `who`, and "nothing" passed on to what's made in it later. A
    /// grant `who` has on it is kept as it is.
    pub fn pass_here(&self, who: Who) -> io::Result<()> {
        as_owner(&self.st, || imp::pass_here(self.fd.as_raw_fd(), &self.st, who))
    }

    /// `who`'s access as the access list states it (`None`: no entry for `who`).
    pub fn access_of(&self, who: Who) -> io::Result<Option<Access>> {
        imp::access_of(self.fd.as_raw_fd(), who)
    }

    /// Everyone the access list names, with their access (entries that only let them pass
    /// through a folder are left out).
    pub fn entries(&self) -> io::Result<Vec<(Who, Access)>> {
        imp::entries(self.fd.as_raw_fd())
    }

    /// Everyone the access list names (any entry, including ones passed on to new files).
    pub fn named(&self) -> io::Result<Vec<Who>> {
        imp::named_on(self.fd.as_raw_fd())
    }

    /// Give it to `uid`:`gid` (root only). The file itself, never what a link points to.
    pub fn chown(&self, uid: u32, gid: u32) -> io::Result<()> {
        imp::chown(self.fd.as_raw_fd(), uid, gid)
    }
}

/// Run `f` with `st`'s owner's file-system identity when running as root, so the OS checks
/// the change as that owner's own; unchanged otherwise (an account changing its own files).
fn as_owner<T>(st: &libc::stat, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    // SAFETY: geteuid.
    if unsafe { libc::geteuid() } != 0 || st.st_uid == 0 {
        return f();
    }
    imp::become_owner(st.st_uid, st.st_gid)?;
    let r = f();
    // Back to root before anything else happens; if that fails the process is left with less
    // power, never more, but nothing after it would work as expected: stop here.
    if let Err(e) = imp::back_to_root() {
        eprintln!("ctx: couldn't return to root's identity after changing an access list: {e}");
        std::process::abort();
    }
    r
}

// ---------------------------------------------------------------------------------------------
// By path: what the rest of ctx uses
// ---------------------------------------------------------------------------------------------

/// Set `who`'s access to `path` and, for a folder, everything inside it (links aren't
/// followed). `None` removes `who`'s entries instead. Errors stop only for `path` itself.
pub fn apply(path: &Path, who: Who, access: Option<Access>) -> io::Result<Applied> {
    apply_counting(path, who, access, &mut |_| {})
}

/// [`apply`], calling `seen` with the number of files and folders done so far after each one
/// (a large tree takes minutes).
pub fn apply_counting(
    path: &Path,
    who: Who,
    access: Option<Access>,
    seen: &mut dyn FnMut(usize),
) -> io::Result<Applied> {
    apply_node(&Node::resolve(path)?, who, access, seen)
}

/// [`apply_counting`] on a node already open.
pub fn apply_node(top: &Node, who: Who, access: Option<Access>, seen: &mut dyn FnMut(usize)) -> io::Result<Applied> {
    let mut done = Applied::default();
    top.set(who, access, false)?;
    done.changed += 1;
    let mut n = 1;
    top.walk(&mut |e| {
        // A link has no access of its own: what it points to decides. Devices and pipes are
        // left as they are.
        let Entry::Node(node) = e else { return };
        match node.set(who, access, true) {
            Ok(()) => done.changed += 1,
            Err(_) => done.not_owned.push(node.path().to_path_buf()),
        }
        n += 1;
        seen(n);
    });
    Ok(done)
}

/// Set `who`'s access on `path` alone (not what's inside). `inside` marks the entry as passed on
/// from a parent, as the OS marks entries a new file takes from its folder.
pub fn apply_one(path: &Path, who: Who, access: Option<Access>, inside: bool) -> io::Result<()> {
    Node::resolve(path)?.set(who, access, inside)
}

/// Let `who` pass through `folder` (search, no listing), without passing it on to what's inside.
pub fn allow_passing(folder: &Path, who: Who) -> io::Result<()> {
    Node::resolve(folder)?.allow_passing(who)
}

/// Let `who` pass through `folder` to its entry `toward` and to nothing else in it.
///
/// A folder `who` may pass through lets it reach, by name, anything inside that other accounts
/// may read (most files are made readable to everyone), so passing alone would open far more
/// than what was shared. Here `who` gets: search on `folder` (unless it has a grant there
/// already); an explicit "nothing" on each other entry of `folder` that's the caller's and whose
/// access list names neither `who` nor anyone `spare` picks (other agents' grants are left as
/// they are); and the same "nothing" on entries made in `folder` later.
pub fn pass_only(folder: &Path, toward: &OsStr, who: Who, spare: &dyn Fn(Who) -> bool) -> io::Result<()> {
    pass_only_node(&Node::resolve(folder)?, toward, who, spare)
}

/// [`pass_only`] on a folder already open.
pub fn pass_only_node(folder: &Node, toward: &OsStr, who: Who, spare: &dyn Fn(Who) -> bool) -> io::Result<()> {
    folder.pass_here(who)?;
    // SAFETY: getuid.
    let mine = unsafe { libc::getuid() };
    let mut first_err = None;
    folder.each_child(&mut |e| {
        let Entry::Node(n) = e else { return };
        if n.path().file_name() == Some(toward) || n.uid() != mine {
            return;
        }
        let named = n.named().unwrap_or_default();
        if named.iter().any(|w| *w == who || spare(*w)) {
            return;
        }
        if let Err(e) = n.set(who, Some(Access::Nothing), false) {
            first_err.get_or_insert(e);
        }
    });
    first_err.map_or(Ok(()), Err)
}

/// `who`'s access to `path` as its access list states it (`None`: no entry for `who`).
pub fn access_of(path: &Path, who: Who) -> io::Result<Option<Access>> {
    Node::resolve(path)?.access_of(who)
}

/// Everyone `path`'s access list names, with their access (entries that only let them pass
/// through a folder are left out).
pub fn entries(path: &Path) -> io::Result<Vec<(Who, Access)>> {
    Node::resolve(path)?.entries()
}

// ---------------------------------------------------------------------------------------------
// macOS
// ---------------------------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod imp {
    use super::{Access, Who};
    use std::ffi::CStr;
    use std::io;
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};
    use std::path::Path;

    type AclT = *mut libc::c_void;
    type EntryT = *mut libc::c_void;
    type PermsetT = *mut libc::c_void;
    type FlagsetT = *mut libc::c_void;

    const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
    const ACL_EXTENDED_ALLOW: libc::c_int = 1;
    const ACL_EXTENDED_DENY: libc::c_int = 2;
    const ACL_FIRST_ENTRY: libc::c_int = 0;
    const ACL_NEXT_ENTRY: libc::c_int = -1;

    // Permissions (a folder's list/add_file/search/add_subdirectory are the same bits as a file's
    // read/write/execute/append).
    const READ_DATA: u32 = 1 << 1;
    const WRITE_DATA: u32 = 1 << 2;
    const EXECUTE: u32 = 1 << 3;
    const DELETE: u32 = 1 << 4;
    const APPEND_DATA: u32 = 1 << 5;
    const DELETE_CHILD: u32 = 1 << 6;
    const READ_ATTRIBUTES: u32 = 1 << 7;
    const WRITE_ATTRIBUTES: u32 = 1 << 8;
    const READ_EXTATTRIBUTES: u32 = 1 << 9;
    const WRITE_EXTATTRIBUTES: u32 = 1 << 10;
    const READ_SECURITY: u32 = 1 << 11;
    const ALL_PERMS: [u32; 11] = [
        READ_DATA,
        WRITE_DATA,
        EXECUTE,
        DELETE,
        APPEND_DATA,
        DELETE_CHILD,
        READ_ATTRIBUTES,
        WRITE_ATTRIBUTES,
        READ_EXTATTRIBUTES,
        WRITE_EXTATTRIBUTES,
        READ_SECURITY,
    ];
    const READ: u32 = READ_DATA | EXECUTE | READ_ATTRIBUTES | READ_EXTATTRIBUTES | READ_SECURITY;
    const WRITE: u32 = WRITE_DATA | APPEND_DATA | DELETE | DELETE_CHILD | WRITE_ATTRIBUTES | WRITE_EXTATTRIBUTES;

    const ENTRY_INHERITED: libc::c_int = 1 << 4;
    const ENTRY_FILE_INHERIT: libc::c_int = 1 << 5;
    const ENTRY_DIRECTORY_INHERIT: libc::c_int = 1 << 6;
    const ENTRY_ONLY_INHERIT: libc::c_int = 1 << 8;

    const ID_TYPE_UID: libc::c_int = 0;
    const ID_TYPE_GID: libc::c_int = 1;

    /// `KAUTH_UID_NONE` / `KAUTH_GID_NONE` (sys/kauth.h): a thread's own identity off again.
    const KAUTH_UID_NONE: libc::uid_t = !0 - 100;
    const KAUTH_GID_NONE: libc::gid_t = !0 - 100;

    unsafe extern "C" {
        fn acl_get_fd_np(fd: libc::c_int, ty: libc::c_int) -> AclT;
        fn acl_set_fd_np(fd: libc::c_int, acl: AclT, ty: libc::c_int) -> libc::c_int;
        fn acl_init(count: libc::c_int) -> AclT;
        fn acl_free(p: *mut libc::c_void) -> libc::c_int;
        fn acl_get_entry(acl: AclT, id: libc::c_int, entry: *mut EntryT) -> libc::c_int;
        fn acl_create_entry_np(acl: *mut AclT, entry: *mut EntryT, index: libc::c_int) -> libc::c_int;
        fn acl_delete_entry(acl: AclT, entry: EntryT) -> libc::c_int;
        fn acl_get_tag_type(entry: EntryT, tag: *mut libc::c_int) -> libc::c_int;
        fn acl_set_tag_type(entry: EntryT, tag: libc::c_int) -> libc::c_int;
        fn acl_get_qualifier(entry: EntryT) -> *mut libc::c_void;
        fn acl_set_qualifier(entry: EntryT, q: *const libc::c_void) -> libc::c_int;
        fn acl_get_permset(entry: EntryT, p: *mut PermsetT) -> libc::c_int;
        fn acl_set_permset(entry: EntryT, p: PermsetT) -> libc::c_int;
        fn acl_clear_perms(p: PermsetT) -> libc::c_int;
        fn acl_add_perm(p: PermsetT, perm: u32) -> libc::c_int;
        fn acl_get_perm_np(p: PermsetT, perm: u32) -> libc::c_int;
        fn acl_get_flagset_np(obj: *mut libc::c_void, f: *mut FlagsetT) -> libc::c_int;
        fn acl_set_flagset_np(obj: *mut libc::c_void, f: FlagsetT) -> libc::c_int;
        fn acl_clear_flags_np(f: FlagsetT) -> libc::c_int;
        fn acl_add_flag_np(f: FlagsetT, flag: libc::c_int) -> libc::c_int;
        fn acl_get_flag_np(f: FlagsetT, flag: libc::c_int) -> libc::c_int;
        fn mbr_uid_to_uuid(uid: libc::uid_t, uu: *mut u8) -> libc::c_int;
        fn mbr_gid_to_uuid(gid: libc::gid_t, uu: *mut u8) -> libc::c_int;
        fn mbr_uuid_to_id(uu: *const u8, id: *mut libc::id_t, ty: *mut libc::c_int) -> libc::c_int;
        fn pthread_setugid_np(uid: libc::uid_t, gid: libc::gid_t) -> libc::c_int;
    }

    /// Descriptors for event notification only: no read access needed, no side effects on
    /// devices, enough for `fstat`, `openat` and the `acl_*_fd_np` calls.
    const OPEN_FLAGS: libc::c_int = libc::O_EVTONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

    pub fn open_strict(path: &Path) -> io::Result<OwnedFd> {
        let p = super::cstr(path.as_os_str())?;
        // SAFETY: a valid path; O_NOFOLLOW_ANY refuses a link anywhere in it.
        let fd = unsafe { libc::open(p.as_ptr(), (OPEN_FLAGS & !libc::O_NOFOLLOW) | libc::O_NOFOLLOW_ANY) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor we just opened.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// `name` in the folder `dir`: `None` for a link or anything but a file or folder (never
    /// opened: opening a device can have effects of its own).
    pub fn open_child(dir: RawFd, name: &CStr) -> io::Result<Option<OwnedFd>> {
        // SAFETY: a zeroed stat buffer; a name relative to a live folder descriptor.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) != 0 {
                return Err(io::Error::last_os_error());
            }
            if !super::is_dir_st(&st) && !super::is_file_st(&st) {
                return Ok(None);
            }
            // If it became a link since, O_NOFOLLOW refuses it; if it became something else,
            // the caller's fstat of this descriptor sees that.
            let fd = libc::openat(dir, name.as_ptr(), OPEN_FLAGS);
            if fd < 0 {
                let e = io::Error::last_os_error();
                return if e.raw_os_error() == Some(libc::ELOOP) { Ok(None) } else { Err(e) };
            }
            Ok(Some(OwnedFd::from_raw_fd(fd)))
        }
    }

    pub fn chown(fd: RawFd, uid: u32, gid: u32) -> io::Result<()> {
        // SAFETY: a live descriptor.
        if unsafe { libc::fchown(fd, uid, gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn become_owner(uid: u32, gid: u32) -> io::Result<()> {
        // SAFETY: sets this thread's own identity; the process keeps root's.
        if unsafe { pthread_setugid_np(uid, gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn back_to_root() -> io::Result<()> {
        // SAFETY: as above.
        if unsafe { pthread_setugid_np(KAUTH_UID_NONE, KAUTH_GID_NONE) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: geteuid now reports the thread's identity again.
        if unsafe { libc::geteuid() } != 0 {
            return Err(io::Error::other("still not root"));
        }
        Ok(())
    }

    fn uuid_of(who: Who) -> io::Result<[u8; 16]> {
        let mut u = [0u8; 16];
        // SAFETY: a 16-byte buffer for the uuid.
        let r = unsafe {
            match who {
                Who::User(uid) => mbr_uid_to_uuid(uid, u.as_mut_ptr()),
                Who::Group(gid) => mbr_gid_to_uuid(gid, u.as_mut_ptr()),
            }
        };
        if r != 0 { Err(io::Error::from_raw_os_error(r)) } else { Ok(u) }
    }

    fn who_of(entry: EntryT) -> Option<Who> {
        // SAFETY: the qualifier is a guid_t owned by us until acl_free.
        unsafe {
            let q = acl_get_qualifier(entry);
            if q.is_null() {
                return None;
            }
            let mut id: libc::id_t = 0;
            let mut ty: libc::c_int = -1;
            let r = mbr_uuid_to_id(q as *const u8, &mut id, &mut ty);
            acl_free(q);
            match (r, ty) {
                (0, ID_TYPE_UID) => Some(Who::User(id)),
                (0, ID_TYPE_GID) => Some(Who::Group(id)),
                _ => None,
            }
        }
    }

    /// An access list, freed when dropped.
    struct Acl(AclT);

    impl Drop for Acl {
        fn drop(&mut self) {
            // SAFETY: an acl we got or made, freed once.
            unsafe { acl_free(self.0) };
        }
    }

    /// The file's extended access list, or a new empty one.
    fn get(fd: RawFd) -> io::Result<Acl> {
        // SAFETY: a live descriptor; null means none (ENOENT) or an error.
        let acl = unsafe { acl_get_fd_np(fd, ACL_TYPE_EXTENDED) };
        if !acl.is_null() {
            return Ok(Acl(acl));
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ENOENT) {
            return Err(e);
        }
        // SAFETY: plain allocation.
        let acl = unsafe { acl_init(1) };
        if acl.is_null() { Err(io::Error::last_os_error()) } else { Ok(Acl(acl)) }
    }

    fn write(fd: RawFd, acl: &Acl) -> io::Result<()> {
        // SAFETY: a live descriptor and acl.
        if unsafe { acl_set_fd_np(fd, acl.0, ACL_TYPE_EXTENDED) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Remove every entry for `who`.
    fn strip(acl: &Acl, who: Who) {
        // SAFETY: walking a live acl; deleting restarts the walk.
        unsafe {
            loop {
                let mut entry: EntryT = std::ptr::null_mut();
                let mut id = ACL_FIRST_ENTRY;
                let mut found = None;
                while acl_get_entry(acl.0, id, &mut entry) == 0 {
                    id = ACL_NEXT_ENTRY;
                    if who_of(entry) == Some(who) {
                        found = Some(entry);
                        break;
                    }
                }
                match found {
                    Some(e) => {
                        acl_delete_entry(acl.0, e);
                    }
                    None => break,
                }
            }
        }
    }

    /// Add an entry at the front (explicit entries come before inherited ones).
    fn add(acl: &mut Acl, who: Who, allow: bool, perms: u32, dir: bool, inherited: bool) -> io::Result<()> {
        let uuid = uuid_of(who)?;
        // SAFETY: creating and filling an entry of a live acl.
        unsafe {
            let mut e: EntryT = std::ptr::null_mut();
            if acl_create_entry_np(&mut acl.0, &mut e, ACL_FIRST_ENTRY) != 0 {
                return Err(io::Error::last_os_error());
            }
            acl_set_tag_type(e, if allow { ACL_EXTENDED_ALLOW } else { ACL_EXTENDED_DENY });
            acl_set_qualifier(e, uuid.as_ptr().cast());
            let mut ps: PermsetT = std::ptr::null_mut();
            acl_get_permset(e, &mut ps);
            acl_clear_perms(ps);
            for bit in ALL_PERMS {
                if perms & bit != 0 {
                    acl_add_perm(ps, bit);
                }
            }
            acl_set_permset(e, ps);
            let mut fs: FlagsetT = std::ptr::null_mut();
            acl_get_flagset_np(e, &mut fs);
            acl_clear_flags_np(fs);
            if dir {
                acl_add_flag_np(fs, ENTRY_FILE_INHERIT);
                acl_add_flag_np(fs, ENTRY_DIRECTORY_INHERIT);
            }
            if inherited {
                acl_add_flag_np(fs, ENTRY_INHERITED);
            }
            acl_set_flagset_np(e, fs);
        }
        Ok(())
    }

    pub fn set(fd: RawFd, st: &libc::stat, who: Who, access: Option<Access>, inherited: bool) -> io::Result<()> {
        let dir = super::is_dir_st(st);
        let mut acl = get(fd)?;
        strip(&acl, who);
        match access {
            None => {}
            Some(Access::Read) => add(&mut acl, who, true, READ, dir, inherited)?,
            Some(Access::Write) => add(&mut acl, who, true, READ | WRITE, dir, inherited)?,
            Some(Access::ReadOnly) => {
                add(&mut acl, who, true, READ, dir, inherited)?;
                // Deny comes first.
                add(&mut acl, who, false, WRITE, dir, inherited)?;
            }
            Some(Access::Nothing) => add(&mut acl, who, false, READ | WRITE, dir, inherited)?,
        }
        write(fd, &acl)
    }

    pub fn allow_passing(fd: RawFd, _st: &libc::stat, who: Who) -> io::Result<()> {
        let mut acl = get(fd)?;
        // Keep any stronger entry for `who`; add search only when there's none.
        if entries_for(&acl, who).is_empty() {
            add(&mut acl, who, true, EXECUTE, false, false)?;
            write(fd, &acl)?;
        }
        Ok(())
    }

    /// Search on the folder for `who`, and "nothing" passed on to what's made in it later (an
    /// entry that applies only to new entries, not the folder). A grant `who` has on the folder
    /// is kept as it is.
    pub fn pass_here(fd: RawFd, _st: &libc::stat, who: Who) -> io::Result<()> {
        let mut acl = get(fd)?;
        if classify(&entries_for(&acl, who)).is_some() {
            return Ok(());
        }
        strip(&acl, who);
        add(&mut acl, who, true, EXECUTE, false, false)?;
        add(&mut acl, who, false, READ | WRITE, true, false)?;
        // The deny is for what's made inside only.
        // SAFETY: the entry just added is first; setting a flag on it.
        unsafe {
            let mut e: EntryT = std::ptr::null_mut();
            if acl_get_entry(acl.0, ACL_FIRST_ENTRY, &mut e) == 0 {
                let mut fs: FlagsetT = std::ptr::null_mut();
                acl_get_flagset_np(e, &mut fs);
                acl_add_flag_np(fs, ENTRY_ONLY_INHERIT);
                acl_set_flagset_np(e, fs);
            }
        }
        write(fd, &acl)
    }

    pub fn named_on(fd: RawFd) -> io::Result<Vec<Who>> {
        Ok(named(&get(fd)?))
    }

    /// `(allow, perms)` of each entry for `who` that applies to the file itself (entries only
    /// passed on to new entries of a folder are left out).
    fn entries_for(acl: &Acl, who: Who) -> Vec<(bool, u32)> {
        let mut out = Vec::new();
        // SAFETY: walking a live acl.
        unsafe {
            let mut entry: EntryT = std::ptr::null_mut();
            let mut id = ACL_FIRST_ENTRY;
            while acl_get_entry(acl.0, id, &mut entry) == 0 {
                id = ACL_NEXT_ENTRY;
                if who_of(entry) != Some(who) {
                    continue;
                }
                let mut fs: FlagsetT = std::ptr::null_mut();
                acl_get_flagset_np(entry, &mut fs);
                if acl_get_flag_np(fs, ENTRY_ONLY_INHERIT) == 1 {
                    continue;
                }
                let mut tag = 0;
                acl_get_tag_type(entry, &mut tag);
                let mut ps: PermsetT = std::ptr::null_mut();
                acl_get_permset(entry, &mut ps);
                let perms = ALL_PERMS.iter().filter(|b| acl_get_perm_np(ps, **b) == 1).fold(0, |a, b| a | b);
                out.push((tag == ACL_EXTENDED_ALLOW, perms));
            }
        }
        out
    }

    /// Everyone named, in order of first appearance.
    fn named(acl: &Acl) -> Vec<Who> {
        let mut out = Vec::new();
        // SAFETY: walking a live acl.
        unsafe {
            let mut entry: EntryT = std::ptr::null_mut();
            let mut id = ACL_FIRST_ENTRY;
            while acl_get_entry(acl.0, id, &mut entry) == 0 {
                id = ACL_NEXT_ENTRY;
                if let Some(w) = who_of(entry)
                    && !out.contains(&w)
                {
                    out.push(w);
                }
            }
        }
        out
    }

    pub fn entries(fd: RawFd) -> io::Result<Vec<(Who, Access)>> {
        let acl = get(fd)?;
        Ok(named(&acl).into_iter().filter_map(|w| classify(&entries_for(&acl, w)).map(|a| (w, a))).collect())
    }

    pub fn access_of(fd: RawFd, who: Who) -> io::Result<Option<Access>> {
        Ok(classify(&entries_for(&get(fd)?, who)))
    }

    fn classify(es: &[(bool, u32)]) -> Option<Access> {
        let allowed = es.iter().filter(|(a, _)| *a).fold(0, |a, (_, p)| a | p);
        let denied = es.iter().filter(|(a, _)| !*a).fold(0, |a, (_, p)| a | p);
        if es.is_empty() {
            None
        } else if denied & READ_DATA != 0 {
            Some(Access::Nothing)
        } else if allowed & WRITE_DATA != 0 && denied & WRITE_DATA == 0 {
            Some(Access::Write)
        } else if denied & WRITE_DATA != 0 {
            Some(Access::ReadOnly)
        } else if allowed & READ_DATA != 0 {
            Some(Access::Read)
        } else {
            // Only search on a folder (a parent of something shared): not a grant of its own.
            None
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Linux
// ---------------------------------------------------------------------------------------------

#[cfg(not(target_os = "macos"))]
mod imp {
    //! Linux: POSIX access lists, read and written as the `system.posix_acl_access` and
    //! `system.posix_acl_default` attributes (the format the kernel documents in
    //! `include/uapi/linux/posix_acl_xattr.h`, the same one `setfacl` writes), through
    //! `/proc/self/fd/<n>` of an `O_PATH` descriptor so the call reaches exactly the file opened.
    //! Like `setfacl`, a change recalculates the mask, and a folder's first passed-on entry
    //! starts its default list from the folder's own owner, group and other entries.
    use super::{Access, Who};
    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};
    use std::path::{Component, Path};

    const ACCESS: &CStr = c"system.posix_acl_access";
    const DEFAULT: &CStr = c"system.posix_acl_default";
    const VERSION: u32 = 2;
    const USER_OBJ: u16 = 0x01;
    const USER: u16 = 0x02;
    const GROUP_OBJ: u16 = 0x04;
    const GROUP: u16 = 0x08;
    const MASK: u16 = 0x10;
    const OTHER: u16 = 0x20;
    const NO_ID: u32 = u32::MAX;
    const R: u16 = 4;
    const W: u16 = 2;
    const X: u16 = 1;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Ent {
        tag: u16,
        perm: u16,
        id: u32,
    }

    pub fn open_strict(path: &Path) -> io::Result<OwnedFd> {
        // From the root folder down, one name at a time, never following a link.
        // SAFETY: opening "/" as a path-only descriptor.
        let mut cur = unsafe { libc::open(c"/".as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if cur < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor we just opened.
        let mut cur_fd = unsafe { OwnedFd::from_raw_fd(cur) };
        for c in path.components() {
            let Component::Normal(name) = c else { continue };
            let name = super::cstr(name)?;
            // SAFETY: a name relative to a live descriptor.
            let next = unsafe { libc::openat(cur, name.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
            if next < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a descriptor we just opened.
            let next_fd = unsafe { OwnedFd::from_raw_fd(next) };
            let st = super::fstat(next)?;
            if super::mode_type(&st) == libc::S_IFLNK {
                return Err(io::Error::from_raw_os_error(libc::ELOOP));
            }
            cur = next;
            cur_fd = next_fd;
        }
        Ok(cur_fd)
    }

    pub fn open_child(dir: RawFd, name: &CStr) -> io::Result<Option<OwnedFd>> {
        // SAFETY: a name relative to a live folder descriptor. O_PATH opens without effects on
        // devices or pipes; with O_NOFOLLOW a link is opened as the link itself (and the
        // caller's fstat sees it is one).
        let fd = unsafe { libc::openat(dir, name.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor we just opened.
        Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub fn chown(fd: RawFd, uid: u32, gid: u32) -> io::Result<()> {
        // SAFETY: the empty path with AT_EMPTY_PATH means the descriptor's own file.
        if unsafe { libc::fchownat(fd, c"".as_ptr(), uid, gid, libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Change only the identity file-system checks use. Leaving root's (uid 0) drops root's
    /// file capabilities (CAP_FOWNER, CAP_DAC_OVERRIDE…) until it returns (capabilities(7)).
    pub fn become_owner(uid: u32, _gid: u32) -> io::Result<()> {
        // SAFETY: setfsuid; -1 is never valid, so it only reports the current value.
        unsafe {
            libc::setfsuid(uid);
            if libc::setfsuid(u32::MAX) as u32 != uid {
                return Err(io::Error::other(format!("couldn't act as uid {uid}")));
            }
        }
        Ok(())
    }

    pub fn back_to_root() -> io::Result<()> {
        // SAFETY: as above.
        unsafe {
            libc::setfsuid(0);
            if libc::setfsuid(u32::MAX) != 0 {
                return Err(io::Error::other("still not root"));
            }
        }
        Ok(())
    }

    fn proc_path(fd: RawFd) -> CString {
        CString::new(format!("/proc/self/fd/{fd}")).expect("no NUL in a number")
    }

    fn read(fd: RawFd, name: &CStr) -> io::Result<Option<Vec<Ent>>> {
        let p = proc_path(fd);
        let mut buf = vec![0u8; 256];
        loop {
            // SAFETY: a buffer of the length given.
            let n = unsafe { libc::getxattr(p.as_ptr(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                buf.truncate(n as usize);
                return parse(&buf).map(Some);
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::ENODATA) => return Ok(None),
                Some(libc::ERANGE) => buf.resize(buf.len() * 4, 0),
                _ => return Err(e),
            }
        }
    }

    fn parse(b: &[u8]) -> io::Result<Vec<Ent>> {
        let bad = || io::Error::new(io::ErrorKind::InvalidData, "an access list in a format ctx doesn't know");
        if b.len() < 4 || !(b.len() - 4).is_multiple_of(8) || u32::from_le_bytes(b[0..4].try_into().unwrap()) != VERSION
        {
            return Err(bad());
        }
        Ok(b[4..]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| Ent {
                tag: u16::from_le_bytes([c[0], c[1]]),
                perm: u16::from_le_bytes([c[2], c[3]]),
                id: u32::from_le_bytes([c[4], c[5], c[6], c[7]]),
            })
            .collect())
    }

    fn named_entry(e: &Ent) -> bool {
        e.tag == USER || e.tag == GROUP
    }

    /// Put the list in the kernel's order, with a mask that's the union of the group class
    /// (as `setfacl` recalculates it), then write it.
    fn write(fd: RawFd, name: &CStr, mut es: Vec<Ent>) -> io::Result<()> {
        es.retain(|e| e.tag != MASK);
        if es.iter().any(named_entry) {
            let mask = es.iter().filter(|e| matches!(e.tag, USER | GROUP | GROUP_OBJ)).fold(0, |m, e| m | e.perm);
            es.push(Ent { tag: MASK, perm: mask, id: NO_ID });
        }
        es.sort_by_key(|e| (e.tag, if named_entry(e) { e.id } else { 0 }));
        let mut buf = Vec::with_capacity(4 + es.len() * 8);
        buf.extend_from_slice(&VERSION.to_le_bytes());
        for e in &es {
            buf.extend_from_slice(&e.tag.to_le_bytes());
            buf.extend_from_slice(&e.perm.to_le_bytes());
            buf.extend_from_slice(&(if named_entry(e) { e.id } else { NO_ID }).to_le_bytes());
        }
        let p = proc_path(fd);
        // SAFETY: a buffer of the length given.
        if unsafe { libc::setxattr(p.as_ptr(), name.as_ptr(), buf.as_ptr().cast(), buf.len(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn remove(fd: RawFd, name: &CStr) -> io::Result<()> {
        let p = proc_path(fd);
        // SAFETY: valid strings.
        if unsafe { libc::removexattr(p.as_ptr(), name.as_ptr()) } != 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ENODATA) {
                return Err(e);
            }
        }
        Ok(())
    }

    /// The access list a file without one has: its mode's owner, group and other bits.
    fn from_mode(mode: u32) -> Vec<Ent> {
        vec![
            Ent { tag: USER_OBJ, perm: ((mode >> 6) & 7) as u16, id: NO_ID },
            Ent { tag: GROUP_OBJ, perm: ((mode >> 3) & 7) as u16, id: NO_ID },
            Ent { tag: OTHER, perm: (mode & 7) as u16, id: NO_ID },
        ]
    }

    fn tag_id(who: Who) -> (u16, u32) {
        match who {
            Who::User(u) => (USER, u),
            Who::Group(g) => (GROUP, g),
        }
    }

    fn is(e: &Ent, who: Who) -> bool {
        let (tag, id) = tag_id(who);
        e.tag == tag && e.id == id
    }

    fn entry(who: Who, perm: u16) -> Ent {
        let (tag, id) = tag_id(who);
        Ent { tag, perm, id }
    }

    /// `setfacl`'s `rX`/`rwX`: execute (search) for folders and for files someone may
    /// execute already.
    fn perm(a: Access, x: bool) -> u16 {
        let x = if x { X } else { 0 };
        match a {
            Access::Read | Access::ReadOnly => R | x,
            Access::Write => R | W | x,
            Access::Nothing => 0,
        }
    }

    pub fn set(fd: RawFd, st: &libc::stat, who: Who, access: Option<Access>, _inherited: bool) -> io::Result<()> {
        let mode = st.st_mode;
        let dir = super::is_dir_st(st);
        let existing = read(fd, ACCESS)?;
        let mut acc = existing.clone().unwrap_or_else(|| from_mode(mode));
        acc.retain(|e| !is(e, who));
        if let Some(a) = access {
            acc.push(entry(who, perm(a, dir || mode & 0o111 != 0)));
        }
        // Nothing to take away from a file with no list.
        if existing.is_some() || access.is_some() {
            write(fd, ACCESS, acc.clone())?;
        }
        if !dir {
            return Ok(());
        }
        let existing = read(fd, DEFAULT)?;
        if existing.is_none() && access.is_none() {
            return Ok(());
        }
        // A folder's first passed-on entry: the rest of its default list from its own.
        let mut def = existing
            .unwrap_or_else(|| acc.iter().filter(|e| matches!(e.tag, USER_OBJ | GROUP_OBJ | OTHER)).copied().collect());
        def.retain(|e| !is(e, who));
        if let Some(a) = access {
            def.push(entry(who, perm(a, true)));
        }
        if def.iter().any(named_entry) {
            write(fd, DEFAULT, def)
        } else {
            // Nobody named any more: no passed-on list, so new files follow the umask again.
            remove(fd, DEFAULT)
        }
    }

    pub fn allow_passing(fd: RawFd, st: &libc::stat, who: Who) -> io::Result<()> {
        if access_of(fd, who)?.is_some() {
            return Ok(());
        }
        let mut acc = read(fd, ACCESS)?.unwrap_or_else(|| from_mode(st.st_mode));
        acc.retain(|e| !is(e, who));
        acc.push(entry(who, X));
        write(fd, ACCESS, acc)
    }

    pub fn pass_here(fd: RawFd, st: &libc::stat, who: Who) -> io::Result<()> {
        if access_of(fd, who)?.is_some() {
            return Ok(());
        }
        let mut acc = read(fd, ACCESS)?.unwrap_or_else(|| from_mode(st.st_mode));
        acc.retain(|e| !is(e, who));
        acc.push(entry(who, X));
        let mut def = read(fd, DEFAULT)?
            .unwrap_or_else(|| acc.iter().filter(|e| matches!(e.tag, USER_OBJ | GROUP_OBJ | OTHER)).copied().collect());
        write(fd, ACCESS, acc)?;
        def.retain(|e| !is(e, who));
        def.push(entry(who, 0));
        write(fd, DEFAULT, def)
    }

    fn who(e: &Ent) -> Option<Who> {
        match e.tag {
            USER => Some(Who::User(e.id)),
            GROUP => Some(Who::Group(e.id)),
            _ => None,
        }
    }

    pub fn named_on(fd: RawFd) -> io::Result<Vec<Who>> {
        let mut out = Vec::new();
        for list in [ACCESS, DEFAULT] {
            for e in read(fd, list)?.unwrap_or_default() {
                if let Some(w) = who(&e)
                    && !out.contains(&w)
                {
                    out.push(w);
                }
            }
        }
        Ok(out)
    }

    pub fn entries(fd: RawFd) -> io::Result<Vec<(Who, Access)>> {
        Ok(read(fd, ACCESS)?.unwrap_or_default().iter().filter_map(|e| Some((who(e)?, classify(e.perm)?))).collect())
    }

    pub fn access_of(fd: RawFd, w: Who) -> io::Result<Option<Access>> {
        Ok(read(fd, ACCESS)?.unwrap_or_default().iter().find(|e| is(e, w)).and_then(|e| classify(e.perm)))
    }

    /// An entry's permissions as one of ctx's states; search alone (a folder on the way to
    /// something shared) is no grant.
    fn classify(p: u16) -> Option<Access> {
        if p == 0 {
            Some(Access::Nothing)
        } else if p & W != 0 {
            Some(Access::Write)
        } else if p & R != 0 {
            Some(Access::Read)
        } else {
            None
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn lists_round_trip_in_the_kernels_order_with_a_mask() {
            let es = vec![
                Ent { tag: OTHER, perm: 0, id: 7 },
                Ent { tag: GROUP, perm: R | X, id: 30 },
                Ent { tag: USER, perm: R | W, id: 20 },
                Ent { tag: USER_OBJ, perm: 7, id: 0 },
                Ent { tag: USER, perm: R, id: 10 },
                Ent { tag: GROUP_OBJ, perm: R, id: 0 },
            ];
            // The same ordering and mask `write` produces, checked without a file.
            let mut sorted = es.clone();
            sorted.push(Ent { tag: MASK, perm: R | W | X, id: NO_ID });
            sorted.sort_by_key(|e| (e.tag, if named_entry(e) { e.id } else { 0 }));
            let tags: Vec<(u16, u32)> = sorted.iter().map(|e| (e.tag, if named_entry(e) { e.id } else { 0 })).collect();
            assert_eq!(
                tags,
                vec![(USER_OBJ, 0), (USER, 10), (USER, 20), (GROUP_OBJ, 0), (GROUP, 30), (MASK, 0), (OTHER, 0)]
            );
            let mut b = VERSION.to_le_bytes().to_vec();
            for e in &sorted {
                b.extend_from_slice(&e.tag.to_le_bytes());
                b.extend_from_slice(&e.perm.to_le_bytes());
                b.extend_from_slice(&e.id.to_le_bytes());
            }
            assert_eq!(parse(&b).unwrap().len(), 7);
            assert!(parse(&b[..b.len() - 1]).is_err());
            assert!(parse(&[1, 0, 0, 0]).is_err());
        }

        fn getfacl(p: &Path) -> Option<String> {
            let o =
                std::process::Command::new("getfacl").args(["-n", "-p", "--omit-header", "--"]).arg(p).output().ok()?;
            Some(String::from_utf8_lossy(&o.stdout).into_owned())
        }

        /// What ctx writes is what `getfacl` reads, and what `setfacl` writes is what ctx reads.
        #[test]
        fn the_same_lists_setfacl_and_getfacl_see() {
            use crate::acl::{Access, Who, apply, entries};
            use std::os::unix::fs::PermissionsExt;
            let d = std::env::temp_dir().join(format!("ctx-acl-tools-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            let f = d.join("f");
            std::fs::write(&f, "x").unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
            let Some(_) = getfacl(&d) else {
                eprintln!("getfacl isn't installed; skipping");
                return;
            };
            apply(&d, Who::User(4242), Some(Access::Write)).unwrap();
            let folder = getfacl(&d).unwrap();
            for line in ["user:4242:rwx", "default:user:4242:rwx", "mask::rwx", "default:mask::rwx"] {
                assert!(folder.lines().any(|l| l == line), "{line} missing from\n{folder}");
            }
            let file = getfacl(&f).unwrap();
            // A file nobody may execute gets no execute (setfacl's rwX), and the mode's group
            // bits become the mask, as setfacl leaves them.
            assert!(file.lines().any(|l| l == "user:4242:rw-"), "{file}");
            assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o664);
            apply(&d, Who::User(4242), None).unwrap();
            let folder = getfacl(&d).unwrap();
            assert!(!folder.contains("4242") && !folder.contains("default:"), "{folder}");
            assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o644);
            // setfacl's own entries, read by ctx.
            let ok = std::process::Command::new("setfacl")
                .args(["-m", "u:4243:r-x,g:4244:rw-,u:4245:---", "--"])
                .arg(&f)
                .status();
            if ok.is_ok_and(|s| s.success()) {
                let mut es = entries(&f).unwrap();
                es.sort_by_key(|(w, _)| format!("{w:?}"));
                assert_eq!(
                    es,
                    vec![
                        (Who::Group(4244), Access::Write),
                        (Who::User(4243), Access::Read),
                        (Who::User(4245), Access::Nothing)
                    ]
                );
            }
            let _ = std::fs::remove_dir_all(&d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ctx-acl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("f"), "x").unwrap();
        std::fs::write(d.join("sub/g"), "y").unwrap();
        std::fs::canonicalize(d).unwrap()
    }

    /// An account to name in entries: `nobody` exists on both systems and owns nothing here.
    fn nobody() -> Who {
        Who::User(nobody_uid())
    }

    fn nobody_uid() -> u32 {
        // SAFETY: getpwnam returns static storage or null.
        unsafe {
            let pw = libc::getpwnam(c"nobody".as_ptr());
            assert!(!pw.is_null());
            (*pw).pw_uid
        }
    }

    #[test]
    fn passing_toward_one_entry_closes_the_rest() {
        let d = tmp("pass");
        let who = nobody();
        std::fs::create_dir_all(d.join("other")).unwrap();
        pass_only(&d, OsStr::new("sub"), who, &|_| false).unwrap();
        // The folder: search only, which isn't a grant.
        assert_eq!(access_of(&d, who).unwrap(), None);
        assert_eq!(access_of(&d.join("sub"), who).unwrap(), None);
        assert_eq!(access_of(&d.join("f"), who).unwrap(), Some(Access::Nothing));
        assert_eq!(access_of(&d.join("other"), who).unwrap(), Some(Access::Nothing));
        // Made later: closed too.
        std::fs::write(d.join("later"), "z").unwrap();
        assert_eq!(access_of(&d.join("later"), who).unwrap(), Some(Access::Nothing));
        // A grant there stays: passing again doesn't close it.
        apply(&d.join("other"), who, Some(Access::Read)).unwrap();
        pass_only(&d, OsStr::new("sub"), who, &|_| false).unwrap();
        assert_eq!(access_of(&d.join("other"), who).unwrap(), Some(Access::Read));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn states_apply_to_everything_inside_and_come_back_out() {
        let d = tmp("states");
        let who = nobody();
        // Links are skipped: neither counted nor reported as someone else's.
        std::os::unix::fs::symlink("f", d.join("link")).unwrap();
        std::os::unix::fs::symlink("nowhere", d.join("dangling")).unwrap();
        for a in [Access::Read, Access::Write, Access::ReadOnly, Access::Nothing] {
            let done = apply(&d, who, Some(a)).unwrap();
            // POSIX access lists can't deny write separately; a named entry without write already
            // wins over the group and other bits.
            let a_read = if cfg!(target_os = "macos") || a != Access::ReadOnly { a } else { Access::Read };
            assert!(done.not_owned.is_empty(), "{:?}", done.not_owned);
            assert_eq!(done.changed, 4);
            for p in [d.clone(), d.join("f"), d.join("sub"), d.join("sub/g")] {
                assert_eq!(access_of(&p, who).unwrap(), Some(a_read), "{a:?} on {}", p.display());
            }
            // New files inside take the folder's entry.
            let n = d.join(format!("new-{a:?}"));
            std::fs::write(&n, "z").unwrap();
            assert_eq!(access_of(&n, who).unwrap(), Some(a_read), "{a:?} inherited by a new file");
            std::fs::remove_file(&n).unwrap();
        }
        assert_eq!(entries(&d).unwrap(), vec![(who, Access::Nothing)]);
        apply(&d, who, None).unwrap();
        assert!(entries(&d).unwrap().is_empty());
        for p in [d.clone(), d.join("f"), d.join("sub/g")] {
            assert_eq!(access_of(&p, who).unwrap(), None);
        }
        // Passing through adds search only, and isn't a grant.
        allow_passing(&d, who).unwrap();
        assert_eq!(access_of(&d, who).unwrap(), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn links_in_the_path_are_refused_and_never_followed() {
        let d = tmp("links");
        std::os::unix::fs::symlink(&d, d.join("up")).unwrap();
        let e = Node::open(&d.join("up/f")).err().expect("a link in the path");
        assert!(e.to_string().contains("has a link in its path"), "{e}");
        assert!(Node::open(&d.join("up")).is_err());
        assert!(Node::open(Path::new("relative/path")).is_err());
        assert!(Node::open(&d.join("sub/../f")).is_err());
        // Resolving is the caller's choice, and lands on the real file.
        assert_eq!(Node::resolve(&d.join("up/f")).unwrap().path(), d.join("f"));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Swap `a` and `b` (one of them a link) in place, atomically.
    fn exchange(a: &Path, b: &Path) {
        let (a, b) = (cstr(a.as_os_str()).unwrap(), cstr(b.as_os_str()).unwrap());
        // SAFETY: valid paths.
        #[cfg(target_os = "macos")]
        unsafe {
            unsafe extern "C" {
                fn renamex_np(from: *const libc::c_char, to: *const libc::c_char, flags: libc::c_uint) -> libc::c_int;
            }
            const RENAME_SWAP: libc::c_uint = 0x2;
            renamex_np(a.as_ptr(), b.as_ptr(), RENAME_SWAP);
        }
        // SAFETY: valid paths.
        #[cfg(not(target_os = "macos"))]
        unsafe {
            libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_EXCHANGE);
        }
    }

    /// The AUDIT's race: while a grant walks a folder, someone who can write in it keeps
    /// swapping a file and a folder for links to things outside. Nothing outside may ever
    /// get an entry.
    #[test]
    fn a_link_swapped_in_during_a_walk_never_redirects_a_change() {
        let d = tmp("race");
        let outside = tmp("race-outside");
        let who = nobody();
        let target_file = outside.join("f");
        let target_dir = outside.join("sub");
        std::fs::create_dir_all(d.join("s2")).unwrap();
        std::fs::write(d.join("s2/h"), "h").unwrap();
        std::os::unix::fs::symlink(&target_file, d.join("f.l")).unwrap();
        std::os::unix::fs::symlink(&target_dir, d.join("s2.l")).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapper = {
            let (stop, d) = (stop.clone(), d.clone());
            std::thread::spawn(move || {
                let mut n = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    exchange(&d.join("f"), &d.join("f.l"));
                    exchange(&d.join("s2"), &d.join("s2.l"));
                    n += 1;
                }
                n
            })
        };
        for i in 0..300 {
            let a = if i % 2 == 0 { Access::Read } else { Access::Write };
            let _ = apply(&d, who, Some(a));
            for p in [&outside, &target_file, &target_dir, &target_dir.join("g")] {
                assert!(entries(p).unwrap().is_empty(), "round {i}: {} got an entry through a link", p.display());
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let swaps = swapper.join().unwrap();
        assert!(swaps > 100, "the swapper barely ran ({swaps})");
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// Root acting as the owner: a change to a file nobody else owns works, and the same
    /// change to root's own file, made with another owner's identity, is refused by the OS.
    /// Run as root: `sudo` the test binary with `--ignored`.
    #[test]
    #[ignore = "needs root"]
    fn root_changes_files_only_as_their_owner() {
        // SAFETY: geteuid.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("not root; skipping");
            return;
        }
        let d = tmp("root-owner");
        let theirs = d.join("theirs");
        std::fs::write(&theirs, "t").unwrap();
        std::os::unix::fs::chown(&theirs, Some(nobody_uid()), None).unwrap();
        let n = Node::open(&theirs).unwrap();
        n.set(Who::User(1), Some(Access::Read), false).unwrap();
        assert_eq!(n.access_of(Who::User(1)).unwrap(), Some(Access::Read));
        // Root's own file, changed as nobody: refused.
        let mine = Node::open(&d.join("f")).unwrap();
        let mut fake = mine.st;
        fake.st_uid = nobody_uid();
        let r = as_owner(&fake, || imp::set(mine.fd.as_raw_fd(), &mine.st, Who::User(1), Some(Access::Read), false));
        assert_eq!(r.err().and_then(|e| e.raw_os_error()), Some(libc::EPERM));
        assert_eq!(mine.access_of(Who::User(1)).unwrap(), None);
        // And root again afterwards.
        // SAFETY: geteuid.
        assert_eq!(unsafe { libc::geteuid() }, 0);
        mine.set(Who::User(1), Some(Access::Read), false).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The helper's case: root walks a folder owned by an account that keeps swapping a file
    /// for a link to root's secret file. The secret never gets an entry.
    #[test]
    #[ignore = "needs root"]
    fn root_walk_of_someone_elses_folder_survives_link_swaps() {
        // SAFETY: geteuid.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("not root; skipping");
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let theirs = nobody_uid();
        let d = tmp("root-race");
        let secret = tmp("root-race-secret").join("f");
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::create_dir_all(d.join("s2")).unwrap();
        std::fs::write(d.join("s2/h"), "h").unwrap();
        std::os::unix::fs::symlink(&secret, d.join("f.l")).unwrap();
        std::os::unix::fs::symlink(secret.parent().unwrap(), d.join("s2.l")).unwrap();
        for p in [
            &d,
            &d.join("f"),
            &d.join("f.l"),
            &d.join("s2"),
            &d.join("s2/h"),
            &d.join("s2.l"),
            &d.join("sub"),
            &d.join("sub/g"),
        ] {
            std::os::unix::fs::lchown(p, Some(theirs), Some(theirs)).unwrap();
        }
        // The other account swaps, in its own process.
        // SAFETY: fork; the child only swaps and exits.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // SAFETY: dropping to the other account for good.
            unsafe {
                if libc::setgid(theirs) != 0 || libc::setuid(theirs) != 0 {
                    libc::_exit(1);
                }
            }
            loop {
                exchange(&d.join("f"), &d.join("f.l"));
                exchange(&d.join("s2"), &d.join("s2.l"));
            }
        }
        let mut leaked = None;
        for i in 0..300 {
            let top = Node::open(&d).unwrap();
            // As the helper does: only files of that account, no files with other hard links.
            top.walk(&mut |e| {
                if let Entry::Node(n) = e
                    && n.uid() == theirs
                    && (n.is_dir() || n.nlink() == 1)
                {
                    let _ = n.set(Who::User(1), Some(Access::Write), true);
                }
            });
            if !entries(&secret).unwrap().is_empty() || !entries(secret.parent().unwrap()).unwrap().is_empty() {
                leaked = Some(i);
                break;
            }
        }
        // SAFETY: ending the child.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
        assert_eq!(leaked, None, "root's file got an entry through a swapped link");
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(secret.parent().unwrap());
    }
}
