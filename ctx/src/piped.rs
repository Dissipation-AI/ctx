//! `ctx piped <program> [args…]` (not a sentence): run a program on plain pipes, exactly as if
//! it had been started without ctx, and show everything that passes through them in a piped tab
//! of this account's ctx server (SPEC, "Agents run in ctx tabs"). ctx-fence's door runs commands
//! that come over SSH this way, so Paperclip's runs are recorded like any tab.
//!
//! The account's server runs the program, not this command: this hands the server its standard
//! input, output and error and its environment (`Request::RunPiped`), passes signals on, and
//! ends with the program's exit status. So every program of an account is the server's
//! descendant, inside the one set of fences the server has, and programs that different logins
//! started can see and signal each other (Paperclip starts its runner in one SSH command and
//! checks on it from others). The server's piped runner (`ctx piped-runner`, below) runs it on
//! pipes that are the asker's own, byte for byte, and sends copies to the tab. If the server
//! can't be reached, the program runs here, unrecorded.

use crate::client::Connection;
use ctx_protocol::{ClientKind, Envelope, Pipe, Request, Response, StreamIn, write_message};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};

/// Copies waiting for the server, in chunks (up to 64 KB each).
const QUEUE: usize = 256;

static CHILD: AtomicI32 = AtomicI32::new(0);

extern "C" fn pass_on(sig: libc::c_int) {
    let pid = CHILD.load(Ordering::Relaxed);
    if pid > 0 {
        // SAFETY: kill is async-signal-safe.
        unsafe { libc::kill(pid, sig) };
    }
}

enum Copy {
    Fed(Pipe, Vec<u8>),
    Ended(Option<i32>),
}

static SIGNALLED: AtomicI32 = AtomicI32::new(-1);

extern "C" fn note_signal(sig: libc::c_int) {
    let fd = SIGNALLED.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = sig as u8;
        // SAFETY: write is async-signal-safe.
        unsafe { libc::write(fd, (&b as *const u8).cast(), 1) };
    }
}

/// `ctx piped`: have this account's server run the program on our own pipes.
pub fn run(argv: &[String]) -> ! {
    if argv.is_empty() {
        eprintln!("ctx piped: say which program to run: ctx piped <program> [args…]");
        std::process::exit(2);
    }
    let folder = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_else(|_| "/".into());
    let Ok(mut conn) = Connection::open(ClientKind::Cli) else { run_here(argv) };
    let line = argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");
    let env = Envelope {
        sentence: format!("ctx piped {line}"),
        request: Request::RunPiped { argv: argv.to_vec(), folder, env: std::env::vars().collect() },
    };
    let Ok(bytes) = ctx_protocol::encode(&env) else { run_here(argv) };
    use std::os::fd::AsRawFd;
    if ctx_server::sys::send_with_fds(conn.stream.as_raw_fd(), &bytes, &[0, 1, 2]).is_err() {
        run_here(argv);
    }
    // Signals for the program (sshd's hangup when the connection drops, a stop from Paperclip):
    // a handler notes them, a thread passes them on.
    let mut pipe = [0; 2];
    // SAFETY: pipe fills two descriptors.
    if unsafe { libc::pipe(pipe.as_mut_ptr()) } == 0 {
        SIGNALLED.store(pipe[1], Ordering::Relaxed);
        for sig in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM, libc::SIGQUIT] {
            // SAFETY: installs a handler that only writes a byte.
            unsafe { libc::signal(sig, note_signal as *const () as libc::sighandler_t) };
        }
        if let Ok(mut to) = conn.stream.try_clone() {
            let from = pipe[0];
            std::thread::spawn(move || {
                let mut b = [0u8; 1];
                // SAFETY: reading the pipe's own end.
                while unsafe { libc::read(from, b.as_mut_ptr().cast(), 1) } == 1 {
                    if write_message(&mut to, &StreamIn::Signal(b[0] as i32)).is_err() {
                        return;
                    }
                }
            });
        }
    }
    match conn.receive() {
        Ok(Response::Ok(ctx_protocol::Output::Exited(status))) => std::process::exit(status),
        Ok(Response::Error(e)) => {
            eprintln!("ctx piped: {}", e.message);
            std::process::exit(1)
        }
        // The server went away: the program's end is unknown.
        _ => std::process::exit(1),
    }
}

/// No server to run it: run it here, as if without ctx (unrecorded).
fn run_here(argv: &[String]) -> ! {
    use std::os::unix::process::CommandExt;
    let e = Command::new(&argv[0]).args(&argv[1..]).exec();
    eprintln!("ctx piped: couldn't run {}: {e}", argv[0]);
    std::process::exit(127);
}

