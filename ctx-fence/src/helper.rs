//! The helper: how accounts that aren't root reach ctx-fence's privileged sentences. systemd
//! listens on /run/ctx-fence/helper.sock (`ctx-fence-helper.socket`, `Accept=yes`) and starts
//! `ctx-fence helper` as root for each connection, so no root process waits idle. The kernel
//! says who connected (the peer's uid); nothing the caller sends about itself counts. It lets only
//! the socket's group in, `hire`: the machine's owner and whom the owner put there.
//!
//! Why not sudo: the door sets no_new_privs (Landlock requires it), which stops every setuid
//! program. A socket needs none.
//!
//! It also starts accounts' ctx servers (`crate::start`): a request that is a JSON object, not an
//! array of words.
//!
//! Protocol: the client sends one line, a JSON array of strings (the words after `ctx-fence`).
//! The helper answers with frames: a tag byte (`o` stdout, `e` stderr), a decimal length, `\n`,
//! that many bytes; and finally `x<code>\n`. A `make agent … from "-"` is followed by the folder
//! the agent's home starts as (`crate::template`), which the sentence reads from the connection.

use crate::sys::{self, Fail, Res};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// The helper's socket. On macOS launchd makes it in /var/run itself (it makes no folders).
pub fn socket() -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        "/var/run/ctx-fence-helper.sock".into()
    } else {
        crate::config::run_path("helper.sock")
    }
}
/// What the helper takes and answers; raised when a request or an answer changes. ctx compares it
/// with the one it was built with.
pub const HELPER_VERSION: u32 = 6;

/// The version of the helper that's installed; `None` when none answers.
pub fn version() -> Option<u32> {
    let a = request(&["version".to_string()]).ok().filter(|a| a.code == 0)?;
    String::from_utf8(a.stdout).ok()?.trim().parse().ok()
}

/// Set only by the helper, for the ctx-fence it starts: the uid the kernel reported.
pub const CALLER_ENV: &str = "CTX_FENCE_CALLER_UID";

/// Sentences the helper passes on (by their first word); each checks the caller's authority.
const VERBS: &[&str] = &["make", "remove", "allow", "forbid", "lock", "unlock", "limit", "rename", "colour"];

/// Whether `ctx-fence <words>` run by someone other than root should go through the helper.
pub fn forwards(args: &[String]) -> bool {
    args.first().is_some_and(|v| VERBS.contains(&v.as_str()))
}

/// What came back from the helper.
pub struct Answer {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Send `args` to the helper and collect its answer.
pub fn request(args: &[String]) -> Res<Answer> {
    request_with(args, None)
}

/// The helper's socket, or why this process can't use it.
pub fn connect() -> Result<UnixStream, String> {
    let path = socket();
    UnixStream::connect(&path).map_err(|e| match e.kind() {
        std::io::ErrorKind::PermissionDenied => format!(
            "{}: {e}. Only accounts in the group {} may ask; if you were just put in it, log in again",
            path.display(),
            crate::config::HIRE
        ),
        _ => format!("ctx-fence's helper isn't running ({}: {e}); is ctx-fence installed?", path.display()),
    })
}

/// [`request`], with a template's folder read here, as whoever asks.
pub fn request_with(args: &[String], template: Option<&std::path::Path>) -> Res<Answer> {
    let mut s = connect().map_err(Fail::failed)?;
    let line = serde_json::to_string(args).map_err(|e| Fail::failed(e.to_string()))?;
    s.write_all(line.as_bytes()).and_then(|_| s.write_all(b"\n")).map_err(|e| Fail::failed(e.to_string()))?;
    let sent = template.map(|t| crate::template::send(t, &s)).unwrap_or(Ok(()));
    if let Err(e) = &sent {
        // The helper refused before it read all of it (its answer says why), or the folder
        // couldn't be read: told so by an end without its mark, it takes the account away again.
        let _ = s.shutdown(std::net::Shutdown::Write);
        if !matches!(e.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset) {
            eprintln!("ctx-fence: the template couldn't be read: {e}");
        }
    }
    let mut r = BufReader::new(s);
    let mut a = Answer { code: sys::exit::FAILED, stdout: Vec::new(), stderr: Vec::new() };
    loop {
        let mut head = Vec::new();
        if r.read_until(b'\n', &mut head).map_err(|e| Fail::failed(e.to_string()))? == 0 {
            return Err(Fail::failed("the helper closed without an exit code"));
        }
        let (tag, rest) = head.split_first().ok_or_else(|| Fail::failed("an empty frame"))?;
        let n: usize = std::str::from_utf8(rest)
            .ok()
            .and_then(|t| t.trim().parse().ok())
            .ok_or_else(|| Fail::failed("a bad frame"))?;
        match tag {
            b'x' => {
                a.code = n as i32;
                return Ok(a);
            }
            b'o' | b'e' => {
                let mut buf = vec![0; n];
                r.read_exact(&mut buf).map_err(|e| Fail::failed(e.to_string()))?;
                if *tag == b'o' { a.stdout.extend(buf) } else { a.stderr.extend(buf) }
            }
            _ => return Err(Fail::failed("an unknown frame")),
        }
    }
}

/// The client side: send `args`, relay the answer, return the exit code.
pub fn call(args: &[String], template: Option<&std::path::Path>) -> Res<i32> {
    let a = request_with(args, template)?;
    std::io::stdout().write_all(&a.stdout).ok();
    std::io::stderr().write_all(&a.stderr).ok();
    Ok(a.code)
}

/// The uid of the process at the other end of a Unix socket, as the kernel recorded it.
#[cfg(target_os = "linux")]
fn peer_uid(fd: std::os::fd::RawFd) -> Option<u32> {
    let mut c = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED into a ucred of the size given.
    let r = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut c).cast(), &mut len) };
    (r == 0).then_some(c.uid)
}

