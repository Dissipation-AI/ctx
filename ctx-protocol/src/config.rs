//! Where ctx keeps things, and `~/.config/ctx/config.toml`.
//!
//! `CTX_HOME`, when set, puts everything (data, socket, config) under one folder. It's for tests
//! and for trying ctx without touching your real tabs.

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Paths {
    /// `~/Library/Application Support/ctx`: saved tabs, index, activity log, launchers.
    pub data: PathBuf,
    /// `<user temp>/ctx-<uid>`: the socket and the shell-integration shim.
    pub runtime: PathBuf,
    pub config: PathBuf,
}

/// The longest path a Unix socket can have (macOS allows 104 bytes, its end included).
pub const SOCKET_PATH_BYTES: usize = 100;

/// A short, stable name for a path (FNV-1a).
fn path_hash(p: &std::path::Path) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in p.as_os_str().as_encoded_bytes() {
        h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
    }
    h
}

impl Paths {
    /// Held (flock, exclusive) by the one running server for as long as it runs: a client that
    /// can't connect starts a server only when nobody holds it.
    pub fn server_lock(&self) -> PathBuf {
        self.runtime.join("server.lock")
    }

    /// The server's socket. Unix socket paths are limited to about 100 bytes, so a long runtime
    /// folder (a deep `CTX_HOME`) gets a short stand-in under `/tmp` named after it.
    pub fn socket(&self) -> PathBuf {
        let p = self.runtime.join("server.sock");
        if p.as_os_str().len() < SOCKET_PATH_BYTES {
            return p;
        }
        PathBuf::from(format!("/tmp/ctx-{:016x}", path_hash(&self.runtime))).join("server.sock")
    }

    /// The socket other accounts may do everything through. It's in a folder of its own, so the
    /// access-list entries on the folder pass to the socket each time a server makes it; those
    /// entries are the whole rule about who may connect.
    pub fn drive_socket(&self) -> PathBuf {
        self.data.join("drive/drive.sock")
    }

    pub fn tabs(&self) -> PathBuf {
        self.data.join("tabs")
    }
    pub fn tab_log(&self, number: u64) -> PathBuf {
        self.tabs().join(format!("{number}.ctxlog"))
    }
    pub fn tab_history(&self, number: u64) -> PathBuf {
        self.tabs().join(format!("{number}.zsh_history"))
    }
    pub fn index(&self) -> PathBuf {
        self.data.join("index.sqlite")
    }
    pub fn activity_log(&self) -> PathBuf {
        self.data.join("activity.log")
    }
    pub fn launchers(&self) -> PathBuf {
        self.data.join("launchers")
    }
    /// Server state between runs (open tabs at shutdown, for "reopen N tabs from last time").
    pub fn state(&self) -> PathBuf {
        self.data.join("server-state.json")
    }
    /// The windows and their tabs, as of the last change.
    pub fn layout(&self) -> PathBuf {
        self.data.join("layout.json")
    }
    /// The agents' sessions the open tabs belong to, as of the last change.
    pub fn tab_sessions(&self) -> PathBuf {
        self.data.join("tab-sessions.json")
    }
    /// The tabs that were open when the server last stopped, and their windows.
    pub fn last_session(&self) -> PathBuf {
        self.data.join("last-session.json")
    }
    pub fn server_log(&self) -> PathBuf {
        self.data.join("server.log")
    }

    /// Whether these paths come from `CTX_HOME` (a test or trial setup).
    pub fn is_custom() -> bool {
        std::env::var_os("CTX_HOME").is_some_and(|h| !h.is_empty())
    }

    /// The ctx folder in an account's home: its saved tabs, index, activity log, and the sockets
    /// other accounts may use.
    pub fn data_in(home: &std::path::Path) -> PathBuf {
        home.join("Library/Application Support/ctx")
    }

    /// Resolve paths given the per-user temporary folder and home folder.
    pub fn resolve(user_temp: PathBuf, uid: u32, home: &str) -> Paths {
        if let Some(h) = std::env::var_os("CTX_HOME").filter(|h| !h.is_empty()) {
            let h = PathBuf::from(h);
            return Paths { data: h.join("data"), runtime: h.join("run"), config: h.join("config.toml") };
        }
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(home).join(".config"));
        Paths {
            data: Paths::data_in(std::path::Path::new(home)),
            runtime: user_temp.join(format!("ctx-{uid}")),
            config: config_home.join("ctx/config.toml"),
        }
    }
}

