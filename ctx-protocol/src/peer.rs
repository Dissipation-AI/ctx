//! Other accounts' ctx servers: finding them, connecting to them, naming their tabs, and passing
//! open files over a socket.
//!
//! An account controls its own server, so nothing a server of another account sends is trusted.
//! The account is what the kernel says runs the other end ([`connect`] checks it before a byte is
//! sent), and text from it goes through [`cleaned`] before it reaches a terminal.

use crate::config::{Paths, SOCKET_PATH_BYTES};
use serde::{Serialize, de::DeserializeOwned};
use std::ffi::{CStr, CString};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

// ----- places: tabs of several servers in one set of windows -----

/// The id of an account's tab among yours: the account's uid above 32 bits of tab number. Your own
/// tabs keep their numbers. `None` for a number no server gives (they count up from 1).
pub fn place(uid: u32, tab: u64) -> Option<u64> {
    (uid != 0 && tab != 0 && tab <= u32::MAX as u64).then_some((uid as u64) << 32 | tab)
}

/// The account (`None`: your own) and the tab number a place id stands for.
pub fn split(place: u64) -> (Option<u32>, u64) {
    match (place >> 32) as u32 {
        0 => (None, place),
        uid => (Some(uid), place & u32::MAX as u64),
    }
}

// ----- accounts -----

/// An operating-system account.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub home: PathBuf,
}

/// The account this program runs as.
pub fn own_uid() -> u32 {
    // SAFETY: geteuid can't fail.
    unsafe { libc::geteuid() }
}

fn from_entry(pw: &libc::passwd) -> Account {
    // SAFETY: a filled-in passwd's strings are NUL-terminated and live as long as its buffer.
    let text = |p: *const libc::c_char| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    Account { name: text(pw.pw_name), uid: pw.pw_uid, home: PathBuf::from(text(pw.pw_dir)) }
}

/// `read` of the entry `f` finds in the account or group database.
fn entry<E, T>(
    read: impl Fn(&E) -> T,
    f: impl Fn(*mut E, *mut libc::c_char, usize, *mut *mut E) -> libc::c_int,
) -> Option<T> {
    let mut buf = vec![0 as libc::c_char; 4096];
    loop {
        let mut e = MaybeUninit::<E>::uninit();
        let mut found = std::ptr::null_mut();
        match f(e.as_mut_ptr(), buf.as_mut_ptr(), buf.len(), &mut found) {
            libc::ERANGE if buf.len() < 1 << 20 => buf.resize(buf.len() * 4, 0),
            // SAFETY: a non-null result means `e` was filled in, with pointers into `buf`.
            0 if !found.is_null() => return Some(read(unsafe { e.assume_init_ref() })),
            _ => return None,
        }
    }
}

pub fn account_named(name: &str) -> Option<Account> {
    let n = CString::new(name).ok()?;
    // SAFETY: valid pointers and the buffer's own length.
    entry(from_entry, |pw, buf, len, out| unsafe { libc::getpwnam_r(n.as_ptr(), pw, buf, len, out) })
}

pub fn account_of(uid: u32) -> Option<Account> {
    // SAFETY: as above.
    entry(from_entry, |pw, buf, len, out| unsafe { libc::getpwuid_r(uid, pw, buf, len, out) })
}

/// Whether the account is in the group, as the OS's account and group databases have it now.
pub fn in_group(name: &str, group: &str) -> bool {
    let (Ok(n), Ok(g)) = (CString::new(name), CString::new(group)) else { return false };
    // SAFETY: valid pointers and the buffer's own length.
    let own_gid = entry(
        |e: &libc::passwd| e.pw_gid,
        |pw, buf, len, out| unsafe { libc::getpwnam_r(n.as_ptr(), pw, buf, len, out) },
    );
    entry(
        |e: &libc::group| {
            let mut member = e.gr_mem;
            // SAFETY: a filled-in group's member list ends with a null; each may be unaligned on macOS.
            unsafe {
                loop {
                    let m = member.read_unaligned();
                    if m.is_null() {
                        return own_gid == Some(e.gr_gid);
                    }
                    if CStr::from_ptr(m) == n.as_c_str() {
                        return true;
                    }
                    member = member.add(1);
                }
            }
        },
        // SAFETY: as above.
        |gr, buf, len, out| unsafe { libc::getgrnam_r(g.as_ptr(), gr, buf, len, out) },
    )
    .unwrap_or(false)
}

