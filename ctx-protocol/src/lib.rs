//! Messages between the `ctx` CLI (and CTX.app) and the `ctx` server, plus the output types that
//! `as json` and `as toon` print.
//!
//! Every message travels as a little-endian `u32` length followed by a `postcard` body. The first
//! message on a connection is a [`Hello`]; the server answers with a [`Welcome`] or refuses a
//! client whose [`PROTOCOL_VERSION`] differs.
//!
//! The output types are also the documented JSON schema (`docs/output.md`), so their field names
//! are whole English words. Postcard isn't self-describing, so no field is ever skipped when
//! serialising: absent values are `None` and print as `null` in JSON.

pub mod agents;
pub mod config;
pub mod docs;
pub mod peer;
pub mod sgr;
pub mod time;
pub mod toon;
pub mod viewer;

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

/// Bumped whenever a message changes shape. Client and server must match exactly.
///
/// Bump it also when the running server and a newly installed `ctx-launch` or `ctx piped-runner`
/// wouldn't understand each other: after an update a server of the same protocol keeps running and
/// starts the new ones.
pub const PROTOCOL_VERSION: u32 = 14;
/// The commit this was built from (12 digits; `unknown` outside a git checkout).
pub const COMMIT: &str = env!("CTX_COMMIT");
/// The version and the commit: `0.1.0+7797c961665c`.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("CTX_COMMIT"));
/// Version of the `as json` / `as toon` schema. Printed as `"schema": 1`.
pub const SCHEMA_VERSION: u32 = 1;
/// Largest message either side accepts (a whole `read everything` of a big tab fits).
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024 * 1024;

// ---------------------------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------------------------

/// Write one length-prefixed message.
pub fn write_message<T: Serialize>(w: &mut impl Write, msg: &T) -> io::Result<()> {
    let body = encode(msg)?;
    w.write_all(&body)?;
    w.flush()
}

/// Encode one message, length prefix included.
pub fn encode<T: Serialize>(msg: &T) -> io::Result<Vec<u8>> {
    let body = postcard::to_stdvec(msg).map_err(|e| io::Error::other(e.to_string()))?;
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Read one length-prefixed message. `Ok(None)` on a clean end of stream.
pub fn read_message<T: for<'de> Deserialize<'de>>(r: &mut impl Read) -> io::Result<Option<T>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    decode(&body).map(Some)
}