#[cfg(not(target_os = "linux"))]
fn peer_uid(fd: std::os::fd::RawFd) -> Option<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: getpeereid on a connected Unix socket.
    (unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } == 0).then_some(uid)
}

/// The first line, read byte by byte: what follows it is someone else's to read.
fn line_of(mut from: impl Read) -> std::io::Result<Vec<u8>> {
    let (mut line, mut b) = (Vec::new(), [0u8; 1]);
    while line.len() < 1 << 20 && from.read(&mut b)? == 1 {
        line.push(b[0]);
        if b[0] == b'\n' {
            break;
        }
    }
    Ok(line)
}

/// The server side, on the connection systemd (`Accept=yes`) or launchd (`inetdCompatibility`)
/// hands over as stdin.
pub fn serve() -> Res<i32> {
    if !sys::is_root() {
        return Err(Fail::noperm("the helper runs as root, started by ctx-fence-helper.socket"));
    }
    // SAFETY: fd 0 is the accepted connection (StandardInput=socket); we own it from here.
    let sock = unsafe { UnixStream::from_raw_fd(0) };
    let uid = peer_uid(sock.as_raw_fd()).ok_or_else(|| Fail::failed("couldn't tell who connected"))?;
    sock.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let first = line_of(&sock).map_err(|e| Fail::failed(format!("no request: {e}")))?;
    // A server to start: this process holds its session until it ends.
    if let Some(s) = crate::start::parse(&first) {
        sock.set_read_timeout(None).ok();
        crate::start::serve(&sock, uid, s);
        return Ok(0);
    }
    let line = String::from_utf8_lossy(&first).into_owned();
    let mut out = &sock;
    let mut frame = |tag: u8, body: &[u8]| {
        let _ = out.write_all(&[tag]);
        let _ = out.write_all(format!("{}\n", body.len()).as_bytes());
        let _ = out.write_all(body);
    };
    let args: Vec<String> = match serde_json::from_str(line.trim()) {
        Ok(a) => a,
        Err(_) => {
            frame(b'e', b"ctx-fence helper: a request is one JSON array of strings\n");
            let _ = out.write_all(format!("x{}\n", sys::exit::USAGE).as_bytes());
            return Ok(0);
        }
    };
    if args == ["version"] {
        frame(b'o', format!("{HELPER_VERSION}\n").as_bytes());
        let _ = out.write_all(b"x0\n");
        return Ok(0);
    }
    if !forwards(&args) {
        frame(
            b'e',
            format!(
                "ctx-fence helper: \"{}\" isn't done through the helper\n",
                args.first().map(String::as_str).unwrap_or("")
            )
            .as_bytes(),
        );
        let _ = out.write_all(format!("x{}\n", sys::exit::NOPERM).as_bytes());
        return Ok(0);
    }
    // Its content comes after the sentence, which reads it from the connection itself.
    let streamed = args.windows(2).any(|w| w[0] == "from" && w[1] == crate::template::STREAMED);
    let input = if streamed {
        sock.set_read_timeout(Some(Duration::from_secs(60))).ok();
        sock.try_clone().map(|s| std::process::Stdio::from(std::os::fd::OwnedFd::from(s)))
    } else {
        Ok(std::process::Stdio::null())
    }
    .map_err(|e| Fail::failed(e.to_string()))?;
    // The sentence runs in a ctx-fence of its own, as root, told only the caller's uid.
    let exe = std::env::current_exe().map_err(|e| Fail::failed(e.to_string()))?;
    let result = std::process::Command::new(exe)
        .args(&args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LANG", "C.UTF-8")
        .env(CALLER_ENV, uid.to_string())
        .stdin(input)
        .output();
    match result {
        Ok(o) => {
            if !o.stdout.is_empty() {
                frame(b'o', &o.stdout);
            }
            if !o.stderr.is_empty() {
                frame(b'e', &o.stderr);
            }
            let _ = out.write_all(format!("x{}\n", o.status.code().unwrap_or(sys::exit::FAILED)).as_bytes());
        }
        Err(e) => {
            frame(b'e', format!("ctx-fence helper: {e}\n").as_bytes());
            let _ = out.write_all(format!("x{}\n", sys::exit::FAILED).as_bytes());
        }
    }
    sys::log(&format!("helper: uid {uid} ran {}", args.first().map(String::as_str).unwrap_or("")));
    Ok(0)
}
