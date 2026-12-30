//! `ctx view as json`: one process between a viewer (a program that draws tabs, such as CTX.app)
//! and one account's server. It speaks ctx's own protocol to the server and the documented lines
//! (docs/view.md) to the viewer, and does on the person's side what a server of another account
//! may ask of them.

mod format;
mod outbox;
mod theirs;

use crate::attach::Hands;
use crate::client::{self, Connection, NoServer};
use crate::exec::{self, Caller};
use ctx_cli::parse::{self, Command, Format, Word};
use ctx_protocol::peer::{self, NoLink};
use ctx_protocol::*;
use format::{Ask, Line, failed};
use outbox::{Item, Outbox};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Sentences that run at once beside the server's own.
const MOST_AT_ONCE: usize = 8;
/// How long answers may still take once the viewer has nothing more to say.
const LAST_ANSWERS: Duration = Duration::from_secs(10);

struct View {
    /// The account whose tabs these are; `None`: this one's own.
    of: Option<String>,
    out: Outbox,
    /// The viewer's numbers for the questions the server has yet to answer, by the server's.
    asked: Mutex<HashMap<u64, u64>>,
    /// Sentences running here.
    running: AtomicUsize,
}

/// Run until the viewer closes its end, or the server is gone.
pub fn run(of: Option<String>, start: bool, sentence: &str) -> i32 {
    let opened = match &of {
        Some(name) => Connection::open_of(name, ClientKind::App, start),
        None => Connection::open_own(ClientKind::App, start),
    };
    let conn = match opened {
        Ok(c) => c,
        Err(NoServer(message)) => {
            write(&ended(reason(of.as_deref()), &message));
            return 2;
        }
    };
    note(of.as_deref(), sentence);
    let account = conn.of.clone().or_else(|| peer::account_of(peer::own_uid()));
    let hello = json!({
        "format": format::FORMAT,
        "ctx": VERSION,
        "protocol": PROTOCOL_VERSION,
        "account": account.as_ref().map(|a| &a.name),
        "uid": account.as_ref().map_or(peer::own_uid(), |a| a.uid),
    });
    write(&format::line("hello", &hello));

    let view = Arc::new(View {
        of: conn.of.as_ref().map(|a| a.name.clone()),
        out: Outbox::default(),
        asked: Mutex::default(),
        running: AtomicUsize::new(0),
    });
    // A server that stops reading must not keep the viewer's lines waiting here for ever.
    let _ = conn.stream.set_write_timeout(Some(Duration::from_secs(5)));
    let (Ok(from), Ok(to), Ok(hands)) = (conn.stream.try_clone(), conn.stream.try_clone(), conn.stream.try_clone())
    else {
        write(&ended("failed", "Too many open files."));
        return 2;
    };
    let code = Arc::new(AtomicUsize::new(0));
    std::thread::spawn({
        let (view, code) = (view.clone(), code.clone());
        move || {
            let hands = Hands { from: view.of.clone(), to: hands };
            let why = view.read_server(from, &hands);
            code.store(2, Ordering::Relaxed);
            view.out.put(Item::Answer(ended("lost", &why)));
            view.out.close();
        }
    });
    std::thread::spawn({
        let view = view.clone();
        move || {
            view.clone().read_viewer(to);
            let start = Instant::now();
            while !view.answered() && start.elapsed() < LAST_ANSWERS {
                std::thread::sleep(Duration::from_millis(5));
            }
            view.out.close();
        }
    });
    while let Some(lines) = view.out.next() {
        if !write(&lines) {
            break;
        }
    }
    code.load(Ordering::Relaxed) as i32
}

fn write(line: &[u8]) -> bool {
    let mut out = std::io::stdout().lock();
    out.write_all(line).and_then(|_| out.flush()).is_ok()
}

fn ended(reason: &str, message: &str) -> Vec<u8> {
    format::line("ended", &json!({ "reason": reason, "message": message }))
}