/// Decode a message body (without its length prefix).
pub fn decode<T: for<'de> Deserialize<'de>>(body: &[u8]) -> io::Result<T> {
    postcard::from_bytes(body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// Splits complete frames out of a byte buffer that grows as data arrives (used by the server's
/// non-blocking loop).
#[derive(Default, Debug)]
pub struct FrameBuffer {
    buf: Vec<u8>,
}

impl FrameBuffer {
    pub fn extend(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// The next complete frame body, if one has fully arrived.
    pub fn next_frame(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_le_bytes(self.buf[..4].try_into().unwrap()) as usize;
        if len > MAX_MESSAGE_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let body = self.buf[4..4 + len].to_vec();
        self.buf.drain(..4 + len);
        Ok(Some(body))
    }

    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}

// ---------------------------------------------------------------------------------------------
// Handshake
// ---------------------------------------------------------------------------------------------

/// First message from every client.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Hello {
    pub protocol: u32,
    /// `ctx` version string of the client, for the mismatch message.
    pub client_version: String,
    /// What kind of client this is.
    pub kind: ClientKind,
    /// The client's current folder (used as the default folder for `open tab`).
    pub folder: String,
    /// `CTX_TAB` from the client's environment, if set. A claim, checked by the server against
    /// the client's real process tree before it's trusted.
    pub in_tab: Option<u64>,
    /// `CTX_AGENT_NAME` from the client's environment: a declared label, stored as claimed.
    pub declared_name: Option<String>,
    /// Whether a person could answer a question (stdin and stdout are terminals).
    pub interactive: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientKind {
    /// The `ctx` command line.
    Cli,
    /// CTX.app, the GUI.
    App,
    /// `ctx mcp`, serving an agent over MCP.
    Mcp,
    /// A generated scoped launcher asking who started it.
    Launcher,
    /// An agent integration's hook (`ctx hook claude`), running a tool call in a tab.
    Hook,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Welcome {
    Accepted {
        server_version: String,
        server_pid: u32,
    },
    /// The server speaks a different protocol. `message` says what to do.
    VersionMismatch {
        server_version: String,
        server_protocol: u32,
        message: String,
        busy_tabs: Vec<u64>,
    },
}

// ---------------------------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------------------------

/// A request and the canonical sentence it came from (for the activity log).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Envelope {
    pub sentence: String,
    pub request: Request,
}

/// How a sentence names a tab.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub enum TabRef {
    Number(u64),
    Name(String),
    /// The tab the command is run from (`this tab`, or no tab given inside CTX).
    This,
}

/// How a sentence names a window.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub enum WindowRef {
    Number(u64),
    Name(String),
    /// A window made for this request (`to new window`).
    New,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum ReadWhat {
    /// What's on screen now.
    Screen,
    /// The last N lines, scrollback included.
    LastLines(u32),
    /// All of it.
    Everything,
    /// The last N commands with their outputs.
    LastCommands(u32),
    /// One numbered command.
    Command(u64),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum WaitCondition {
    /// The running command finished and the prompt is back.
    Idle,
    /// This text appeared in new output.
    Shows(String),
    /// No new output for this many milliseconds.
    QuietFor(u64),
}

/// Narrowing used by `find`, `list activity` and `ask about all tabs`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Filter {
    pub tab: Option<TabRef>,
    /// Absolute folder; matches the folder and anything under it.
    pub folder: Option<String>,
    /// `me` or an agent's name (`claude`, `codex`, …), matched against `ran_by`.
    pub by: Option<String>,
    /// Unix time in seconds.
    pub since: Option<i64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Request {
    ListTabs,
    ListClosedTabs {
        limit: u32,
    },
    ListCommands {
        tab: TabRef,
        limit: Option<u32>,
    },
    ListActivity {
        filter: Filter,
        limit: u32,
    },
    Read {
        tab: TabRef,
        what: ReadWhat,
        colors: bool,
        max_lines: Option<u32>,
    },
    Find {
        text: String,
        filter: Filter,
        limit: u32,
    },
    Status,

    OpenWindow {
        folder: Option<String>,
        name: Option<String>,
    },
    OpenTab {
        window: Option<WindowRef>,
        folder: Option<String>,
        name: Option<String>,
        /// A tab to copy: its folder, exported variables and command history, not what it's running.
        like: Option<TabRef>,
        /// The tab this one is a child of (`open tab under`): it goes in that tab's window, after
        /// its last descendant.
        #[serde(default)]
        under: Option<TabRef>,
    },
    /// A piped tab (SPEC, "Agents run in ctx tabs"): it shows a program that runs on pipes, not
    /// a terminal, and can't be typed into. Only the server's own piped runner (see `RunPiped`)
    /// asks: it runs the program and, on this connection, then sends what passes through its
    /// pipes (`StreamIn::Fed`) and how it ended (`StreamIn::Ended`). The tab closes when the
    /// connection does.
    Piped {
        /// The program and its arguments, as one line for people to read.
        command: String,
        folder: String,
    },
    /// Run a program on the asker's own pipes, as the server's child, and show it in a piped tab.
    /// The request carries the asker's standard input, output and error (SCM_RIGHTS, in that
    /// order). Every program of an account so runs under its one server, inside the one set of
    /// fences that server has, so its programs can see and signal each other whichever login
    /// asked. The asker may then send `StreamIn::Signal`; the reply, once the program has ended,
    /// is `Output::Exited`. If the asker goes away first, the program gets a hangup.
    RunPiped {
        argv: Vec<String>,
        folder: String,
        /// The asker's environment: the program gets exactly this.
        env: Vec<(String, String)>,
    },
    CloseTab {
        tab: TabRef,
        without_asking: bool,
    },
    CloseWindow {
        window: WindowRef,
        without_asking: bool,
    },
    RenameTab {
        tab: TabRef,
        to: String,
    },
    RenameWindow {
        window: WindowRef,
        to: String,
    },
    Move {
        tab: TabRef,
        to: WindowRef,
        position: Option<u32>,
    },
    Clear {
        tab: TabRef,
    },
    Reopen {
        tab: u64,
    },
    Forget {
        tab: u64,
        without_asking: bool,
    },

    Run {
        tab: TabRef,
        command: String,
        colors: bool,
        max_lines: Option<u32>,
        within_ms: Option<u64>,
        wait: bool,
    },
    Type {
        tab: TabRef,
        text: String,
        then_press: Option<String>,
    },
    Press {
        tab: TabRef,
        keys: Vec<String>,
    },
    Wait {
        tab: TabRef,
        until: WaitCondition,
        within_ms: u64,
    },
    Show {
        tab: TabRef,
    },

    /// Connect this terminal to a tab. After the reply the connection carries [`StreamIn`] and
    /// [`StreamOut`] frames.
    Attach {
        tab: TabRef,
        columns: u16,
        rows: u16,
    },
    /// CTX.app: start receiving screen updates for these tabs (replaces earlier subscriptions).
    Subscribe {
        tabs: Vec<u64>,
    },
    /// CTX.app: input for a tab.
    Input {
        tab: u64,
        input: AppInput,
    },
    /// CTX.app: the colours of the window showing this tab. The server applies them (palette,
    /// default foreground/background/cursor) and answers programs' colour queries with them.
    SetLook {
        tab: u64,
        look: Look,
    },
    /// CTX.app: scrollback lines above the screen, for scrolling. `from` is a line number as
    /// counted by [`HistoryLines`]; `None` means the last `count` lines.
    History {
        tab: u64,
        from: Option<u64>,
        count: u32,
    },
    /// CTX.app: find text in one tab (scrollback and screen), case-insensitive.
    SearchTab {
        tab: u64,
        text: String,
        limit: u32,
    },
    /// CTX.app: a closed tab's saved commands and output, with colours, for the History window.
    SavedTab {
        tab: u64,
    },

    /// Full records of commands, for `ctx ask`: every command of the tab with its output lines.
    Records {
        tab: TabRef,
    },
    /// Several tabs' records at once (`ask about all tabs …`): matching tab numbers.
    MatchingTabs {
        filter: Filter,
        limit: u32,
    },
    /// From a scoped launcher: who ran the command in the tab that this process belongs to.
    WhoRan {
        pid: i32,
    },
    /// Tabs whose foreground process runs under another responsible process (launchers).
    Restart {
        without_asking: bool,
    },
    /// The processes running in a tab (under its shell), for CTX.app's overview.
    Processes {
        tab: TabRef,
    },
    /// What you usually start tabs with (first commands, by folder), for CTX.app's + menu.
    Starters {
        limit: u32,
    },
    /// `ctx reopen tabs from last session`: every tab that was open when the server last stopped
    /// (reboot, crash or restart) and isn't open now, back in its window.
    ReopenLastSession,
    /// Give other accounts' tabs a place in your windows (`tabs` and `gone` are place ids, see
    /// [`peer::place`]): each of `tabs` that has none yet goes after the tab `after` (or in that
    /// tab's place if it isn't in a window: the Agents window), and the places of `gone` are
    /// dropped. With `show`, CTX.app (if it's running) brings the first of `tabs` to the front.
    /// Only your own programs may ask.
    Place {
        tabs: Vec<u64>,
        after: Option<u64>,
        gone: Vec<u64>,
        show: bool,
    },
    /// `open`, `xdg-open` and `pbcopy` in an agent's tab: hand something to a viewer another
    /// account has connected to this server (the agent's account has no session of its own). A
    /// file comes with the request as an open descriptor.
    Hand {
        what: Handed,
    },
}

/// What an agent hands to your session. The viewer decides what it does with it
/// ([`viewer::take`]); nothing in between is trusted.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Handed {
    /// A web or mail link, opened in your browser or mail program.
    Link(String),
    /// A file the agent could read, sent as an open descriptor (so there's no path to swap), and
    /// opened from a copy that can't run.
    File { name: String },
    /// Text for your clipboard.
    Clipboard(String),
}

// ---------------------------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Response {
    Ok(Output),
    Error(ErrorReply),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ErrorReply {
    pub error: ErrorKind,
    /// An English sentence saying what went wrong and what to type instead.
    pub message: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    NotAValidCommand,
    NoSuchTab,
    NoSuchWindow,
    NotAllowed,
    Busy,
    SomeoneTyping,
    /// The action would end running programs; the caller must confirm (`without asking`).
    NeedsConfirmation,
    TimeLimit,
    Unsupported,
    Failed,
}

impl ErrorKind {
    /// The `ctx` exit status for this error.
    pub fn exit_status(self) -> i32 {
        match self {
            ErrorKind::TimeLimit => 3,
            _ => 1,
        }
    }

    /// The snake_case name used in JSON.
    pub fn word(self) -> &'static str {
        match self {
            ErrorKind::NotAValidCommand => "not_a_valid_command",
            ErrorKind::NoSuchTab => "no_such_tab",
            ErrorKind::NoSuchWindow => "no_such_window",
            ErrorKind::NotAllowed => "not_allowed",
            ErrorKind::Busy => "busy",
            ErrorKind::SomeoneTyping => "someone_typing",
            ErrorKind::NeedsConfirmation => "needs_confirmation",
            ErrorKind::TimeLimit => "time_limit",
            ErrorKind::Unsupported => "unsupported",
            ErrorKind::Failed => "failed",
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Output {
    Tabs(TabList),
    ClosedTabs(ClosedTabList),
    Commands(CommandList),
    Activity(ActivityList),
    Text(TextOutput),
    CommandsWithOutput(CommandOutputs),
    Found(FindResults),
    Status(Status),
    Opened(Opened),
    Done(Done),
    Ran(RunResult),
    Waited(WaitResult),
    Attached(Attached),
    Records(CommandOutputs),
    History(HistoryLines),
    TabMatches(TabMatches),
    TabNumbers(Vec<u64>),
    RanBy(RanBy),
    Starters(StarterList),
    Processes(ProcessList),
    /// `RunPiped`'s program ended with this exit status (128 + n: signal n).
    Exited(i32),
}

/// The processes in a tab, in tree order: the shell first, then what it runs.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ProcessList {
    pub tab: u64,
    pub processes: Vec<ProcessInfo>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ProcessInfo {
    pub pid: i32,
    pub ppid: i32,
    pub name: String,
    /// The command line, shortened.
    pub command: String,
    /// How far below the shell (the shell is 0).
    pub depth: u32,
}

/// Commands you usually start a tab with, most used first.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct StarterList {
    pub starters: Vec<StarterInfo>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct StarterInfo {
    pub folder: String,
    /// The first command (with an environment activation before it joined by `&&`).
    pub command: String,
    /// How many tabs started this way.
    pub count: u64,
    pub last_used: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TabList {
    pub windows: Vec<WindowInfo>,
    /// Accounts whose servers should have been listed but didn't answer, each as a sentence. The
    /// asker fills it in.
    #[serde(default)]
    pub unanswered: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub number: u64,
    pub name: Option<String>,
    pub tabs: Vec<TabInfo>,
    /// Every place in the window in order: this server's tabs by number, and other accounts' by
    /// place id ([`peer::place`]). For viewers that merge several servers; not in the JSON.
    pub places: Vec<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TabInfo {
    pub number: u64,
    pub name: Option<String>,
    pub folder: String,
    pub window: u64,
    /// `you`, or an agent such as `claude (pid 5512)`.
    pub opened_by: String,
    /// The account whose server the tab is in; `None`: your own. The asker fills it in, from the
    /// account it connected to; a server never says.
    pub owner: Option<String>,
    /// The title a program set (OSC 0/2), shown second to the name.
    pub title: Option<String>,
    /// `idle`, `busy` or `typing` (someone has typed at the prompt without pressing Enter).
    pub state: String,
    /// The command running now, if any.
    pub running: Option<String>,
    /// Process id of the foreground process.
    pub pid: Option<i32>,
    /// When the running command started.
    pub started: Option<String>,
    pub unread_lines: u64,
    /// Size in character cells (kept as two fields so lists of tabs stay flat tables in TOON).
    pub columns: u16,
    pub rows: u16,
    /// Whether shell integration marks are active (needed by `run`, `wait until … is idle`).
    pub shell_integration: bool,
    /// Name of the program whose macOS permissions the foreground process runs with, when that
    /// isn't the tab's own shell (a scoped launcher).
    pub permissions_of: Option<String>,
    /// Remote host when the tab is inside ssh (the target as typed).
    pub remote_host: Option<String>,
    /// Inside ssh, with ctx's integration in the remote shell: the remote command running now,
    /// exactly (None at the remote prompt). Not a guess from the screen: a remote shell without the
    /// integration gives None.
    pub remote_command: Option<String>,
    /// Inside ssh: the remote machine's own name, as its shell reports it (`hostname`).
    pub remote_name: Option<String>,
    /// The tab this one is a child of (`open tab under`), while that tab is open.
    #[serde(default)]
    pub parent: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ClosedTabList {
    pub tabs: Vec<ClosedTab>,
    /// How many closed tabs exist in total.
    pub total: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ClosedTab {
    pub number: u64,
    pub name: Option<String>,
    pub folder: String,
    pub opened_by: String,
    pub opened_at: String,
    pub closed_at: String,
    /// `closed`, or `interrupted` when it ended with a reboot or server crash.
    pub ended: String,
    pub commands: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CommandList {
    pub tab: u64,
    pub tab_name: Option<String>,
    pub commands: Vec<CommandInfo>,
    pub total: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CommandInfo {
    pub number: u64,
    pub command: String,
    /// `user@host:folder` where it ran.
    #[serde(rename = "where")]
    pub location: String,
    /// Who ran it: `you`, an agent such as `claude (pid 5512)`, or both joined by ` and `.
    pub ran_by: String,
    pub exit_status: Option<i32>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub took_seconds: Option<f64>,
    /// True when found from the screen without shell-integration marks (best effort).
    pub approximate: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ActivityList {
    pub entries: Vec<ActivityEntry>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ActivityEntry {
    pub at: String,
    /// Readable identity: `claude (pid 5512) in tab 2`.
    pub client: String,
    /// Process name of the nearest recognisable program.
    pub program: String,
    pub pid: i32,
    /// A name the client declared with `CTX_AGENT_NAME` (claimed, not verified).
    pub declared_name: Option<String>,
    /// The request, as a canonical sentence.
    pub sentence: String,
    pub tab: Option<u64>,
    /// Text typed into a tab, in full.
    pub typed: Option<String>,
    /// Text was typed but kept out of the log: it went to a password prompt, or never appeared
    /// on screen. `typed` is then empty and the sentence says `[hidden]`.
    #[serde(default)]
    pub typed_hidden: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TextOutput {
    pub tab: u64,
    pub tab_name: Option<String>,
    pub lines: Vec<String>,
    /// Which of `lines` are event lines drawn by ctx, with their JSON forms.
    pub events: Vec<EventLine>,
    /// Total lines available for this request before any cap.
    pub total_lines: u64,
    /// Said when output was capped, with the command that shows everything.
    pub note: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CommandOutputs {
    pub tab: u64,
    pub tab_name: Option<String>,
    pub commands: Vec<CommandRecord>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CommandRecord {
    pub number: u64,
    pub command: String,
    #[serde(rename = "where")]
    pub location: String,
    pub ran_by: String,
    pub exit_status: Option<i32>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub took_seconds: Option<f64>,
    pub approximate: bool,
    /// Whether this was a full-screen program (only its final screen is kept).
    pub full_screen: bool,
    pub output: Vec<String>,
    /// Which of `output` are event lines drawn by ctx, with their JSON forms.
    pub events: Vec<EventLine>,
    /// Lines of output in total (before any cap), event lines not counted.
    pub output_lines: u64,
    pub note: Option<String>,
}

/// An event line among other lines: its position (from 1) and its JSON form. In `as json` it
/// prints as `{"line": 3, "event": "renamed", "at": "…", "from": "auth", "to": "…"}`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct EventLine {
    pub line: u64,
    /// The event's JSON form, as text (merged into the object in `as json`).
    pub event: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct FindResults {
    pub text: String,
    pub hits: Vec<FindHit>,
    /// Hits found before the cap.
    pub total: u64,
    pub note: Option<String>,
    /// As in [`TabList`]: servers that weren't searched.
    #[serde(default)]
    pub unanswered: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct FindHit {
    /// The account whose tab it is; `None`: your own. Filled in by the asker, as in [`TabInfo`].
    pub owner: Option<String>,
    pub tab: u64,
    pub tab_name: Option<String>,
    /// `name`, `command` or `output`.
    pub found_in: String,
    pub command: Option<u64>,
    pub command_text: Option<String>,
    pub line: Option<u64>,
    pub ran_by: Option<String>,
    pub at: String,
    pub text: String,
    pub before: Vec<String>,
    pub after: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Status {
    pub version: String,
    pub protocol: u32,
    pub pid: u32,
    pub uptime_seconds: u64,
    pub socket: String,
    pub memory_bytes: u64,
    pub saved_bytes: u64,
    pub tabs: Vec<TabMemory>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TabMemory {
    pub number: u64,
    pub name: Option<String>,
    /// Estimated bytes held for this tab (screen, recent lines, compressed older lines).
    pub memory_bytes: u64,
    pub scrollback_lines: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Opened {
    pub tab: Option<u64>,
    pub window: u64,
    /// Set when a new window was opened (with its name, if given).
    pub new_window: bool,
    pub window_name: Option<String>,
    pub name: Option<String>,
    pub folder: String,
    /// Environment variables that were not restored (`reopen`) or copied (`like`).
    pub not_restored: Vec<String>,
    /// The tab this one copies (`open tab like`).
    pub like: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Done {
    pub message: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RunResult {
    pub tab: u64,
    pub tab_name: Option<String>,
    pub command_number: Option<u64>,
    pub command: String,
    pub exit_status: Option<i32>,
    /// True when the command was left running (`without waiting`, or the time limit ran out).
    pub still_running: bool,
    pub took_seconds: f64,
    pub output: Vec<String>,
    /// Which of `output` are event lines drawn by ctx, with their JSON forms.
    pub events: Vec<EventLine>,
    pub output_lines: u64,
    pub note: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WaitResult {
    pub tab: u64,
    pub tab_name: Option<String>,
    /// `idle`, `shows` or `quiet`.
    pub condition: String,
    pub exit_status: Option<i32>,
    /// The line where the awaited text appeared.
    pub line: Option<String>,
    pub waited_seconds: f64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Attached {
    pub tab: u64,
    pub tab_name: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RanBy {
    pub tab: Option<u64>,
    pub ran_by: String,
    /// True when any agent took part in typing or running the current command.
    pub agent_involved: bool,
}

// ---------------------------------------------------------------------------------------------
// Streams: attach and CTX.app subscriptions
// ---------------------------------------------------------------------------------------------

/// Client → server after `Attach` or `Subscribe`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum StreamIn {
    /// Bytes typed in the attached terminal.
    Bytes(Vec<u8>),
    Resize {
        columns: u16,
        rows: u16,
    },
    Detach,
    /// After `Request::Piped`: bytes that passed through one of the program's pipes.
    Fed {
        from: Pipe,
        bytes: Vec<u8>,
    },
    /// After `Request::Piped`: bytes the sender couldn't pass on to the tab (it was too slow).
    Lost(u64),
    /// After `Request::Piped`: the program ended, with this exit status (128 + n: signal n).
    Ended {
        status: Option<i32>,
    },
    /// After `Request::RunPiped`: pass this signal to the program.
    Signal(i32),
    /// What came of the `StreamOut::Hand` with this id: a message, or why it wasn't done.
    Handed {
        id: u64,
        result: Result<String, String>,
    },
    /// CTX.app sends further requests on the same connection. The reply carries the same `id`
    /// (some replies come later than others: opening a tab answers once its shell is ready).
    Request {
        id: u64,
        envelope: Envelope,
    },
}

/// One of a piped program's standard streams.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pipe {
    Input,
    Output,
    Errors,
}

/// Server → client after `Attach` or `Subscribe`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum StreamOut {
    /// Raw terminal output for an attached terminal.
    Bytes(Vec<u8>),
    /// The tab ended (its shell exited or it was closed).
    Ended { message: String },
    /// Changed rows of a subscribed tab.
    Screen(ScreenUpdate),
    /// Reply to the `StreamIn::Request` with this id.
    Reply { id: u64, response: Response },
    /// The list of windows and tabs changed.
    TabsChanged(TabList),
    /// Bring this tab to the front (`ctx show`).
    Show { tab: u64 },
    /// A program wrote to the clipboard (OSC 52); the app decides whether to accept it.
    Clipboard { tab: u64, text: String },
    /// Another client (not CTX.app) typed into or read a tab.
    Activity(ActivityEntry),
    /// A program in the server's account hands something to this viewer's session. A file's
    /// descriptor comes with the message. Answer with `StreamIn::Handed`.
    Hand { id: u64, what: Handed },
}

/// One coalesced frame of changes to a tab's screen.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ScreenUpdate {
    pub tab: u64,
    pub columns: u16,
    pub rows: u16,
    /// Rows that changed (all rows on the first update).
    pub changed: Vec<RowUpdate>,
    pub cursor: Option<[u16; 2]>,
    pub cursor_visible: bool,
    pub title: Option<String>,
    /// Whether a program uses the alternate (full-screen) buffer.
    pub full_screen: bool,
    pub default_foreground: [u8; 3],
    pub default_background: [u8; 3],
    pub cursor_shape: CursorShape,
    pub cursor_blink: bool,
    /// A program asked for mouse reports (the app sends [`AppInput::Mouse`] instead of selecting).
    pub mouse_tracking: bool,
    /// The shell is showing its prompt (no command running): multi-line paste gets a preview.
    pub at_prompt: bool,
    /// The program in front is reading a password (echo off): CTX.app turns on Secure Keyboard
    /// Entry while this tab has focus.
    pub password_input: bool,
    /// Scrollback above the screen: lines numbered `history_first .. history_end`.
    pub history_first: u64,
    pub history_end: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorShape {
    #[default]
    Block,
    Bar,
    Underline,
    /// Drawn as an outline (the terminal isn't focused).
    Hollow,
}

/// Colours a viewer wants a tab drawn with.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Look {
    /// 16 ANSI colours (the rest of the 256-colour palette is the standard cube and greys).
    pub palette: Vec<[u8; 3]>,
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub cursor: [u8; 3],
    /// Dark appearance (answered to programs that ask for the colour scheme).
    pub dark: bool,
    /// The cursor to use until a program asks for another (DECSCUSR).
    pub cursor_shape: CursorShape,
    pub cursor_blink: bool,
}

/// Scrollback lines for CTX.app. Lines are logical (soft wraps joined); the app wraps them to
/// its width. Numbers count every line the tab ever had, so they stay valid as lines are added.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct HistoryLines {
    pub tab: u64,
    /// Oldest line still held.
    pub first: u64,
    /// One past the newest line.
    pub end: u64,
    /// Number of `lines[0]`.
    pub from: u64,
    pub lines: Vec<HistoryLine>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct HistoryLine {
    pub runs: Vec<StyledRun>,
    pub event: bool,
}

/// Matches of a search inside one tab.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TabMatches {
    pub tab: u64,
    pub matches: Vec<TabMatch>,
    /// More matches exist than were returned.
    pub more: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TabMatch {
    /// Where: a scrollback line number, or a screen row.
    pub place: MatchPlace,
    /// Start and end, in characters of the line or row.
    pub start: u32,
    pub end: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchPlace {
    History(u64),
    Screen(u16),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RowUpdate {
    pub row: u16,
    pub runs: Vec<StyledRun>,
    /// An event line drawn by ctx, not by a program.
    pub event: bool,
    /// The row soft-wraps into the next one (copying joins them).
    pub wraps: bool,
    /// Hyperlinks a program made (OSC 8) on this row.
    pub links: Vec<LinkSpan>,
}

/// An OSC 8 hyperlink: columns `start..end` of a row open `uri`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LinkSpan {
    pub start: u16,
    pub end: u16,
    pub uri: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct StyledRun {
    pub text: String,
    pub style: CellStyle,
    /// The terminal's grid for this run: for each cell, where its text starts (a byte offset
    /// into `text`) and how many columns it takes. Empty when every character is one cell of
    /// width 1 (or 2 when `style` is wide), as plain ASCII always is. Viewers place text by
    /// this, never by their own Unicode width tables.
    pub cells: Vec<[u16; 2]>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellStyle {
    pub foreground: Option<[u8; 3]>,
    pub background: Option<[u8; 3]>,
    /// Bit flags: 1 bold, 2 italic, 4 faint, 8 underline, 16 inverse, 32 strikethrough,
    /// 64 invisible, 128 blink, 256 wide (each character takes two cells).
    pub flags: u16,
    pub hyperlink: Option<u32>,
}

/// Input from CTX.app for a tab.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum AppInput {
    /// A key with modifiers, named the way `ctx press` names keys (`enter`, `ctrl-c`, `a`).
    Key {
        key: String,
        text: Option<String>,
    },
    Text(String),
    Paste(String),
    Resize {
        columns: u16,
        rows: u16,
    },
    Focus(bool),
    /// A mouse event for a program that asked for mouse reports; the server encodes it.
    Mouse(MouseInput),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct MouseInput {
    pub action: MouseAction,
    /// 1 left, 2 right, 3 middle, 4 wheel up, 5 wheel down; 0 for motion with nothing pressed.
    pub button: u8,
    /// Cell position (0-based).
    pub column: u16,
    pub row: u16,
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

// ---------------------------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------------------------

impl Output {
    /// The JSON value for `as json`, with `"schema": 1` first.
    pub fn to_json(&self) -> serde_json::Value {
        let inner = match self {
            Output::Tabs(v) => serde_json::to_value(v).map(without_places),
            Output::ClosedTabs(v) => serde_json::to_value(v),
            Output::Commands(v) => serde_json::to_value(v),
            Output::Activity(v) => serde_json::to_value(v),
            Output::Text(v) => serde_json::to_value(v),
            Output::CommandsWithOutput(v) | Output::Records(v) => serde_json::to_value(v),
            Output::Found(v) => serde_json::to_value(v),
            Output::Status(v) => serde_json::to_value(v),
            Output::Opened(v) => serde_json::to_value(v),
            Output::Done(v) => serde_json::to_value(v),
            Output::Ran(v) => serde_json::to_value(v),
            Output::Waited(v) => serde_json::to_value(v),
            Output::Attached(v) => serde_json::to_value(v),
            Output::TabNumbers(v) => serde_json::to_value(serde_json::json!({ "tabs": v })),
            Output::RanBy(v) => serde_json::to_value(v),
            Output::History(v) => serde_json::to_value(v),
            Output::TabMatches(v) => serde_json::to_value(v),
            Output::Starters(v) => serde_json::to_value(v),
            Output::Processes(v) => serde_json::to_value(v),
            Output::Exited(status) => serde_json::to_value(serde_json::json!({ "status": status })),
        }
        .expect("output types always serialise");
        with_schema(expand_events(inner))
    }
}

/// A tab list without the windows' `places`, which only viewers use.
fn without_places(mut v: serde_json::Value) -> serde_json::Value {
    if let Some(windows) = v.get_mut("windows").and_then(|w| w.as_array_mut()) {
        for w in windows {
            if let Some(m) = w.as_object_mut() {
                m.remove("places");
            }
        }
    }
    v
}

/// Turn every `{"line": n, "event": "<json text>"}` into one object with the event's fields.
fn expand_events(v: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match v {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, val) in map {
                if k == "events"
                    && let Value::Array(items) = &val
                {
                    let expanded: Vec<Value> = items
                        .iter()
                        .map(|item| {
                            let line = item.get("line").cloned().unwrap_or(Value::Null);
                            let parsed = item
                                .get("event")
                                .and_then(Value::as_str)
                                .and_then(|t| serde_json::from_str::<Value>(t).ok());
                            let mut m = serde_json::Map::new();
                            m.insert("line".into(), line);
                            if let Some(Value::Object(fields)) = parsed {
                                for (fk, fv) in fields {
                                    m.insert(fk, fv);
                                }
                            }
                            Value::Object(m)
                        })
                        .collect();
                    out.insert(k, Value::Array(expanded));
                } else {
                    out.insert(k, expand_events(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(expand_events).collect()),
        other => other,
    }
}

/// Put `"schema": 1` in front of an object's fields.
pub fn with_schema(value: serde_json::Value) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("schema".into(), SCHEMA_VERSION.into());
    if let serde_json::Value::Object(fields) = value {
        for (k, v) in fields {
            map.insert(k, v);
        }
    } else {
        map.insert("value".into(), value);
    }
    serde_json::Value::Object(map)
}

impl ErrorReply {
    pub fn new(error: ErrorKind, message: impl Into<String>) -> Self {
        ErrorReply { error, message: message.into() }
    }

    pub fn to_json(&self) -> serde_json::Value {
        with_schema(serde_json::json!({ "error": self.error.word(), "message": self.message }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug>(v: T) {
        let bytes = encode(&v).unwrap();
        let back: T = read_message(&mut &bytes[..]).unwrap().unwrap();
        assert_eq!(v, back);
    }

    #[test]
    fn every_request_round_trips() {
        let tab = TabRef::Name("Dev server".into());
        let filter = Filter {
            tab: Some(TabRef::Number(4)),
            folder: Some("/x".into()),
            by: Some("claude".into()),
            since: Some(5),
        };
        let requests = vec![
            Request::ListTabs,
            Request::ListClosedTabs { limit: 20 },
            Request::ListCommands { tab: tab.clone(), limit: Some(3) },
            Request::ListActivity { filter: filter.clone(), limit: 50 },
            Request::Read { tab: TabRef::This, what: ReadWhat::LastLines(200), colors: true, max_lines: None },
            Request::Read { tab: tab.clone(), what: ReadWhat::Command(14), colors: false, max_lines: Some(9) },
            Request::Find { text: "deploy".into(), filter: filter.clone(), limit: 20 },
            Request::Status,
            Request::OpenWindow { folder: Some("/tmp".into()), name: None },
            Request::OpenTab {
                window: Some(WindowRef::Name("Work".into())),
                folder: None,
                name: Some("x".into()),
                like: Some(TabRef::Name("Dev server".into())),
                under: Some(TabRef::Number(4)),
            },
            Request::CloseTab { tab: tab.clone(), without_asking: true },
            Request::CloseWindow { window: WindowRef::Number(2), without_asking: false },
            Request::RenameTab { tab: tab.clone(), to: "y".into() },
            Request::RenameWindow { window: WindowRef::Number(2), to: "Work".into() },
            Request::Move { tab: tab.clone(), to: WindowRef::Number(2), position: Some(1) },
            Request::Clear { tab: tab.clone() },
            Request::Reopen { tab: 40 },
            Request::Forget { tab: 40, without_asking: false },
            Request::Run {
                tab: tab.clone(),
                command: "npm test".into(),
                colors: false,
                max_lines: Some(1000),
                within_ms: Some(600_000),
                wait: true,
            },
            Request::Type { tab: tab.clone(), text: "yes".into(), then_press: Some("enter".into()) },
            Request::Press { tab: tab.clone(), keys: vec!["ctrl-c".into()] },
            Request::Wait { tab: tab.clone(), until: WaitCondition::Shows("ready".into()), within_ms: 300_000 },
            Request::Wait { tab: tab.clone(), until: WaitCondition::QuietFor(2000), within_ms: 1 },
            Request::Show { tab: tab.clone() },
            Request::Attach { tab: tab.clone(), columns: 80, rows: 24 },
            Request::Subscribe { tabs: vec![1, 2] },
            Request::Input { tab: 1, input: AppInput::Key { key: "ctrl-c".into(), text: None } },
            Request::Records { tab: tab.clone() },
            Request::MatchingTabs { filter, limit: 10 },
            Request::WhoRan { pid: 99 },
            Request::Restart { without_asking: true },
        ];
        for r in requests {
            round_trip(Envelope { sentence: "ctx test".into(), request: r });
        }
    }

    #[test]
    fn responses_round_trip() {
        round_trip(Response::Error(ErrorReply::new(ErrorKind::NoSuchTab, "There is no tab 9.")));
        round_trip(Response::Ok(Output::Done(Done { message: "ok".into() })));
        round_trip(Welcome::VersionMismatch {
            server_version: "0".into(),
            server_protocol: 0,
            message: "m".into(),
            busy_tabs: vec![],
        });
        round_trip(StreamOut::Bytes(vec![1, 2, 3]));
        round_trip(StreamIn::Resize { columns: 1, rows: 2 });
    }

    #[test]
    fn frame_buffer_splits_frames() {
        let mut fb = FrameBuffer::default();
        let a = encode(&Request::Status).unwrap();
        let b = encode(&Request::ListTabs).unwrap();
        let mut all = a.clone();
        all.extend_from_slice(&b);
        fb.extend(&all[..3]);
        assert!(fb.next_frame().unwrap().is_none());
        fb.extend(&all[3..]);
        let f1: Request = decode(&fb.next_frame().unwrap().unwrap()).unwrap();
        let f2: Request = decode(&fb.next_frame().unwrap().unwrap()).unwrap();
        assert_eq!((f1, f2), (Request::Status, Request::ListTabs));
        assert!(fb.next_frame().unwrap().is_none());
    }

    #[test]
    fn hello_with_other_version_is_detectable() {
        let hello = Hello {
            protocol: PROTOCOL_VERSION + 1,
            client_version: "9".into(),
            kind: ClientKind::Cli,
            folder: "/".into(),
            in_tab: None,
            declared_name: None,
            interactive: false,
        };
        let bytes = encode(&hello).unwrap();
        let back: Hello = read_message(&mut &bytes[..]).unwrap().unwrap();
        assert_ne!(back.protocol, PROTOCOL_VERSION);
    }

    #[test]
    fn json_has_schema_first() {
        let v = Output::Done(Done { message: "hi".into() }).to_json();
        let s = serde_json::to_string(&v).unwrap();
        assert!(s.starts_with("{\"schema\":1"), "{s}");
    }
}
