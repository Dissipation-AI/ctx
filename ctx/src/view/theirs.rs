//! What another account's server sends is that account's word. A viewer draws it as it comes, so
//! what can't be right ends the connection here, and nothing a terminal would act on passes.

use ctx_protocol::peer;
use ctx_protocol::*;

/// The largest terminal another account's server may claim.
const MOST_COLUMNS: u16 = 2000;
const MOST_ROWS: u16 = 1000;
/// More lines than any tab has.
const MOST_LINES: u64 = 1 << 40;

/// The message made safe to pass on, or what's wrong with it.
pub fn checked(m: StreamOut, account: &str) -> Result<StreamOut, String> {
    if let Some(why) = wrong_with(&m) {
        return Err(format!("It sent {why}."));
    }
    Ok(match m {
        StreamOut::Screen(mut u) => {
            u.changed.iter_mut().for_each(|r| {
                clean_runs(&mut r.runs);
                r.links.iter_mut().for_each(|l| l.uri.retain(|c| !peer::acts_or_breaks(c)));
            });
            u.title.iter_mut().for_each(|t| t.retain(|c| !peer::acts_or_breaks(c)));
            StreamOut::Screen(u)
        }
        StreamOut::Reply { id, response: Response::Ok(Output::History(mut h)) } => {
            h.lines.iter_mut().for_each(|l| clean_runs(&mut l.runs));
            StreamOut::Reply { id, response: Response::Ok(Output::History(h)) }
        }
        // As it is: only its viewer's rule (`viewer::take`) decides what happens with it.
        m @ StreamOut::Hand { .. } => m,
        m => named(peer::cleaned(&m).map_err(|e| format!("It sent something that can't be read: {e}."))?, account),
    })
}

/// Say whose tabs they are: the server never does.
fn named(mut m: StreamOut, account: &str) -> StreamOut {
    let of = |l: &mut TabList| {
        l.windows.iter_mut().flat_map(|w| &mut w.tabs).for_each(|t| t.owner = Some(account.into()));
    };
    match &mut m {
        StreamOut::TabsChanged(l) => of(l),
        StreamOut::Reply { response: Response::Ok(Output::Tabs(l)), .. } => of(l),
        StreamOut::Reply { response: Response::Ok(Output::Found(f)), .. } => {
            f.hits.iter_mut().for_each(|h| h.owner = Some(account.into()));
        }
        _ => {}
    }
    m
}

/// Control characters become spaces, so every cell stays where it was.
fn clean_runs(runs: &mut [StyledRun]) {
    for r in runs {
        if !r.text.chars().any(peer::acts_or_breaks) {
            continue;
        }
        let whole = !r.cells.is_empty();
        let mut out = String::with_capacity(r.text.len());
        for c in r.text.chars() {
            match peer::acts_or_breaks(c) {
                false => out.push(c),
                // `cells` counts bytes.
                true if whole => (0..c.len_utf8()).for_each(|_| out.push(' ')),
                true => out.push(' '),
            }
        }
        r.text = out;
    }
}

fn wrong_with(m: &StreamOut) -> Option<&'static str> {
    match m {
        StreamOut::Screen(u) => {
            let sized = (1..=MOST_COLUMNS).contains(&u.columns) && (1..=MOST_ROWS).contains(&u.rows);
            let inside = u.cursor.is_none_or(|[x, y]| x <= u.columns && y < u.rows);
            let rows = u.changed.len() <= u.rows as usize
                && u.changed
                    .iter()
                    .all(|r| r.row < u.rows && runs_fit(&r.runs) && r.links.iter().all(|l| l.start <= l.end));
            (!sized || !inside || !rows || u.history_first > u.history_end || u.history_end > MOST_LINES)
                .then_some("a screen that can't be")
        }
        StreamOut::TabsChanged(l) => (l.windows.iter().map(|w| w.tabs.len()).sum::<usize>() > 2000
            || l.windows.iter().flat_map(|w| &w.tabs).any(|t| peer::place(1, t.number).is_none()))
        .then_some("a list of tabs that can't be"),
        StreamOut::Reply { response: Response::Ok(Output::History(h)), .. } => {
            let fits = h.first <= h.end && h.end <= MOST_LINES && h.from <= h.end && h.lines.len() <= 100_000;
            (!fits || !h.lines.iter().all(|l| runs_fit(&l.runs))).then_some("lines that can't be")
        }
        StreamOut::Reply { response: Response::Ok(Output::TabMatches(m)), .. } => {
            m.matches.iter().any(|m| m.start > m.end).then_some("matches that can't be")
        }
        _ => None,
    }
}

/// Whether every cell of the runs starts inside its text, in order, at a character.
fn runs_fit(runs: &[StyledRun]) -> bool {
    runs.iter().all(|r| {
        let mut last = 0;
        r.cells.iter().all(|[at, width]| {
            let at = *at as usize;
            let fine = at >= last && r.text.is_char_boundary(at) && *width <= MOST_COLUMNS;
            last = at;
            fine
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(text: &str, cells: Vec<[u16; 2]>) -> StreamOut {
        let run = StyledRun { text: text.into(), style: CellStyle::default(), cells };
        let row = RowUpdate { row: 0, runs: vec![run], event: false, wraps: false, links: vec![] };
        StreamOut::Screen(ScreenUpdate {
            tab: 1,
            columns: 80,
            rows: 24,
            changed: vec![row],
            cursor: Some([0, 0]),
            cursor_visible: true,
            title: Some("t\x1b]0;x\x07".into()),
            full_screen: false,
            default_foreground: [0; 3],
            default_background: [0; 3],
            cursor_shape: CursorShape::Block,
            cursor_blink: false,
            mouse_tracking: false,
            at_prompt: true,
            password_input: false,
            history_first: 0,
            history_end: 0,
        })
    }

    fn text(m: StreamOut) -> String {
        let StreamOut::Screen(u) = m else { panic!("{m:?}") };
        assert_eq!(u.title.as_deref(), Some("t]0;x"));
        u.changed[0].runs[0].text.clone()
    }

    #[test]
    fn a_screen_keeps_its_cells_and_loses_what_a_terminal_acts_on() {
        assert_eq!(text(checked(screen("a\x1b[2Jb\nc", vec![]), "x").unwrap()), "a [2Jb c");
        // The override takes three bytes, so what follows still starts at byte 4.
        let m = screen("a\u{202e}é", vec![[0, 1], [4, 1]]);
        assert_eq!(text(checked(m, "x").unwrap()), "a   é");
    }

    #[test]
    fn what_cannot_be_is_refused() {
        assert!(checked(screen("é", vec![[1, 1]]), "x").is_err(), "a cell inside a character");
        assert!(checked(screen("a", vec![[9, 1]]), "x").is_err(), "a cell past the end");
        let StreamOut::Screen(mut u) = screen("a", vec![]) else { unreachable!() };
        u.changed[0].row = 24;
        assert!(checked(StreamOut::Screen(u.clone()), "x").is_err(), "a row outside");
        u.changed.clear();
        u.columns = 60_000;
        assert!(checked(StreamOut::Screen(u), "x").is_err(), "a giant screen");
    }
}