/// Which kind of trouble there is with the server, for a viewer that acts on it.
fn reason(of: Option<&str>) -> &'static str {
    let account = of.and_then(peer::account_named).filter(|a| a.uid != peer::own_uid());
    match (of, account) {
        (Some(_), Some(a)) => match peer::connect(&a) {
            Err(NoLink::NotRunning) => "not_running",
            Err(NoLink::Denied) => "denied",
            _ => "failed",
        },
        (Some(name), None) if peer::account_named(name).is_none() => "failed",
        _ => match client::running() {
            None => "not_running",
            Some(r) if r.protocol < PROTOCOL_VERSION => "older_server",
            Some(r) if r.protocol > PROTOCOL_VERSION => "newer_server",
            Some(_) => "failed",
        },
    }
}

/// A viewer's own requests aren't in the activity log (it's the person at the keyboard), but that
/// one started, and what started it, is.
fn note(of: Option<&str>, sentence: &str) {
    let conn = match of {
        Some(name) => Connection::open_of(name, ClientKind::Cli, false),
        None => Connection::open_quiet(),
    };
    if let Ok(mut c) = conn {
        let _ = c.stream.set_read_timeout(Some(peer::ANSWER_WITHIN));
        let _ = c.request(&Envelope { sentence: sentence.into(), request: Request::ListTabs });
    }
}

impl View {
    fn answer(&self, id: Option<u64>, a: Result<Value, Value>) {
        self.out.put(Item::Answer(format::reply(id, a)));
    }

    fn answered(&self) -> bool {
        self.running.load(Ordering::Acquire) == 0 && self.asked.lock().is_ok_and(|a| a.is_empty())
    }

