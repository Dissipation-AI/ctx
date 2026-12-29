//! The installed pieces of ctx, the build each one is, and whether they work together.

use crate::client;
use ctx_fence::helper::HELPER_VERSION;
use ctx_protocol::config::Paths;
use ctx_protocol::{COMMIT, PROTOCOL_VERSION, VERSION};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Where the installed pieces are. `CTX_UPDATE_ROOT` puts them all under one folder (tests).
pub struct Places {
    pub ctx: PathBuf,
    pub launch: PathBuf,
    /// The same tabs in a terminal (the ctx-tui repository).
    pub tui: PathBuf,
    pub claude_skills: PathBuf,
    pub codex_skills: PathBuf,
    pub brew_path: PathBuf,
    /// ctx-fence, the accounts tool, on a Mac: the command, its root helper, and what has launchd
    /// start that. (On Linux it's a package, which updates it.)
    pub fence: PathBuf,
    pub helper: PathBuf,
    pub helper_service: PathBuf,
    /// Root's notes about the installed set: the receipt, the journal, the log, the lock.
    pub state: PathBuf,
    root: Option<PathBuf>,
}

pub fn test_root() -> Option<PathBuf> {
    std::env::var_os("CTX_UPDATE_ROOT").filter(|r| !r.is_empty()).map(PathBuf::from)
}

impl Places {
    pub fn new() -> Places {
        let root = test_root();
        let at = |p: &str| match &root {
            Some(r) => r.join(p.trim_start_matches('/')),
            None => PathBuf::from(p),
        };
        let mac = cfg!(target_os = "macos");
        Places {
            ctx: at("/usr/local/bin/ctx"),
            launch: at("/usr/local/bin/ctx-launch"),
            tui: at("/usr/local/bin/ctx-tui"),
            claude_skills: at(if mac {
                "/Library/Application Support/ClaudeCode/.claude/skills"
            } else {
                "/etc/claude-code/.claude/skills"
            }),
            codex_skills: at("/etc/codex/skills"),
            brew_path: at("/etc/paths.d/ctx-homebrew"),
            fence: at("/usr/local/bin/ctx-fence"),
            helper: at("/Library/PrivilegedHelperTools/ctx-fence"),
            helper_service: at("/Library/LaunchDaemons/com.ctx-fence.helper.plist"),
            state: at(if mac { "/Library/Application Support/ctx" } else { "/var/lib/ctx" }),
            root,
        }
    }

    /// The installed CTX.app: the one that registered the server, else the usual places.
    /// `home` is the owner's.
    pub fn app(&self, home: &Path) -> Option<PathBuf> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        if let Some(r) = &self.root {
            return Some(r.join("Applications/CTX.app")).filter(|a| a.is_dir());
        }
        let registered = std::fs::read_to_string(home.join("Library/Application Support/ctx/server-registration"))
            .ok()
            .and_then(|s| s.lines().next().map(PathBuf::from));
        registered
            .into_iter()
            .chain([PathBuf::from("/Applications/CTX.app"), home.join("Applications/CTX.app")])
            .find(|a| a.join("Contents/MacOS/CTX").is_file())
    }

    /// ctx is installed as a file of its own (not a link into CTX.app, which moves with the app).
    pub fn has_ctx(&self) -> bool {
        self.ctx.exists() && !self.ctx.is_symlink()
    }

    pub fn receipt(&self) -> PathBuf {
        self.state.join("installed.json")
    }
    pub fn journal(&self) -> PathBuf {
        self.state.join("update-journal.json")
    }
}

/// The commits a set is built from.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Commits {
    pub ctx: String,
    #[serde(default)]
    pub ctx_app: Option<String>,
    #[serde(default)]
    pub bro: Option<String>,
    #[serde(default)]
    pub ctx_tui: Option<String>,
}

/// What a program says about itself with `--version`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Build {
    /// `0.1.0+7797c961665c`: the program's own version and commit.
    pub version: String,
    /// The ctx commit it was built with (its own, for ctx).
    pub ctx: String,
    pub protocol: u32,
    pub helper: Option<u32>,
}

