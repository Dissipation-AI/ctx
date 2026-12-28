//! `ctx bridge open|xdg-open|pbcopy|pbpaste …`: what those names run in an agent's tab. An
//! agent's account has no session on your screen, so its `open` and `pbcopy` can't reach yours;
//! these hand the link, file or text to the agent's own ctx server, which passes it to a viewer
//! you have connected to it (CTX.app, or `ctx attach`). The viewer does it, in your session.
//!
//! A file is opened here, as the agent, and handed over open: the agent can only hand over what it
//! can read, and no path is left for it to swap before the viewer copies it.

use crate::client::{self, Connection};
use crate::exec::Out;
use ctx_protocol::viewer::{MAX_FILE, is_link};
use ctx_protocol::{ClientKind, Envelope, Handed, Request, Response, peer};
use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;

pub fn run(args: &[String]) -> Out {
    let mut out = Out::default();
    let Some((name, rest)) = args.split_first() else {
        out.err("usage: ctx bridge open|xdg-open|pbcopy|pbpaste [arguments…]");
        return out.code(2);
    };
    let what = match name.as_str() {
        "pbpaste" => {
            out.err("pbpaste: the person's clipboard isn't readable by agents. Ask them to paste what you need.");
            return out.code(1);
        }
        "pbcopy" => {
            let mut text = String::new();
            if std::io::stdin().read_to_string(&mut text).is_err() {
                out.err("pbcopy: the text isn't UTF-8.");
                return out.code(1);
            }
            vec![(Handed::Clipboard(text), None)]
        }
        "open" | "xdg-open" => {
            let targets: Vec<&String> = rest.iter().collect();
            if targets.is_empty() || rest.iter().any(|a| a.starts_with('-')) {
                out.err(format!(
                    "{name}: in an agent's tab, {name} takes links and files only (no options): {name} <link or file>…"
                ));
                return out.code(2);
            }
            let mut v = Vec::new();
            for t in targets {
                if is_link(t) {
                    v.push((Handed::Link(t.clone()), None));
                    continue;
                }
                match open_file(t) {
                    Ok((name, f)) => v.push((Handed::File { name }, Some(f))),
                    Err(e) => {
                        out.err(format!("{name}: {e}"));
                        return out.code(1);
                    }
                }
            }
            v
        }
        other => {
            out.err(format!("ctx bridge: there's no bridge for \"{other}\"."));
            return out.code(2);
        }
    };
    let mut conn = match Connection::open(ClientKind::Cli) {
        Ok(c) => c,
        Err(client::NoServer(m)) => {
            out.err(m);
            return out.code(2);
        }
    };
    for (what, file) in what {
        let env = Envelope { sentence: format!("{name} (an agent's)"), request: Request::Hand { what } };
        let fds: Vec<_> = file.iter().map(|f| f.as_raw_fd()).collect();
        let sent = ctx_protocol::encode(&env)
            .and_then(|bytes| peer::send_with_fds(conn.stream.as_raw_fd(), &bytes, &fds))
            .and_then(|_| conn.receive());
        match sent {
            Ok(Response::Error(e)) => {
                out.err(format!("{name}: {}", e.message));
                return out.code(1);
            }
            Ok(Response::Ok(_)) => {}
            Err(e) => {
                out.err(format!("{name}: lost the connection to the ctx server: {e}"));
                return out.code(2);
            }
        }
    }
    out
}

fn open_file(path: &str) -> Result<(String, File), String> {
    let f = File::open(path).map_err(|e| format!("{path}: {e}"))?;
    let m = f.metadata().map_err(|e| format!("{path}: {e}"))?;
    if !m.is_file() {
        return Err(format!("{path} isn't a file; only files and links can be opened in the person's session."));
    }
    if m.len() > MAX_FILE {
        return Err(format!("{path} is over {} MB; put it in a shared folder instead.", MAX_FILE >> 20));
    }
    let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Ok((name, f))
}