/// The other accounts whose server this one may connect to, whether it runs or not. The file
/// permissions say which: an account that can't reach a server's sockets can't see it here.
///
/// With `CTX_HOME` set (a trial apart from your real tabs), only those named in `CTX_ACCOUNTS`
/// (names joined by commas).
pub fn reachable() -> Vec<Account> {
    let me = own_uid();
    let mut all: Vec<Account> = if Paths::is_custom() {
        let named = std::env::var("CTX_ACCOUNTS").unwrap_or_default();
        named.split(',').filter(|n| !n.is_empty()).filter_map(account_named).collect()
    } else {
        candidates()
    };
    all.retain(|a| a.uid != me && a.uid != 0 && may_connect(a));
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all.dedup_by_key(|a| a.uid);
    all
}

/// Whether the folder of the account's shared socket lets this account in.
fn may_connect(a: &Account) -> bool {
    CString::new(Paths::data_in(&a.home).join("drive").into_os_string().into_encoded_bytes())
        // SAFETY: a NUL-terminated path.
        .is_ok_and(|p| unsafe { libc::access(p.as_ptr(), libc::X_OK) } == 0)
}

/// Accounts with a home where people's and agents' homes are. On macOS the folder is read, since
/// asking the directory service for every account is slow; its system accounts live elsewhere.
#[cfg(target_os = "macos")]
fn candidates() -> Vec<Account> {
    let Ok(dir) = std::fs::read_dir("/Users") else { return Vec::new() };
    dir.flatten()
        .filter(|e| {
            let home = e.path();
            may_connect(&Account { name: String::new(), uid: 0, home })
        })
        .filter_map(|e| account_named(&e.file_name().to_string_lossy()).filter(|a| a.home == e.path()))
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn candidates() -> Vec<Account> {
    // getpwent keeps its place in a static: one walk at a time.
    static WALK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = WALK.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    // SAFETY: the walk is ours alone (above); each entry is copied before the next call.
    unsafe {
        libc::setpwent();
        loop {
            let pw = libc::getpwent();
            if pw.is_null() {
                break;
            }
            out.push(from_entry(&*pw));
        }
        libc::endpwent();
    }
    out
}

// ----- connecting -----

/// Why there's no connection to another account's server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoLink {
    /// No server runs for the account.
    NotRunning,
    /// The operating system refused.
    Denied,
    /// Something is there but it isn't a working server of that account.
    Wrong(String),
}

/// Connect to an account's running server, if the operating system allows it.
pub fn connect(a: &Account) -> Result<UnixStream, NoLink> {
    connect_to(&Paths::data_in(&a.home).join("drive/drive.sock"), a.uid)
}

/// Connect to the socket at `path`, which must be served by the account `uid`.
fn connect_to(path: &Path, uid: u32) -> Result<UnixStream, NoLink> {
    let wrong = |e: io::Error| NoLink::Wrong(e.to_string());
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.len() >= SOCKET_PATH_BYTES {
        return Err(NoLink::NotRunning);
    }
    // SAFETY: plain syscall; the descriptor is owned at once.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(wrong(io::Error::last_os_error()));
    }
    // SAFETY: a socket we just made.
    let s = unsafe { UnixStream::from_raw_fd(fd) };
    // SAFETY: fcntl on our own descriptor.
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    // Without blocking: a server that stopped taking connections must not stop its askers.
    s.set_nonblocking(true).map_err(wrong)?;
    // SAFETY: a zeroed sockaddr_un is valid; the path fits (checked) and stays NUL-terminated.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as _;
    for (to, from) in addr.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    // SAFETY: a valid address of the length given.
    if unsafe { libc::connect(fd, (&raw const addr).cast(), len) } != 0 {
        let e = io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            Some(libc::ENOENT | libc::ECONNREFUSED | libc::ENOTDIR) => NoLink::NotRunning,
            Some(libc::EACCES | libc::EPERM) => NoLink::Denied,
            Some(libc::EAGAIN | libc::EINPROGRESS) => NoLink::Wrong("it takes no more connections".into()),
            _ => wrong(e),
        });
    }
    match peer_uid(fd) {
        Some(u) if u == uid => {}
        _ => return Err(NoLink::Wrong("its socket leads to a server of another account".into())),
    }
    s.set_nonblocking(false).map_err(wrong)?;
    Ok(s)
}

/// The account at the other end of a Unix socket, as the kernel has it. For a client this is the
/// account that listens; for a server, the one that connected.
#[cfg(target_os = "macos")]
pub fn peer_uid(fd: RawFd) -> Option<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: getpeereid with valid out-pointers.
    let r = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
    (r == 0).then_some(uid)
}

#[cfg(target_os = "linux")]
pub fn peer_uid(fd: RawFd) -> Option<u32> {
    // SAFETY: a zeroed ucred is valid; getsockopt gets its size.
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let r = libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len);
        (r == 0).then_some(cred.uid)
    }
}