impl Build {
    pub fn commit(&self) -> &str {
        self.version.split_once('+').map_or("", |v| v.1)
    }
}

/// `ctx --version`.
pub fn version_line() -> String {
    format!("ctx {VERSION} (ctx {COMMIT}, protocol {PROTOCOL_VERSION}, helper {HELPER_VERSION})")
}

/// Read a `--version` line: `CTX 0.1.0+c688f19 (ctx 7797c96, protocol 13)`.
pub fn parse_version(line: &str) -> Option<Build> {
    let (name, rest) = line.trim().split_once(" (")?;
    let mut b = Build { version: name.split_whitespace().nth(1)?.into(), ..Build::default() };
    for part in rest.trim_end_matches(')').split(", ") {
        match part.split_once(' ')? {
            ("ctx", c) => b.ctx = c.into(),
            ("protocol", n) => b.protocol = n.parse().ok()?,
            ("helper", n) => b.helper = n.parse().ok(),
            _ => {}
        }
    }
    (b.protocol > 0).then_some(b)
}

/// Run `program --version`; None when it doesn't answer (a build from before `--version`).
pub fn build_of(program: &Path) -> Option<Build> {
    let mut child = Command::new(program)
        .arg("--version")
        // An older ctx reads it as a sentence, and would ask a language model what was meant.
        .env("CTX_ASSIST", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let start = Instant::now();
    while child.try_wait().ok()?.is_none() {
        if start.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    parse_version(&String::from_utf8_lossy(&child.wait_with_output().ok()?.stdout))
}

pub fn app_program(app: &Path) -> PathBuf {
    app.join("Contents/MacOS/CTX")
}

/// What runs now, as the owner of the server sees it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Running {
    pub server_version: Option<String>,
    pub server_protocol: Option<u32>,
    pub busy: Vec<u64>,
    pub helper: Option<u32>,
}

pub fn running() -> Running {
    let s = client::running();
    Running {
        server_version: s.as_ref().map(|s| s.version.clone()),
        server_protocol: s.as_ref().map(|s| s.protocol),
        busy: s.map(|s| s.busy).unwrap_or_default(),
        // A trial set of pieces (tests) has nothing to do with the helper installed here.
        helper: if test_root().is_none() { ctx_fence::helper::version() } else { None },
    }
}

/// One line of `ctx status`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Piece {
    pub piece: &'static str,
    /// None: it's from before builds said what they are, or it didn't answer.
    pub version: Option<String>,
    pub protocol: Option<u32>,
    /// Where it is, for the pieces that are files.
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Installed {
    pub pieces: Vec<Piece>,
    /// Every piece works with every other; None when a piece is too old to say what it is.
    pub match_each_other: Option<bool>,
    /// What's wrong, or worth knowing, and the command that fixes it.
    pub advice: Option<String>,
}

const UPDATE: &str = "Run this in a terminal: sudo ctx update";

/// What `ctx status` says about the installed pieces.
pub fn installed(places: &Places, home: &Path) -> Installed {
    let me = std::env::current_exe().and_then(|p| p.canonicalize()).ok();
    let mine = Build { version: VERSION.into(), ctx: COMMIT.into(), protocol: PROTOCOL_VERSION, helper: None };
    let mut pieces = Vec::new();
    // (what to call it, its ctx commit, its protocol)
    let mut files: Vec<(&str, Option<Build>)> = Vec::new();
    let mut file = |name: &'static str, program: &Path, shown: &Path| {
        let build = if program.canonicalize().ok() == me { Some(mine.clone()) } else { build_of(program) };
        pieces.push(Piece {
            piece: name,
            version: build.as_ref().map(|b| b.version.clone()),
            protocol: build.as_ref().map(|b| b.protocol),
            path: Some(shown.display().to_string()),
        });
        files.push((name, build));
    };
    if places.ctx.is_file() {
        file("ctx", &places.ctx, &places.ctx);
    }
    if let Some(app) = places.app(home) {
        file("CTX.app", &app_program(&app), &app);
    }
    if places.tui.is_file() {
        file("ctx-tui", &places.tui, &places.tui);
    }
    let run = running();
    if run.server_protocol.is_some() {
        pieces.push(Piece {
            piece: "server",
            version: run.server_version.clone(),
            protocol: run.server_protocol,
            path: None,
        });
    }
    if places.helper.is_file() {
        pieces.push(Piece {
            piece: "ctx-fence",
            version: run.helper.map(|v| format!("helper {v}")),
            protocol: None,
            path: Some(places.helper.display().to_string()),
        });
    }
    let advice = advice(&files, &run, places.journal().exists());
    Installed { pieces, match_each_other: advice.as_ref().map_or(Some(true), |a| a.0), advice: advice.map(|a| a.1) }
}

