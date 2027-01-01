//! `ctx view as json`: the lines docs/view.md promises, and the viewer it shows.

mod common;

use common::Server;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

struct View {
    child: Child,
    to: Option<ChildStdin>,
    from: BufReader<ChildStdout>,
}

impl View {
    fn open(s: &Server) -> View {
        let mut c = Command::new(common::ctx_bin());
        s.envs(&mut c);
        c.args(["view", "as", "json"]).stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = c.spawn().unwrap();
        let from = BufReader::new(child.stdout.take().unwrap());
        View { to: child.stdin.take(), child, from }
    }

    fn ask(&mut self, line: Value) {
        writeln!(self.to.as_mut().unwrap(), "{line}").unwrap();
    }

    fn next(&mut self) -> Option<Value> {
        let mut line = String::new();
        (self.from.read_line(&mut line).unwrap() > 0).then(|| serde_json::from_str(&line).expect("a line of JSON"))
    }

    /// The first line that `f` finds something in.
    fn until<T>(&mut self, mut f: impl FnMut(&Value) -> Option<T>) -> T {
        loop {
            let v = self.next().expect("more lines");
            if let Some(t) = f(&v) {
                return t;
            }
        }
    }

    fn reply(&mut self, id: u64) -> Value {
        self.until(|v| (v["reply"]["id"] == id).then(|| v["reply"].clone()))
    }

