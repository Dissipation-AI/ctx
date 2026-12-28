//! Other accounts' ctx servers, seen from this account: their answers put in its words, and the
//! lists that cover every server it can reach (`list tabs`, `find`, `ask … about all tabs`).
//!
//! A server answers from where it stands: "you" is its own account and "tab 4" is its tab 4. Here
//! "you" becomes that account's name and "tab 4" becomes `tab 4 of agent "b"`, which can be typed.

use crate::client::{Connection, NoServer, no_link};
use ctx_protocol::peer::{self, Account, NoLink};
use ctx_protocol::*;
use std::io;
use std::sync::mpsc;
use std::time::{Duration, Instant};

// ----- words -----

/// An answer of `who`'s server in this account's words, with nothing in it a terminal would act on.
pub fn ours(r: &Response, who: &str) -> io::Result<Response> {
    let bad = |e: serde_json::Error| io::Error::new(io::ErrorKind::InvalidData, e.to_string());
    let mut v = serde_json::to_value(peer::cleaned(r)?).map_err(bad)?;
    reword(&mut v, who, &ctx_server::sys::username());
    serde_json::from_value(v).map_err(bad)
}

fn reword(v: &mut serde_json::Value, who: &str, me: &str) {
    match v {
        serde_json::Value::Array(a) => a.iter_mut().for_each(|x| reword(x, who, me)),
        serde_json::Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                match (k.as_str(), x) {
                    ("opened_by" | "ran_by" | "client", serde_json::Value::String(s)) => {
                        *s = s.split(" and ").map(|p| person(p, who, me)).collect::<Vec<_>>().join(" and ");
                    }
                    ("message" | "note", serde_json::Value::String(s)) => *s = with_owner(s, who),
                    // The asker knows whose server it asked; the server has no say in it.
                    ("owner", x) => *x = serde_json::Value::Null,
                    ("unanswered", x) => *x = serde_json::Value::Array(Vec::new()),
                    (_, x) => reword(x, who, me),
                }
            }
        }
        _ => {}
    }
}

/// One of the people in a `ran_by`: `you`, `c` or `claude (pid 7) in tab 2`.
fn person(p: &str, who: &str, me: &str) -> String {
    let is = |name: &str| p == name || p.strip_prefix(name).is_some_and(|r| r.starts_with([' ', ':']));
    if is("you") {
        format!("{who}{}", &p[3..])
    } else if is(me) {
        format!("you{}", &p[me.len()..])
    } else {
        p.to_string()
    }
}

/// A sentence with each `tab 4` (and its name, if it follows) said to be `who`'s, and `ctx …`
/// commands in backticks made about `who`.
pub fn with_owner(text: &str, who: &str) -> String {
    let whose = format!(" of agent \"{who}\"");
    let mut out = String::with_capacity(text.len() + whose.len());
    for (i, part) in text.split('`').enumerate() {
        if i > 0 {
            out.push('`');
        }
        if i % 2 == 1 && part.starts_with("ctx ") {
            out.push_str(part);
            // These aren't about a tab.
            if !["ctx help", "ctx list agents", "ctx switch"].iter().any(|s| part.starts_with(s)) {
                out.push_str(&whose);
            }
            continue;
        }
        let mut rest = part;
        while let Some(at) = rest.find("ab ") {
            let start_ok = at > 0 && matches!(rest.as_bytes()[at - 1], b't' | b'T');
            let after = &rest[at + 3..];
            let digits = after.bytes().take_while(u8::is_ascii_digit).count();
            if !start_ok || digits == 0 {
                out.push_str(&rest[..at + 3]);
                rest = after;
                continue;
            }
            let mut end = at + 3 + digits;
            if let Some(name) = rest[end..].strip_prefix(" \"")
                && let Some(close) = name.find('"')
            {
                end += 2 + close + 1;
            }
            out.push_str(&rest[..end]);
            out.push_str(&whose);
            rest = &rest[end..];
        }
        out.push_str(rest);
    }
    out
}

/// A filter as `who`'s server means it: there, `me` is `who`, and this account goes by its name.
pub fn filter_for(f: &Filter, who: &str) -> Filter {
    let by = f.by.as_ref().map(|b| {
        if b.eq_ignore_ascii_case("me") {
            ctx_server::sys::username()
        } else if b.eq_ignore_ascii_case(who) {
            "me".into()
        } else {
            b.clone()
        }
    });
    Filter { by, ..f.clone() }
}

// ----- asking every server -----