/// Everything in `config.toml`, with the documented defaults.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Shell for new tabs. Empty: your login shell.
    pub shell: String,
    pub scrollback_mb_per_tab: f64,
    pub scrollback_mb_total: f64,
    pub keep_tabs_when_app_quits: bool,
    pub log_reads: bool,

    pub keep_closed_tabs_days: u64,
    pub saved_total_gb: f64,
    pub saved_output_mb_per_command: f64,
    pub reopen_on_launch: String,
    pub dont_save_env: Vec<String>,

    pub allow_programs_to_clear_scrollback: bool,

    pub ssh_integration: bool,
    pub ssh_integration_skip: Vec<String>,

    pub run_max_lines: u32,
    pub agent_window_name: String,
    /// Close an agent's tabs when its session ends (each once nothing runs in it).
    pub close_tabs_of_ended_agents: bool,

    /// Programs that are agents: the activity log names them, and `ctx` called from one counts
    /// as an agent's call.
    pub agent_programs: Vec<String>,

    /// The CTX folders: where agents live, shared context documents, and workspaces.
    pub folders: Folders,

    /// CTX.app's own settings. The server ignores them; the app reads them.
    pub app: toml::Table,

    /// Settings of things ctx no longer has (a language model's). A config that still sets them
    /// works; they do nothing.
    #[doc(hidden)]
    #[serde(skip_serializing)]
    pub ask: IgnoredAny,
    #[doc(hidden)]
    #[serde(skip_serializing)]
    pub review: IgnoredAny,
    #[doc(hidden)]
    #[serde(skip_serializing)]
    pub assist: IgnoredAny,
    #[doc(hidden)]
    #[serde(skip_serializing)]
    pub assist_command: IgnoredAny,
}

/// `[folders]`: the three CTX folders. ctx makes them when the server starts and puts them in
/// every tab's environment as `CTX_AGENTS`, `CTX_CONTEXT` and `CTX_WORKSPACES`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Folders {
    /// One folder per agent; each is that agent's home.
    pub agents: String,
    /// Documents agents may need (resumes, tickets, calendars…). None is shared by default.
    pub context: String,
    /// Monorepos of related projects, where a developer agent starts.
    pub workspaces: String,
}

impl Default for Folders {
    fn default() -> Self {
        Folders { agents: "~/Agents".into(), context: "~/Context".into(), workspaces: "~/Workspaces".into() }
    }
}

impl Folders {
    /// `(variable, path)` for each folder, `~` expanded against `home`.
    pub fn env(&self, home: &str) -> [(&'static str, String); 3] {
        let expand = |p: &str| {
            if p == "~" {
                home.to_string()
            } else if let Some(rest) = p.strip_prefix("~/") {
                format!("{}/{rest}", home.trim_end_matches('/'))
            } else {
                p.to_string()
            }
        };
        [
            ("CTX_AGENTS", expand(&self.agents)),
            ("CTX_CONTEXT", expand(&self.context)),
            ("CTX_WORKSPACES", expand(&self.workspaces)),
        ]
    }
}

/// Programs ctx treats as agents unless `agent_programs` says otherwise.
pub const AGENT_PROGRAMS: &[&str] =
    &["claude", "codex", "gemini", "agy", "antigravity", "cursor-agent", "aider", "opencode", "goose", "pi"];

impl Default for Config {
    fn default() -> Self {
        Config {
            shell: String::new(),
            scrollback_mb_per_tab: 8.0,
            scrollback_mb_total: 200.0,
            keep_tabs_when_app_quits: true,
            log_reads: true,
            keep_closed_tabs_days: 365,
            saved_total_gb: 5.0,
            saved_output_mb_per_command: 5.0,
            reopen_on_launch: "ask".into(),
            dont_save_env: Vec::new(),
            allow_programs_to_clear_scrollback: false,
            ssh_integration: true,
            ssh_integration_skip: Vec::new(),
            run_max_lines: 400,
            agent_window_name: "Agents".into(),
            close_tabs_of_ended_agents: true,
            agent_programs: AGENT_PROGRAMS.iter().map(|s| s.to_string()).collect(),
            folders: Folders::default(),
            app: toml::Table::new(),
            ask: IgnoredAny,
            review: IgnoredAny,
            assist: IgnoredAny,
            assist_command: IgnoredAny,
        }
    }
}

impl Config {
    /// Load the config file. A missing file gives the defaults; a broken one gives an error that
    /// says which line is wrong.
    pub fn load(path: &std::path::Path) -> Result<Config, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Config::parse(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        let c: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        if !["ask", "always", "never"].contains(&c.reopen_on_launch.as_str()) {
            return Err("reopen_on_launch must be \"ask\", \"always\" or \"never\"".into());
        }
        for (k, v) in
            [("agents", &c.folders.agents), ("context", &c.folders.context), ("workspaces", &c.folders.workspaces)]
        {
            if !(v == "~" || v.starts_with("~/") || v.starts_with('/')) {
                return Err(format!("folders.{k} = \"{v}\": give a full path or one starting with ~/"));
            }
        }
        Ok(c)
    }