/// How long a server of another account has to answer something it answers at once.
pub const ANSWER_WITHIN: Duration = Duration::from_secs(5);

// ----- text from another account -----

/// A message from another account's server with everything a terminal would act on taken out of its
/// text: control characters and escape sequences other than colours, and the invisible characters
/// that reorder a line.
pub fn cleaned<T: Serialize + DeserializeOwned>(v: &T) -> io::Result<T> {
    let bad = |e: serde_json::Error| io::Error::new(io::ErrorKind::InvalidData, e.to_string());
    let mut json = serde_json::to_value(v).map_err(bad)?;
    clean_value(&mut json);
    serde_json::from_value(json).map_err(bad)
}

fn clean_value(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::String(s) => {
            if s.chars().any(acts) {
                *s = clean_text(s);
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(clean_value),
        serde_json::Value::Object(m) => m.values_mut().for_each(clean_value),
        _ => {}
    }
}

fn acts(c: char) -> bool {
    c.is_control() && c != '\n' && c != '\t'
        || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Whether a character has no place in a row of cells: a terminal would act on it or move.
pub fn acts_or_breaks(c: char) -> bool {
    acts(c) || matches!(c, '\n' | '\t')
}

/// One text without what a terminal would act on; colour sequences (`ESC [ … m`) stay.
pub fn clean_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if let Some(body) = rest.strip_prefix("\x1b[") {
            let digits = body.bytes().take_while(|b| b.is_ascii_digit() || matches!(b, b';' | b':')).count();
            if body.as_bytes().get(digits) == Some(&b'm') {
                let end = 2 + digits + 1;
                out.push_str(&rest[..end]);
                rest = &rest[end..];
                continue;
            }
        }
        if !acts(c) {
            out.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    out
}

// ----- open files over a socket -----

/// Read from a Unix socket, keeping any descriptors that came with the bytes (SCM_RIGHTS,
/// close-on-exec). `Ok(0)` is end of file.
pub fn recv_with_fds(fd: RawFd, buf: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<usize> {
    // Room for a few descriptors (RunPiped sends three).
    let mut control = [0u64; 16];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    // SAFETY: a zeroed msghdr is valid; the pointers below outlive the call.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = std::mem::size_of_val(&control) as _;
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;
    // SAFETY: msg points at valid buffers.
    let n = unsafe { libc::recvmsg(fd, &mut msg, flags) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: walking the control messages recvmsg filled in.
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(c).cast::<RawFd>();
                let count = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / std::mem::size_of::<RawFd>();
                for i in 0..count {
                    let got = std::ptr::read_unaligned(data.add(i));
                    #[cfg(not(target_os = "linux"))]
                    libc::fcntl(got, libc::F_SETFD, libc::FD_CLOEXEC);
                    fds.push(OwnedFd::from_raw_fd(got));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    Ok(n as usize)
}

/// One `sendmsg` with descriptors attached (SCM_RIGHTS); returns how many bytes went. The
/// descriptors go with the first of them.
pub fn send_some_with_fds(fd: RawFd, bytes: &[u8], fds: &[RawFd]) -> io::Result<usize> {
    // SAFETY: CMSG_SPACE only computes.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(fds) as u32) } as usize;
    let mut control = vec![0u64; space.div_ceil(8)];
    let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut _, iov_len: bytes.len() };
    // SAFETY: a zeroed msghdr is valid; the pointers below outlive the call.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        // SAFETY: the control buffer has room for one SCM_RIGHTS message with these descriptors.
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast::<RawFd>(), fds.len());
        }
    }
    // SAFETY: msg points at valid buffers.
    let n = unsafe { libc::sendmsg(fd, &msg, 0) };
    if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
}

/// Send all of `bytes` on a blocking Unix socket, the descriptors with the first of them.
pub fn send_with_fds(fd: RawFd, bytes: &[u8], fds: &[RawFd]) -> io::Result<()> {
    let mut sent = 0;
    while sent < bytes.len() {
        match send_some_with_fds(fd, &bytes[sent..], if sent == 0 { fds } else { &[] }) {
            Ok(n) => sent += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Messages from a socket, with the descriptors that came along. More than a few unclaimed
/// descriptors are closed, so a peer can't fill the reader's table.
pub struct Reader {
    stream: UnixStream,
    frames: crate::FrameBuffer,
    fds: Vec<OwnedFd>,
}

impl Reader {
    pub fn new(stream: UnixStream) -> Reader {
        Reader { stream, frames: crate::FrameBuffer::default(), fds: Vec::new() }
    }

    /// The next message; `Ok(None)` when the other end has closed.
    pub fn message<T: DeserializeOwned>(&mut self) -> io::Result<Option<T>> {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if let Some(body) = self.frames.next_frame()? {
                return crate::decode(&body).map(Some);
            }
            match recv_with_fds(self.stream.as_raw_fd(), &mut buf, &mut self.fds) {
                Ok(0) => return Ok(None),
                Ok(n) => self.frames.extend(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
            let extra = self.fds.len().saturating_sub(4);
            self.fds.drain(..extra);
        }
    }

    /// The oldest descriptor nobody has taken yet.
    pub fn take_fd(&mut self) -> Option<OwnedFd> {
        (!self.fds.is_empty()).then(|| self.fds.remove(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StreamOut, encode};
    use std::io::{Read, Write};

    #[test]
    fn group_members_are_the_os_databases() {
        let me = account_of(own_uid()).unwrap().name;
        let primary = std::process::Command::new("id").arg("-gn").output().unwrap();
        let primary = String::from_utf8(primary.stdout).unwrap();
        assert!(in_group(&me, primary.trim()), "{me} in its own group {primary}");
        assert!(!in_group(&me, "no-such-group") && !in_group("no-such-account", primary.trim()));
        // Listed as a member of a group that isn't its primary one.
        assert!(!cfg!(target_os = "macos") || in_group("root", "admin"));
    }

    #[test]
    fn places_hold_an_account_and_a_number() {
        let p = place(616, 4).unwrap();
        assert_eq!(split(p), (Some(616), 4));
        assert_eq!(split(4), (None, 4));
        assert_ne!(place(616, 4), place(617, 4));
        // A number a server never gives can't be made to look like another account's tab.
        assert_eq!(place(616, 1 << 32 | 4), None);
        assert_eq!(place(0, 4), None);
    }

    #[test]
    fn accounts_are_found_by_name_and_number() {
        let me = account_of(own_uid()).unwrap();
        assert_eq!(account_named(&me.name).unwrap(), me);
        assert_eq!(account_named("no-such-account-here"), None);
    }

    #[test]
    fn a_socket_served_by_another_account_is_refused() {
        let dir = std::env::temp_dir().join(format!("ctx-peer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        assert_eq!(connect_to(&path, own_uid()).err(), Some(NoLink::NotRunning));
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(connect_to(&path, own_uid()).is_ok());
        assert!(matches!(connect_to(&path, own_uid() + 1), Err(NoLink::Wrong(_))));
        // Nobody listening any more: the socket's file is left behind.
        drop(l);
        assert_eq!(connect_to(&path, own_uid()).err(), Some(NoLink::NotRunning));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn text_from_elsewhere_keeps_only_its_colours() {
        assert_eq!(clean_text("a\x1b[31mred\x1b[0m"), "a\x1b[31mred\x1b[0m");
        assert_eq!(clean_text("x\x1b]52;c;aGk=\x07y"), "x]52;c;aGk=y");
        assert_eq!(clean_text("x\x1b[2Jy\r\u{202e}z\u{9b}m"), "x[2Jyzm");
        let done = crate::Output::Done(crate::Done { message: "ok\x1b[1A\n\there".into() });
        assert_eq!(cleaned(&done).unwrap(), crate::Output::Done(crate::Done { message: "ok[1A\n\there".into() }));
    }

    #[test]
    fn a_file_travels_with_its_message() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut file = tempfile();
        file.write_all(b"hello").unwrap();
        use std::io::Seek;
        file.rewind().unwrap();
        let hand = StreamOut::Hand { id: 7, what: crate::Handed::File { name: "x.txt".into() } };
        send_with_fds(a.as_raw_fd(), &encode(&StreamOut::Show { tab: 1 }).unwrap(), &[]).unwrap();
        send_with_fds(a.as_raw_fd(), &encode(&hand).unwrap(), &[file.as_raw_fd()]).unwrap();
        drop(a);
        let mut r = Reader::new(b);
        assert_eq!(r.message::<StreamOut>().unwrap(), Some(StreamOut::Show { tab: 1 }));
        assert_eq!(r.message::<StreamOut>().unwrap(), Some(hand));
        let mut text = String::new();
        std::fs::File::from(r.take_fd().unwrap()).read_to_string(&mut text).unwrap();
        assert_eq!(text, "hello");
        assert!(r.message::<StreamOut>().unwrap().is_none());
    }

    fn tempfile() -> std::fs::File {
        let p = std::env::temp_dir().join(format!("ctx-peer-file-{}", std::process::id()));
        let f =
            std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&p).expect("temp file");
        let _ = std::fs::remove_file(&p);
        f
    }
}