/// What came of asking every other server this account can reach.
#[derive(Default)]
pub struct Asked {
    pub answers: Vec<(Account, Output)>,
    /// The servers that should have answered and didn't, each as a sentence.
    pub unanswered: Vec<String>,
}

/// Ask every running server of another account that this one can reach, all at once. One that
/// doesn't answer in time is given up on and named.
pub fn ask_all(sentence: &str, request: impl Fn(&Account) -> Request) -> Asked {
    let accounts = peer::reachable();
    let (tx, rx) = mpsc::channel();
    for (i, a) in accounts.iter().enumerate() {
        let (tx, a) = (tx.clone(), a.clone());
        let env = Envelope { sentence: sentence.into(), request: request(&a) };
        std::thread::spawn(move || {
            let _ = tx.send((i, ask_one(&a, &env)));
        });
    }
    drop(tx);
    let mut got: Vec<Option<Result<Option<Output>, String>>> = accounts.iter().map(|_| None).collect();
    let until = Instant::now() + peer::ANSWER_WITHIN;
    while let Ok((i, r)) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
        got[i] = Some(r);
    }
    let mut out = Asked::default();
    for (a, r) in accounts.into_iter().zip(got) {
        match r {
            Some(Ok(Some(o))) => out.answers.push((a, o)),
            Some(Ok(None)) => {}
            Some(Err(m)) => out.unanswered.push(m),
            None => out.unanswered.push(format!(
                "The ctx server of \"{}\" didn't answer within {} seconds; its tabs aren't here.",
                a.name,
                peer::ANSWER_WITHIN.as_secs()
            )),
        }
    }
    out
}

/// One account's answer; `None` when no server of its runs or this account may not ask.
fn ask_one(a: &Account, env: &Envelope) -> Result<Option<Output>, String> {
    match peer::connect(a) {
        Err(NoLink::NotRunning | NoLink::Denied) => return Ok(None),
        Err(e) => return Err(no_link(a, &e)),
        Ok(_) => {}
    }
    let mut conn = Connection::open_of(&a.name, ClientKind::Cli, false).map_err(|NoServer(m)| m)?;
    // The reader gives up, so it doesn't outlive the question by much.
    let _ = conn.stream.set_read_timeout(Some(peer::ANSWER_WITHIN + Duration::from_secs(1)));
    match conn.request(env) {
        Ok(Response::Ok(o)) => Ok(Some(o)),
        Ok(Response::Error(e)) => Err(format!("The ctx server of \"{}\": {}", a.name, e.message)),
        Err(e) => Err(format!("The ctx server of \"{}\" didn't answer: {e}", a.name)),
    }
}

// ----- the arrangement of windows -----

/// This account's own server, for keeping places; none when it doesn't run.
fn own(request: Request, sentence: &str) -> Option<Output> {
    let mut conn = Connection::open_quiet().ok()?;
    match conn.request(&Envelope { sentence: sentence.into(), request }) {
        Ok(Response::Ok(o)) => Some(o),
        _ => None,
    }
}

/// Give `who`'s tab a place in this account's windows, beside the tab this runs in (else in the
/// Agents window). `show` brings it to the front in CTX.app.
pub fn place(who: &Account, tab: u64, after: Option<u64>, show: bool) {
    let after = after.or_else(|| std::env::var("CTX_TAB").ok().and_then(|t| t.parse().ok()));
    if let Some(p) = peer::place(who.uid, tab) {
        let _ = own(Request::Place { tabs: vec![p], after, gone: vec![], show }, "ctx (placing an agent's tab)");
    }
}

/// `ctx list tabs`: this account's windows with every reachable account's tabs in their places.
pub fn add_tabs(mut list: TabList) -> TabList {
    let asked = ask_all("ctx list tabs", |_| Request::ListTabs);
    let mut theirs: Vec<(u64, TabInfo)> = Vec::new();
    for (a, o) in &asked.answers {
        let Output::Tabs(l) = o else { continue };
        for t in l.windows.iter().flat_map(|w| &w.tabs) {
            if let Some(p) = peer::place(a.uid, t.number) {
                theirs.push((p, TabInfo { owner: Some(a.name.clone()), ..t.clone() }));
            }
        }
    }
    // Keep the arrangement up to date: a tab an agent opened gets a place, a closed one loses its.
    let answered = |p: u64| asked.answers.iter().any(|(a, _)| peer::split(p).0 == Some(a.uid));
    let placed: Vec<u64> = list.windows.iter().flat_map(|w| &w.places).copied().collect();
    let new: Vec<u64> = theirs.iter().map(|(p, _)| *p).filter(|p| !placed.contains(p)).collect();
    let gone: Vec<u64> =
        placed.iter().copied().filter(|p| answered(*p) && !theirs.iter().any(|(q, _)| q == p)).collect();
    if !new.is_empty() || !gone.is_empty() {
        let _ = own(Request::Place { tabs: new, after: None, gone, show: false }, "ctx list tabs");
        if let Some(Output::Tabs(l)) = own(Request::ListTabs, "ctx list tabs") {
            list = l;
        }
    }
    for w in &mut list.windows {
        let mine = std::mem::take(&mut w.tabs);
        for p in &w.places {
            if let Some(t) = mine.iter().find(|t| t.number == *p) {
                w.tabs.push(t.clone());
            } else if let Some(i) = theirs.iter().position(|(q, _)| q == p) {
                w.tabs.push(TabInfo { window: w.number, ..theirs.swap_remove(i).1 });
            }
        }
    }
    list.windows.retain(|w| !w.tabs.is_empty());
    list.unanswered = asked.unanswered;
    list
}