    /// The settings as a config file has them.
    pub fn to_toml(&self) -> String {
        toml::to_string(self).unwrap_or_default()
    }

    /// Whether an environment variable name matches a `dont_save_env` pattern (`*` wildcards).
    pub fn env_excluded(&self, name: &str) -> bool {
        self.dont_save_env.iter().any(|p| glob_match(p, name))
    }
}

/// `*` matches any run of characters, `?` one character. Case-sensitive.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_example_config_parses() {
        let text = r#"
shell = "/bin/zsh"
scrollback_mb_per_tab = 8
scrollback_mb_total = 200
keep_tabs_when_app_quits = true
log_reads = true
keep_closed_tabs_days = 365
saved_total_gb = 5
saved_output_mb_per_command = 5
reopen_on_launch = "ask"
dont_save_env = ["*_TOKEN", "AWS_SECRET_*"]
allow_programs_to_clear_scrollback = false
ssh_integration = true
ssh_integration_skip = []
run_max_lines = 400
agent_window_name = "Agents"
close_tabs_of_ended_agents = true
"#;
        let c = Config::parse(text).unwrap();
        assert!(c.env_excluded("GITHUB_TOKEN"));
        assert!(c.env_excluded("AWS_SECRET_ACCESS_KEY"));
        assert!(!c.env_excluded("PATH"));
        assert_eq!(Config::parse("").unwrap(), Config::default());
        assert!(Config::parse("nonsense = 1").is_err());
        // Settings of what ctx no longer has don't cost you the others.
        let old =
            "run_max_lines = 7\nassist = true\nassist_command = \"x\"\n[ask]\nmodel = \"m\"\n[review]\nmodel = \"m\"\n";
        assert_eq!(Config::parse(old).unwrap(), Config { run_max_lines: 7, ..Config::default() });
        let with_app = Config::parse("[app]\nfont = \"SF Mono\"\nfont_size = 13\n").unwrap();
        assert_eq!(with_app.app.get("font_size").and_then(|v| v.as_integer()), Some(13));
        // Written out, the settings read back the same.
        for c in [Config::default(), with_app] {
            assert_eq!(Config::parse(&c.to_toml()).unwrap(), c, "{}", c.to_toml());
        }
    }

    #[test]
    fn folders_default_to_the_ctx_folders_and_expand_home() {
        let c = Config::parse("").unwrap();
        let env = c.folders.env("/Users/x");
        assert_eq!(env[0], ("CTX_AGENTS", "/Users/x/Agents".to_string()));
        assert_eq!(env[1], ("CTX_CONTEXT", "/Users/x/Context".to_string()));
        assert_eq!(env[2], ("CTX_WORKSPACES", "/Users/x/Workspaces".to_string()));
        let moved = Config::parse("[folders]\nworkspaces = \"/Volumes/code\"\n").unwrap();
        assert_eq!(moved.folders.env("/h")[2].1, "/Volumes/code");
        assert_eq!(moved.folders.env("/h")[0].1, "/h/Agents");
        assert!(Config::parse("[folders]\nagents = \"Agents\"\n").unwrap_err().contains("folders.agents"));
    }

    #[test]
    fn globs() {
        assert!(glob_match("*.prod", "web.prod"));
        assert!(glob_match("router", "router"));
        assert!(!glob_match("router", "router2"));
        assert!(glob_match("a*b*c", "aXXbYc"));
    }
}
