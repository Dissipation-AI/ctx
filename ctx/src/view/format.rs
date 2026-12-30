//! The lines of `ctx view as json` (docs/view.md). They are a promise to viewers in other
//! repositories: add to them freely, but changing or removing something needs a new [`FORMAT`].
//! ctx's own protocol can change underneath without a viewer noticing.

use ctx_cli::parse::Word;
use ctx_protocol::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The format's version, in the first line.
pub const FORMAT: u32 = 1;

fn no(b: &bool) -> bool {
    !*b
}

/// Text in one style. Whatever is as usual is left out.
#[derive(Serialize)]
struct Run<'a> {
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    foreground: Option<[u8; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    background: Option<[u8; 3]>,
    #[serde(skip_serializing_if = "no")]
    bold: bool,
    #[serde(skip_serializing_if = "no")]
    italic: bool,
    #[serde(skip_serializing_if = "no")]
    faint: bool,
    #[serde(skip_serializing_if = "no")]
    underline: bool,
    #[serde(skip_serializing_if = "no")]
    inverse: bool,
    #[serde(skip_serializing_if = "no")]
    strikethrough: bool,
    #[serde(skip_serializing_if = "no")]
    invisible: bool,
    #[serde(skip_serializing_if = "no")]
    blink: bool,
    #[serde(skip_serializing_if = "no")]
    wide: bool,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    cells: &'a [[u16; 2]],
}

fn runs(r: &[StyledRun]) -> Vec<Run<'_>> {
    r.iter().map(run).collect()
}

fn run(StyledRun { text, style, cells }: &StyledRun) -> Run<'_> {
    let is = |bit: u16| style.flags & bit != 0;
    Run {
        text,
        foreground: style.foreground,
        background: style.background,
        bold: is(1),
        italic: is(2),
        faint: is(4),
        underline: is(8),
        inverse: is(16),
        strikethrough: is(32),
        invisible: is(64),
        blink: is(128),
        wide: is(256),
        cells,
    }
}

#[derive(Serialize)]
struct Row<'a> {
    row: u16,
    runs: Vec<Run<'a>>,
    #[serde(skip_serializing_if = "no")]
    event: bool,
    #[serde(skip_serializing_if = "no")]
    wraps: bool,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    links: &'a [LinkSpan],
}

#[derive(Serialize)]
struct Screen<'a> {
    tab: u64,
    columns: u16,
    rows: u16,
    changed: Vec<Row<'a>>,
    cursor: Option<[u16; 2]>,
    cursor_visible: bool,
    cursor_shape: Shape,
    cursor_blink: bool,
    title: Option<&'a str>,
    full_screen: bool,
    foreground: [u8; 3],
    background: [u8; 3],
    mouse_tracking: bool,
    at_prompt: bool,
    password_input: bool,
    history_first: u64,
    history_end: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum Shape {
    Block,
    Bar,
    Underline,
    Hollow,
}

impl From<CursorShape> for Shape {
    fn from(s: CursorShape) -> Shape {
        match s {
            CursorShape::Block => Shape::Block,
            CursorShape::Bar => Shape::Bar,
            CursorShape::Underline => Shape::Underline,
            CursorShape::Hollow => Shape::Hollow,
        }
    }
}

impl From<Shape> for CursorShape {
    fn from(s: Shape) -> CursorShape {
        match s {
            Shape::Block => CursorShape::Block,
            Shape::Bar => CursorShape::Bar,
            Shape::Underline => CursorShape::Underline,
            Shape::Hollow => CursorShape::Hollow,
        }
    }
}

/// `{"<name>": <value>}` and the end of the line.
pub fn line(name: &str, value: &impl Serialize) -> Vec<u8> {
    let mut out = format!("{{\"{name}\":").into_bytes();
    // Only a map with keys that aren't text can fail; there's none here.
    let _ = serde_json::to_writer(&mut out, value);
    out.extend_from_slice(b"}\n");
    out
}

pub fn screen<'a>(u: &'a ScreenUpdate) -> Vec<u8> {
    let row =
        |r: &'a RowUpdate| Row { row: r.row, runs: runs(&r.runs), event: r.event, wraps: r.wraps, links: &r.links };
    let s = Screen {
        tab: u.tab,
        columns: u.columns,
        rows: u.rows,
        changed: u.changed.iter().map(row).collect(),
        cursor: u.cursor,
        cursor_visible: u.cursor_visible,
        cursor_shape: u.cursor_shape.into(),
        cursor_blink: u.cursor_blink,
        title: u.title.as_deref(),
        full_screen: u.full_screen,
        foreground: u.default_foreground,
        background: u.default_background,
        mouse_tracking: u.mouse_tracking,
        at_prompt: u.at_prompt,
        password_input: u.password_input,
        history_first: u.history_first,
        history_end: u.history_end,
    };
    line("screen", &s)
}

/// An answer, as `as json` prints it; lines and matches of a tab in the same shapes as its screen.
pub fn answer(r: &Response) -> Result<Value, Value> {
    Ok(match r {
        Response::Error(e) => return Err(json!({ "error": e.error.word(), "message": e.message })),
        Response::Ok(Output::History(h)) => {
            let lines: Vec<Value> =
                h.lines.iter().map(|l| json!({ "runs": runs(&l.runs), "event": l.event })).collect();
            json!({ "tab": h.tab, "first": h.first, "end": h.end, "from": h.from, "lines": lines })
        }
        Response::Ok(Output::TabMatches(m)) => {
            let matches: Vec<Value> = m
                .matches
                .iter()
                .map(|m| match m.place {
                    MatchPlace::History(n) => json!({ "line": n, "start": m.start, "end": m.end }),
                    MatchPlace::Screen(n) => json!({ "row": n, "start": m.start, "end": m.end }),
                })
                .collect();
            json!({ "tab": m.tab, "matches": matches, "more": m.more })
        }
        Response::Ok(o) => o.to_json(),
    })
}

