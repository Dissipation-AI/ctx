//! `ctx piped <program> [args…]` (not a sentence): run a program on plain pipes, exactly as if
//! it had been started without ctx, and show everything that passes through them in a piped tab
//! of this account's ctx server (SPEC, "Agents run in ctx tabs"). ctx-fence's door runs commands
//! that come over SSH this way, so Paperclip's runs are recorded like any tab.
//!
//! The program's standard input, output and error are pipes to whoever started this command,
//! byte for byte: the tab gets copies. If the server can't be reached or falls behind, the
//! program runs on regardless; only the copy suffers (and the tab says so).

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

pub fn run(argv: &[String]) -> ! {
    let Some(program) = argv.first() else {
        eprintln!("ctx piped: say which program to run: ctx piped <program> [args…]");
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