    /// Everything the server sends, until it's gone; why it is.
    fn read_server(&self, from: UnixStream, hands: &Hands) -> String {
        let end = from.try_clone();
        let mut reader = peer::Reader::new(from);
        let why = loop {
            let m = match reader.message::<StreamOut>() {
                Ok(Some(m)) => m,
                Ok(None) => break "The ctx server closed the connection.".to_string(),
                Err(e) => break format!("Lost the connection to the ctx server: {e}."),
            };
            let m = match &self.of {
                Some(name) => match theirs::checked(m, name) {
                    Ok(m) => m,
                    Err(e) => break e,
                },
                None => m,
            };
            match m {
                StreamOut::Screen(u) => self.out.put(Item::Screen(u)),
                StreamOut::TabsChanged(l) => self.out.put(Item::Tabs(l)),
                StreamOut::Reply { id, response } => {
                    if let Ok(mut asked) = self.asked.lock()
                        && let Some(&theirs) = asked.get(&id)
                    {
                        // Off the list only once it's in the outbox, so it's never in neither.
                        self.answer(Some(theirs), format::answer(&response));
                        asked.remove(&id);
                    }
                }
                StreamOut::Show { tab } => self.out.put(Item::News(format::line("show", &json!({ "tab": tab })))),
                StreamOut::Clipboard { tab, text } => {
                    self.out.put(Item::News(format::line("clipboard", &json!({ "tab": tab, "text": text }))));
                }
                StreamOut::Activity(e) => self.out.put(Item::News(format::line("activity", &e))),
                StreamOut::Hand { id, what } => {
                    let file = matches!(what, Handed::File { .. }).then(|| reader.take_fd()).flatten();
                    hands.take(id, what, file);
                }
                StreamOut::Bytes(_) | StreamOut::Ended { .. } => {}
            }
        };
        if let Ok(s) = end {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        why
    }

    /// Everything the viewer asks, until it closes its end.
    fn read_viewer(self: Arc<View>, mut to: UnixStream) {
        // With no tabs to watch, this brings the list of them.
        let _ = send(&mut to, 0, "", Request::Subscribe { tabs: Vec::new() });
        let mut next = 1;
        let mut text = Vec::new();
        let mut input = std::io::stdin().lock();
        loop {
            text.clear();
            if !input.read_until(b'\n', &mut text).is_ok_and(|n| n > 0) {
                return;
            }
            if text.trim_ascii().is_empty() {
                continue;
            }
            let Line { id, ask } = match serde_json::from_slice(&text) {
                Ok(l) => l,
                Err(e) => {
                    let id = serde_json::from_slice::<Value>(&text).ok().and_then(|v| v.get("id")?.as_u64());
                    self.answer(id, Err(failed(format!("That line can't be read: {e}."))));
                    continue;
                }
            };
            self.out.wait_for_room();
            let (sentence, request) = match ask.request() {
                Ok(r) => (String::new(), r),
                Err(Ask::Sentence(words)) => match self.sentence(id, words.into_iter().map(Word::from).collect()) {
                    Some(s) => s,
                    None => continue,
                },
                Err(_) => {
                    self.aside(id, || Ok(accounts()));
                    continue;
                }
            };
            // 0: an answer nobody waits for.
            let number = if id.is_some() { next } else { 0 };
            if let Some(id) = id {
                next += 1;
                if let Ok(mut a) = self.asked.lock() {
                    a.insert(number, id);
                }
            }
            if send(&mut to, number, &sentence, request).is_err() {
                // Perhaps half a message went out: nothing after it would be understood. (The
                // thread that reads notices, and says the server is gone.)
                let _ = to.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    /// What a sentence asks of the server. One that isn't for the server is answered here.
    fn sentence(self: &Arc<View>, id: Option<u64>, words: Vec<Word>) -> Option<(String, Request)> {
        let mut s = match parse::parse_words(&words, &exec::context()) {
            Ok(s) => s,
            Err(e) => {
                let v = json!({ "error": "not_a_valid_command", "message": e.message, "suggestion": e.suggestion });
                self.answer(id, Err(v));
                return None;
            }
        };
        let no = match &s.command {
            Command::Server(Request::Run { command, .. }) if command.is_empty() => "Which command?",
            Command::Server(_) => {
                let Command::Server(r) = s.command else { unreachable!() };
                return Some((s.canonical, r));
            }
            Command::View { .. } | Command::Attach { .. } | Command::Mcp | Command::RunServer => {
                "A viewer can't ask for that; run it by itself."
            }
            _ if self.of.is_some() => "Only sentences about this account's tabs can be asked here.",
            _ => {
                s.format = Format::Json;
                self.aside(id, move || {
                    let o = exec::execute(s, Caller::Mcp);
                    let v = serde_json::from_str(&o.stdout).unwrap_or_else(|_| json!({ "message": o.stdout.trim() }));
                    match o.code {
                        0 => Ok(v),
                        _ if v.get("error").is_some() => Err(v),
                        _ => Err(failed(o.stderr.trim())),
                    }
                });
                return None;
            }
        };
        self.answer(id, Err(failed(no)));
        None
    }

    /// Find an answer on a thread of its own: what is typed meanwhile goes on.
    fn aside(self: &Arc<View>, id: Option<u64>, find: impl FnOnce() -> Result<Value, Value> + Send + 'static) {
        while self.running.load(Ordering::Acquire) >= MOST_AT_ONCE {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.running.fetch_add(1, Ordering::AcqRel);
        let view = self.clone();
        std::thread::spawn(move || {
            let a = find();
            if id.is_some() {
                view.answer(id, a);
            }
            view.running.fetch_sub(1, Ordering::AcqRel);
        });
    }
}

fn send(to: &mut UnixStream, id: u64, sentence: &str, request: Request) -> std::io::Result<()> {
    write_message(to, &StreamIn::Request { id, envelope: Envelope { sentence: sentence.into(), request } })
}

/// The other accounts whose servers this one may use, and whether each runs.
fn accounts() -> Value {
    let all: Vec<Value> = peer::reachable()
        .iter()
        .map(|a| json!({ "name": a.name, "uid": a.uid, "running": peer::connect(a).is_ok() }))
        .collect();
    json!({ "accounts": all })
}