/// (whether the pieces work together, if that's known; what to say). None when all is well.
fn advice(files: &[(&str, Option<Build>)], run: &Running, interrupted: bool) -> Option<(Option<bool>, String)> {
    if interrupted {
        return Some((Some(false), format!("An update was cut off part way. {UPDATE}")));
    }
    let builds: Vec<(&str, &Build)> = files.iter().filter_map(|(n, b)| Some((*n, b.as_ref()?))).collect();
    let Some((first, b0)) = builds.first() else {
        return (!files.is_empty()).then(|| {
            (
                None,
                format!("Can't tell whether they match: they're from before ctx could say which build it is. {UPDATE}"),
            )
        });
    };
    if let Some((name, b)) = builds.iter().find(|b| b.1.protocol != b0.protocol) {
        return Some((
            Some(false),
            format!(
                "{first} speaks protocol {} and {name} speaks {}, so they don't work together. {UPDATE}",
                b0.protocol, b.protocol
            ),
        ));
    }
    if let Some(p) = run.server_protocol.filter(|p| *p != b0.protocol) {
        let fix = if p < b0.protocol {
            "Restart it (this stops what's running in the tabs; they come back): ctx restart server"
        } else {
            UPDATE
        };
        return Some((
            Some(false),
            format!(
                "The running server speaks protocol {p} and the installed ctx speaks {}, so they don't work together. {fix}",
                b0.protocol
            ),
        ));
    }
    if let Some(h) = run.helper.filter(|h| b0.helper.unwrap_or(HELPER_VERSION) != *h) {
        return Some((
            Some(false),
            format!(
                "The root helper is version {h} and the installed ctx needs {}. {UPDATE}",
                b0.helper.unwrap_or(HELPER_VERSION)
            ),
        ));
    }
    let unknown: Vec<&str> = files.iter().filter(|f| f.1.is_none()).map(|f| f.0).collect();
    if !unknown.is_empty() {
        let (are, s) = if unknown.len() == 1 { ("is", "it is") } else { ("are", "they are") };
        return Some((
            None,
            format!(
                "Can't tell whether they match: {} {are} from before ctx could say which build {s}. {UPDATE}",
                unknown.join(" and ")
            ),
        ));
    }
    if let Some((name, _)) = builds.iter().find(|b| b.1.ctx != b0.ctx) {
        return Some((
            Some(true),
            format!("{first} and {name} are different builds that work together. To put them on one: sudo ctx update"),
        ));
    }
    let server = run.server_version.as_deref().and_then(|v| v.split_once('+')).map(|v| v.1);
    if run.server_protocol.is_some() && server != Some(b0.ctx.as_str()) {
        return Some((
            Some(true),
            "The running server is another build, which works with the installed ctx. It moves to the installed one when it next restarts: ctx restart server".into(),
        ));
    }
    None
}

/// The lines `ctx status` adds.
pub fn lines(i: &Installed) -> Vec<String> {
    let mut out = vec!["installed:".to_string()];
    for p in &i.pieces {
        let mut l = format!("  {}: {}", p.piece, p.version.as_deref().unwrap_or("unknown version"));
        if let Some(n) = p.protocol {
            l.push_str(&format!(", protocol {n}"));
        }
        if let Some(at) = &p.path {
            l.push_str(&format!(" ({at})"));
        }
        out.push(l);
    }
    match &i.advice {
        Some(a) if i.match_each_other != Some(false) => out.push(format!("  {a}")),
        Some(a) => out.push(format!("  THEY DON'T MATCH. {a}")),
        None => out.push("  They match.".into()),
    }
    out
}