pub fn reply(id: Option<u64>, answer: Result<Value, Value>) -> Vec<u8> {
    let (how, what) = match answer {
        Ok(v) => ("ok", v),
        Err(e) => ("error", e),
    };
    line("reply", &json!({ "id": id, how: what }))
}

pub fn failed(message: impl Into<String>) -> Value {
    json!({ "error": "failed", "message": message.into() })
}

/// One line from the viewer: what it asks, and the number its answer carries (no number: no
/// answer, unless the line can't be read).
#[derive(Deserialize)]
pub struct Line {
    pub id: Option<u64>,
    #[serde(flatten)]
    pub ask: Ask,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ask {
    /// Send the screens of these tabs, and no others.
    Watch {
        tabs: Vec<u64>,
    },
    Key {
        tab: u64,
        key: String,
        text: Option<String>,
    },
    Text {
        tab: u64,
        text: String,
    },
    Paste {
        tab: u64,
        text: String,
    },
    Size {
        tab: u64,
        columns: u16,
        rows: u16,
    },
    Focus {
        tab: u64,
        focused: bool,
    },
    Mouse(Mouse),
    Look(Colours),
    History {
        tab: u64,
        from: Option<u64>,
        count: u32,
    },
    Search {
        tab: u64,
        text: String,
        limit: u32,
    },
    Saved {
        tab: u64,
    },
    Processes {
        tab: u64,
    },
    Starters {
        limit: u32,
    },
    Place {
        #[serde(default)]
        tabs: Vec<u64>,
        after: Option<u64>,
        #[serde(default)]
        gone: Vec<u64>,
        #[serde(default)]
        show: bool,
    },
    /// The other accounts whose tabs this one may use.
    Accounts {},
    Sentence(Vec<Part>),
}

/// A word of a sentence, or `{"text": "…"}`.
#[derive(Deserialize)]
#[serde(untagged)]
pub enum Part {
    Word(String),
    Text { text: String },
}

impl From<Part> for Word {
    fn from(p: Part) -> Word {
        match p {
            Part::Word(w) => Word::Word(w),
            Part::Text { text } => Word::Text(text),
        }
    }
}

#[derive(Deserialize)]
pub struct Mouse {
    pub tab: u64,
    pub action: Action,
    #[serde(default)]
    pub button: u8,
    pub column: u16,
    pub row: u16,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub ctrl: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Press,
    Release,
    Motion,
}

#[derive(Deserialize)]
pub struct Colours {
    pub tab: u64,
    pub palette: Vec<[u8; 3]>,
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub cursor: [u8; 3],
    #[serde(default)]
    pub dark: bool,
    #[serde(default = "block")]
    pub cursor_shape: Shape,
    #[serde(default)]
    pub cursor_blink: bool,
}

fn block() -> Shape {
    Shape::Block
}

impl Ask {
    /// The request to the server; `Err` gives back what isn't one.
    pub fn request(self) -> Result<Request, Ask> {
        let input = |tab, input| Request::Input { tab, input };
        Ok(match self {
            Ask::Watch { tabs } => Request::Subscribe { tabs },
            Ask::Key { tab, key, text } => input(tab, AppInput::Key { key, text }),
            Ask::Text { tab, text } => input(tab, AppInput::Text(text)),
            Ask::Paste { tab, text } => input(tab, AppInput::Paste(text)),
            Ask::Size { tab, columns, rows } => input(tab, AppInput::Resize { columns, rows }),
            Ask::Focus { tab, focused } => input(tab, AppInput::Focus(focused)),
            Ask::Mouse(Mouse { tab, action, button, column, row, shift, alt, ctrl }) => {
                let action = match action {
                    Action::Press => MouseAction::Press,
                    Action::Release => MouseAction::Release,
                    Action::Motion => MouseAction::Motion,
                };
                input(tab, AppInput::Mouse(MouseInput { action, button, column, row, shift, alt, ctrl }))
            }
            Ask::Look(c) => Request::SetLook {
                tab: c.tab,
                look: Look {
                    palette: c.palette,
                    foreground: c.foreground,
                    background: c.background,
                    cursor: c.cursor,
                    dark: c.dark,
                    cursor_shape: c.cursor_shape.into(),
                    cursor_blink: c.cursor_blink,
                },
            },
            Ask::History { tab, from, count } => Request::History { tab, from, count },
            Ask::Search { tab, text, limit } => Request::SearchTab { tab, text, limit },
            Ask::Saved { tab } => Request::SavedTab { tab },
            Ask::Processes { tab } => Request::Processes { tab: TabRef::Number(tab) },
            Ask::Starters { limit } => Request::Starters { limit },
            Ask::Place { tabs, after, gone, show } => Request::Place { tabs, after, gone, show },
            other @ (Ask::Accounts {} | Ask::Sentence(_)) => return Err(other),
        })
    }
}