    fn shows(&mut self, tab: u64, text: &str) {
        self.until(|v| {
            let s = &v["screen"];
            (s["tab"] == tab && s["changed"].as_array()?.iter().any(|r| row(r).contains(text))).then_some(())
        });
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn row(r: &Value) -> String {
    r["runs"].as_array().unwrap().iter().map(|r| r["text"].as_str().unwrap()).collect()
}

fn quiet_shell(s: &Server) {
    std::fs::write(s.home.join(".zshrc"), "PROMPT='$ '\n").unwrap();
}

/// What's above the screen and on it, joined, is the tab's text: each line once, whatever its size.
#[test]
fn a_taller_screen_takes_its_lines_back_from_the_scrollback() {
    let s = Server::start_shell("taller", "/bin/bash", &[]);
    s.ctx(&["open", "tab", "named", "sized"]).ok();
    let mut v = View::open(&s);
    let tab = v.until(|l| l["tabs"]["windows"][0]["tabs"][0]["number"].as_u64());
    v.ask(json!({ "size": { "tab": tab, "columns": 40, "rows": 9 } }));
    v.ask(json!({ "watch": { "tabs": [tab] } }));
    let long = "x".repeat(90);
    s.ctx(&["run", "in", "sized", &format!("seq 1 50; echo {long}end; seq 51 56")]).ok();
    v.shows(tab, "56");
    for (n, rows) in [9, 10, 12, 11, 30, 10, 17, 24].into_iter().enumerate() {
        v.ask(json!({ "size": { "tab": tab, "columns": 40, "rows": rows } }));
        std::thread::sleep(Duration::from_millis(200));
        // Watched anew, so the whole screen comes.
        v.ask(json!({ "watch": { "tabs": [] } }));
        v.ask(json!({ "watch": { "tabs": [tab] } }));
        let screen = v.until(|l| {
            let c = &l["screen"];
            (c["rows"] == rows && c["changed"].as_array()?.len() == rows).then(|| c.clone())
        });
        let id = 100 + n as u64;
        v.ask(json!({ "id": id, "history": { "tab": tab, "count": 1000 } }));
        let h = v.reply(id)["ok"].clone();
        assert_eq!(h["end"], screen["history_end"]);
        let mut all: String = h["lines"].as_array().unwrap().iter().map(|l| row(l) + "\n").collect();
        let first = row(&screen["changed"][0]);
        // A line that goes on in the first row.
        if first.contains('x') && all.ends_with("x\n") {
            all.pop();
        }
        for r in screen["changed"].as_array().unwrap() {
            all.push_str(&row(r));
            if r["wraps"] != true {
                all.push('\n');
            }
        }
        let read = s.ctx(&["read", "everything", "in", "sized"]).ok().stdout.clone();
        assert!(read.lines().any(|l| *l == format!("{long}end")), "{rows} rows:\n{read}");
        let has: Vec<&str> = all.lines().map(str::trim_end).skip_while(|l| *l != "1").take(57).collect();
        let want: Vec<String> = (1..=50)
            .map(|n| n.to_string())
            .chain([format!("{long}end")])
            .chain((51..=56).map(|n| n.to_string()))
            .collect();
        assert_eq!(has, want, "{rows} rows, {}..{} above:\n{all}", h["from"], h["end"]);
    }
}

#[test]
fn a_viewer_sees_and_drives_tabs() {
    let s = Server::start("view");
    quiet_shell(&s);
    s.ctx(&["open", "tab", "named", "one"]).ok();
    let mut v = View::open(&s);
    let hello = v.next().unwrap();
    assert_eq!(hello["hello"]["format"], 1);
    assert!(hello["hello"]["account"].is_string(), "{hello}");
    let tabs = v.next().unwrap();
    assert_eq!(tabs["tabs"]["windows"][0]["tabs"][0]["name"], "one", "{tabs}");
    assert_eq!(tabs["tabs"]["windows"][0]["places"], json!([1]));

    v.ask(json!({ "watch": { "tabs": [1] } }));
    v.ask(json!({ "size": { "tab": 1, "columns": 70, "rows": 12 } }));
    v.until(|v| (v["screen"]["columns"] == 70 && v["screen"]["rows"] == 12).then_some(()));
    v.ask(json!({ "text": { "tab": 1, "text": "printf '\\e[1;31mred\\e[0m plain%s\\n' '!'" } }));
    v.ask(json!({ "key": { "tab": 1, "key": "enter" } }));
    let red = v.until(|v| {
        let rows = v["screen"]["changed"].as_array()?;
        rows.iter().find(|r| row(r) == "red plain!").cloned()
    });
    assert_eq!(red["runs"][0]["text"], "red");
    assert_eq!(red["runs"][0]["bold"], true);
    assert!(red["runs"][0]["foreground"].is_array() && red["runs"][1].get("foreground").is_none(), "{red}");

    v.ask(json!({ "id": 1, "search": { "tab": 1, "text": "PLAIN!", "limit": 5 } }));
    let found = v.reply(1);
    assert_eq!((&found["ok"]["matches"][0]["start"], &found["ok"]["more"]), (&json!(4), &json!(false)), "{found}");
    v.ask(json!({ "id": 2, "text": { "tab": 1, "text": "seq 100; echo en''d\r" } }));
    v.shows(1, "end");
    v.ask(json!({ "id": 3, "history": { "tab": 1, "count": 1000 } }));
    let h = v.reply(3);
    let lines = h["ok"]["lines"].as_array().unwrap();
    assert!(lines.iter().any(|l| row(l) == "42"), "{h}");
    assert_eq!(h["ok"]["from"], h["ok"]["first"]);

    // Sentences: ctx's own words, and the person's.
    v.ask(json!({ "id": 4, "sentence": ["rename", "tab", "1", "to", { "text": "over there" }] }));
    assert!(v.reply(4)["ok"]["message"].as_str().unwrap().contains("over there"));
    v.ask(json!({ "id": 5, "sentence": ["find", { "text": "in" }, "in", "tab", "1"] }));
    assert_eq!(v.reply(5)["ok"]["text"], "in");
    v.ask(json!({ "id": 6, "sentence": ["list", "settings"] }));
    assert_eq!(v.reply(6)["ok"]["settings"]["shell"], "/bin/zsh");
    v.ask(json!({ "id": 7, "sentence": ["close", "tab", "9"] }));
    assert_eq!(v.reply(7)["error"]["error"], "no_such_tab");
    v.ask(json!({ "id": 8, "sentence": ["colse", "tab", "1"] }));
    assert_eq!(v.reply(8)["error"]["suggestion"], "ctx close tab 1");
    v.ask(json!({ "id": 9, "sentence": ["attach", "to", "tab", "1"] }));
    assert_eq!(v.reply(9)["error"]["error"], "failed");
    v.ask(json!({ "id": 10, "dance": {} }));
    assert_eq!(v.reply(10)["error"]["error"], "failed");
    // Something running isn't stopped without the person.
    v.ask(json!({ "text": { "tab": 1, "text": "sleep 60\r" } }));
    v.until(|v| (v["tabs"]["windows"][0]["tabs"][0]["running"] == "sleep 60").then_some(()));
    v.ask(json!({ "id": 11, "sentence": ["close", "tab", "1"] }));
    assert_eq!(v.reply(11)["error"]["error"], "needs_confirmation");

    // Nothing the viewer did is in the log, but that it started is.
    let log = s.ctx(&["list", "activity", "up", "to", "100"]).stdout;
    assert!(log.contains("ctx view as json") && !log.contains("ctx rename"), "{log}");
    // It ends with its input, once everything is answered.
    v.ask(json!({ "id": 12, "history": { "tab": 1, "count": 1 } }));
    v.to.take();
    v.reply(12);
    while v.next().is_some() {}
    assert!(v.child.wait().unwrap().success());
}

#[test]
fn a_viewer_that_does_not_read_costs_nothing_and_misses_nothing() {
    let s = Server::start("view-slow");
    quiet_shell(&s);
    s.ctx(&["open", "tab", "named", "one"]).ok();
    let mut v = View::open(&s);
    v.ask(json!({ "watch": { "tabs": [1] } }));
    v.shows(1, "$");
    let server = memory(s.pid());
    // Nothing is read while this goes by: 60 MB of text, thousands of screens.
    s.ctx(&["run", "in", "one", "yes 'a line that fills some of the screen, again and again' | head -n 1000000"]).ok();
    s.ctx(&["run", "in", "one", "echo the en''d"]).ok();
    let (view, grown) = (memory(v.child.id()), memory(s.pid()).saturating_sub(server));
    assert!(view < 40, "ctx view takes {view} MB");
    // (The tab's own scrollback takes 8 MB at most; screens nobody read would be hundreds.)
    assert!(grown < 60, "the server grew by {grown} MB");
    let start = Instant::now();
    v.shows(1, "the end");
    assert!(start.elapsed() < Duration::from_secs(2), "it took {:?} to catch up", start.elapsed());
}

/// Resident memory in MB.
fn memory(pid: u32) -> u64 {
    let o = Command::new("ps").args(["-o", "rss=", "-p", &pid.to_string()]).output().unwrap();
    String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().expect("a running process") / 1024
}

#[test]
fn it_says_why_it_ends() {
    let mut s = Server::start("view-ends");
    let mut v = View::open(&s);
    v.until(|v| v.get("tabs").map(|_| ()));
    s.stop();
    assert_eq!(v.until(|v| v.get("ended").cloned())["reason"], "lost");
    assert!(v.next().is_none());
    assert_eq!(v.child.wait().unwrap().code(), Some(2));
    let o = s.ctx(&["view", "without", "starting", "as", "json"]);
    let said: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!((said["ended"]["reason"].as_str(), o.code), (Some("not_running"), 2), "{said}");
    let o = s.ctx(&["view"]);
    assert!(o.code == 1 && o.stderr.contains("ctx view as json"), "{}", o.stderr);
}

#[test]
fn settings_are_read_by_ctx() {
    let s = Server::start("view-settings");
    let settings = |s: &Server| -> Value {
        serde_json::from_str(&s.ctx(&["list", "settings", "as", "json"]).ok().stdout).unwrap()
    };
    let file = s.dir.join("config.toml");
    std::fs::write(&file, "run_max_lines = 7\n[app]\nfont_size = 15\n").unwrap();
    let v = settings(&s);
    assert_eq!(v["file"], file.display().to_string());
    assert_eq!((&v["settings"]["run_max_lines"], &v["settings"]["app"]["font_size"]), (&json!(7), &json!(15)));
    assert_eq!(v["problem"], Value::Null);
    std::fs::write(&file, "run_max_lines = \n").unwrap();
    let v = settings(&s);
    assert!(v["problem"].as_str().unwrap().contains("config.toml"), "{v}");
    assert_eq!(v["settings"]["run_max_lines"], 400);
}

/// Wait until the tab's screen has this in it, whether it's new or not.
fn on_screen(s: &Server, tab: &str, what: &str) {
    let start = Instant::now();
    while !s.ctx(&["read", tab]).stdout.contains(what) {
        assert!(start.elapsed() < Duration::from_secs(10), "{tab}: {}", s.ctx(&["read", tab]).stdout);
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The viewer in docs/view.md, as it's printed there, in a tab of its own.
#[test]
fn the_viewer_in_the_docs_works() {
    let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/view.md")).unwrap();
    let code = doc.split("```python\n").nth(1).unwrap().split("```").next().unwrap();
    assert!(code.lines().count() <= 40, "it's called 40 lines");
    let s = Server::start("view-docs");
    quiet_shell(&s);
    std::fs::write(s.dir.join("viewer.py"), code).unwrap();
    s.ctx(&["open", "tab", "named", "shown"]).ok();
    s.ctx(&["open", "tab", "named", "viewer"]).ok();
    let run =
        format!("PATH={}:$PATH python3 {}/viewer.py 1", common::ctx_bin().parent().unwrap().display(), s.dir.display());
    s.ctx(&["run", "in", "viewer", &run, "without", "waiting"]).ok();
    s.ctx(&["run", "in", "shown", "echo from the other si''de"]).ok();
    on_screen(&s, "viewer", "from the other side");
    // What's typed in the viewer goes to the tab it shows.
    s.ctx(&["type", "echo ty''ped", "into", "viewer", "then", "press", "enter"]).ok();
    on_screen(&s, "shown", "typed");
    s.ctx(&["press", "ctrl-]", "in", "viewer"]).ok();
    on_screen(&s, "viewer", "it keeps running");
}