/// Whether this `ctx` is the computer's own, so its installed pieces belong in `ctx status` (a
/// trial server under `CTX_HOME` has none).
pub fn applies() -> bool {
    test_root().is_some() || !Paths::is_custom()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(ctx: &str, protocol: u32) -> Option<Build> {
        Some(Build { version: format!("0.1.0+{ctx}"), ctx: ctx.into(), protocol, helper: Some(HELPER_VERSION) })
    }
    fn server(ctx: &str, protocol: u32) -> Running {
        Running {
            server_version: Some(format!("0.1.0+{ctx}")),
            server_protocol: Some(protocol),
            busy: vec![],
            helper: Some(HELPER_VERSION),
        }
    }

    #[test]
    fn version_lines_read_back() {
        let me = parse_version(&version_line()).unwrap();
        assert_eq!((me.protocol, me.helper, me.commit()), (PROTOCOL_VERSION, Some(HELPER_VERSION), COMMIT));
        let app = parse_version("CTX 0.1.0+c688f19 (ctx 7797c96, protocol 13)\n").unwrap();
        assert_eq!((app.commit(), app.ctx.as_str(), app.protocol), ("c688f19", "7797c96", 13));
        assert_eq!(parse_version("CTX 0.1.0"), None);
        assert_eq!(parse_version("\"--version\" isn't a ctx verb."), None);
    }

    #[test]
    fn matching_pieces_need_nothing() {
        assert_eq!(advice(&[("ctx", b("a", 13)), ("CTX.app", b("a", 13))], &server("a", 13), false), None);
        assert_eq!(advice(&[("ctx", b("a", 13))], &Running::default(), false), None);
    }

    #[test]
    fn mismatches_say_what_to_run() {
        let said = |files: &[(&str, Option<Build>)], run: &Running| advice(files, run, false).unwrap();
        // What happened on 2026-12-27: the command line was behind the app and its server.
        let (ok, a) = said(&[("ctx", b("a", 12)), ("CTX.app", b("b", 13))], &server("b", 13));
        assert!(ok == Some(false) && a.contains("sudo ctx update"), "{a}");
        let (ok, a) = said(&[("ctx", b("a", 12))], &server("b", 13));
        assert!(ok == Some(false) && a.contains("sudo ctx update"), "{a}");
        // Only the server is behind: a restart is enough.
        let (ok, a) = said(&[("ctx", b("b", 14)), ("CTX.app", b("b", 14))], &server("a", 13));
        assert!(ok == Some(false) && a.ends_with("ctx restart server"), "{a}");
        let old_helper = Running { helper: Some(3), ..server("a", 13) };
        let (ok, a) = said(&[("ctx", b("a", 13))], &old_helper);
        assert!(ok == Some(false) && a.contains("helper is version 3"), "{a}");
        // One that can't say what it is proves nothing, unless the others already don't match.
        let (ok, a) = said(&[("ctx", None), ("CTX.app", b("a", 13))], &server("a", 13));
        assert!(ok.is_none() && a.contains("Can't tell") && a.contains("sudo ctx update"), "{a}");
        assert!(said(&[("ctx", None), ("CTX.app", None)], &server("a", 13)).0.is_none());
        assert_eq!(said(&[("ctx", None), ("CTX.app", b("a", 14))], &server("a", 13)).0, Some(false));
        // Different builds of one protocol work together.
        assert!(said(&[("ctx", b("a", 13)), ("CTX.app", b("b", 13))], &server("b", 13)).0 == Some(true));
        assert!(said(&[("ctx", b("b", 13))], &server("a", 13)).0 == Some(true));
        assert_eq!(advice(&[("ctx", b("a", 13))], &server("a", 13), true).unwrap().0, Some(false));
    }
}