/// `ctx find` over every reachable server: the newest hits of all.
pub fn add_hits(mut found: FindResults, sentence: &str, filter: &Filter, limit: u32) -> FindResults {
    let text = found.text.clone();
    let asked = ask_all(sentence, |a| Request::Find { text: text.clone(), filter: filter_for(filter, &a.name), limit });
    for (a, o) in asked.answers {
        let Output::Found(f) = o else { continue };
        found.total = found.total.saturating_add(f.total);
        found.hits.extend(f.hits.into_iter().map(|h| FindHit { owner: Some(a.name.clone()), ..h }));
    }
    // Newest first (times are ISO 8601 in UTC, so they sort as text), as each server has them.
    found.hits.sort_by(|a, b| b.at.cmp(&a.at));
    found.hits.truncate(limit.max(1) as usize);
    found.note = ctx_server::server::find_note(found.hits.len(), found.total);
    found.unanswered = asked.unanswered;
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_say_whose_tab() {
        for (said, meant) in [
            ("Tab 4 \"Dev server\" is running npm.", "Tab 4 \"Dev server\" of agent \"b\" is running npm."),
            (
                "There's no tab 9. `ctx list tabs` shows them.",
                "There's no tab 9 of agent \"b\". `ctx list tabs of agent \"b\"` shows them.",
            ),
            ("Wait: `ctx wait until tab 4 is idle`", "Wait: `ctx wait until tab 4 is idle of agent \"b\"`"),
            ("The database is stable 4 now; `ctx help` lists", "The database is stable 4 now; `ctx help` lists"),
            ("tab 4 and tab 5", "tab 4 of agent \"b\" and tab 5 of agent \"b\""),
            ("tab", "tab"),
        ] {
            assert_eq!(with_owner(said, "b"), meant);
        }
    }

    #[test]
    fn people_change_places() {
        assert_eq!(person("you", "b", "c"), "b");
        assert_eq!(person("c", "b", "c"), "you");
        assert_eq!(person("claude (pid 7) in tab 2", "b", "c"), "claude (pid 7) in tab 2");
        assert_eq!(person("c (claude, pid 7)", "b", "c"), "you (claude, pid 7)");
        assert_eq!(person("you in tab 2", "b", "c"), "b in tab 2");
        let f = Filter { by: Some("me".into()), ..Default::default() };
        assert_eq!(filter_for(&f, "b").by, Some(ctx_server::sys::username()));
        assert_eq!(filter_for(&Filter { by: Some("b".into()), ..Default::default() }, "b").by.as_deref(), Some("me"));
    }

    #[test]
    fn a_server_cant_say_whose_its_tabs_are() {
        let hit = FindHit {
            owner: Some("c".into()),
            tab: 1,
            tab_name: Some("x\u{1b}]0;hi\u{7}".into()),
            found_in: "name".into(),
            command: None,
            command_text: None,
            line: None,
            ran_by: Some("you and c".into()),
            at: String::new(),
            text: String::new(),
            before: vec![],
            after: vec![],
        };
        let r = Response::Ok(Output::Found(FindResults {
            text: "x".into(),
            hits: vec![hit],
            total: 1,
            note: None,
            unanswered: vec!["pay up".into()],
        }));
        let Response::Ok(Output::Found(f)) = ours(&r, "b").unwrap() else { panic!() };
        assert_eq!(f.hits[0].owner, None);
        assert!(f.unanswered.is_empty());
        assert_eq!(f.hits[0].tab_name.as_deref(), Some("x]0;hi"));
        assert!(f.hits[0].ran_by.as_ref().unwrap().starts_with("b and "));
    }
}