/// `ctx piped-runner` (not a sentence; the server starts it): run the program on pipes, pass
/// everything through to our own standard streams (the asker's), and send copies to a new piped
/// tab.
pub fn runner(argv: &[String]) -> ! {
    let Some(program) = argv.first() else {
        eprintln!("ctx piped-runner: no program");
        std::process::exit(2);
    };
    let folder = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_else(|_| "/".into());
    let line = argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");

    let mut child = match Command::new(program)
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ctx piped: couldn't run {program}: {e}");
            std::process::exit(127);
        }
    };
    CHILD.store(child.id() as i32, Ordering::Relaxed);
    // Whoever stops this command stops the program (sshd's hangup when the connection drops).
    for sig in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM, libc::SIGQUIT] {
        // SAFETY: installs a handler that only calls kill.
        unsafe { libc::signal(sig, pass_on as *const () as libc::sighandler_t) };
    }

    let (tx, rx) = sync_channel::<Copy>(QUEUE);
    let lost = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let sender = std::thread::spawn({
        let lost = lost.clone();
        move || {
            // The stdin copier may hold a sender for ever (input nobody closes), so the end of the
            // program, not of every sender, ends this.
            let Some(mut conn) = open(&line, &folder) else {
                // Nothing to show it in: drain so the copiers never wait.
                for c in rx {
                    if matches!(c, Copy::Ended(_)) {
                        return;
                    }
                }
                return;
            };
            for c in rx {
                let last = matches!(c, Copy::Ended(_));
                let n = lost.swap(0, Ordering::Relaxed);
                if n > 0 && write_message(&mut conn.stream, &StreamIn::Lost(n)).is_err() {
                    break;
                }
                let msg = match c {
                    Copy::Fed(from, bytes) => StreamIn::Fed { from, bytes },
                    Copy::Ended(status) => StreamIn::Ended { status },
                };
                if write_message(&mut conn.stream, &msg).is_err() || last {
                    break;
                }
            }
        }
    });

    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let into_program = {
        let (tx, lost) = (tx.clone(), lost.clone());
        std::thread::spawn(move || {
            let Some(mut to) = stdin else { return };
            pump(&mut std::io::stdin().lock(), &mut to, Pipe::Input, &tx, &lost);
            // Dropping `to` closes the program's input: its end of input.
        })
    };
    let errors = {
        let (tx, lost) = (tx.clone(), lost.clone());
        std::thread::spawn(move || {
            if let Some(mut from) = stderr {
                pump(&mut from, &mut std::io::stderr().lock(), Pipe::Errors, &tx, &lost);
            }
        })
    };
    if let Some(mut from) = stdout {
        pump(&mut from, &mut std::io::stdout().lock(), Pipe::Output, &tx, &lost);
    }
    let _ = errors.join();
    let status = child.wait().ok().and_then(|s| {
        use std::os::unix::process::ExitStatusExt;
        s.code().or_else(|| s.signal().map(|n| 128 + n))
    });
    let _ = tx.send(Copy::Ended(status));
    drop(tx);
    // The program is done: its input may still be open (nobody closed it), so don't wait for it.
    drop(into_program);
    let _ = sender.join();
    std::process::exit(status.unwrap_or(1));
}

/// Copy `from` to `to` until `from` ends, and a copy of each chunk towards the tab.
fn pump(
    from: &mut dyn Read,
    to: &mut dyn Write,
    pipe: Pipe,
    tx: &SyncSender<Copy>,
    lost: &std::sync::atomic::AtomicU64,
) {
    let mut buf = vec![0u8; 65536];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        if to.write_all(&buf[..n]).and_then(|_| to.flush()).is_err() {
            return;
        }
        match tx.try_send(Copy::Fed(pipe, buf[..n].to_vec())) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                lost.fetch_add(n as u64, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

/// A connection to this account's server feeding a new piped tab, if there's a server.
fn open(line: &str, folder: &str) -> Option<Connection> {
    let mut conn = Connection::open(ClientKind::Cli).ok()?;
    let env = Envelope {
        sentence: format!("ctx piped {line}"),
        request: Request::Piped { command: line.to_string(), folder: folder.to_string() },
    };
    match conn.request(&env) {
        Ok(Response::Ok(_)) => Some(conn),
        _ => None,
    }
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./=:@,+%".contains(&b)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}
