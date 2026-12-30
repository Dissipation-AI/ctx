//! What waits to be written to the viewer. A viewer that reads slowly gets the newest state, not
//! every step to it: a tab's screens become one, only the last list of tabs counts, and only the
//! newest of the rest is kept. So neither this process nor the server fills up.

use super::format;
use ctx_protocol::{ScreenUpdate, TabList};
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};

/// Answers that may wait before no more questions are taken.
const MOST_ANSWERS: usize = 64;
/// Entries of the activity log, tabs to show, and clipboards that may wait.
const MOST_NEWS: usize = 200;

pub enum Item {
    Screen(ScreenUpdate),
    Tabs(TabList),
    /// A line nothing replaces.
    Answer(Vec<u8>),
    /// A line that can be dropped for newer ones.
    News(Vec<u8>),
}

#[derive(Default)]
struct Waiting {
    items: VecDeque<Item>,
    answers: usize,
    closed: bool,
}

#[derive(Default)]
pub struct Outbox {
    waiting: Mutex<Waiting>,
    changed: Condvar,
}

impl Outbox {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn put(&self, item: Item) {
        let mut w = self.lock();
        w.put(item);
        drop(w);
        self.changed.notify_all();
    }

    /// Nothing comes after what waits now.
    pub fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_all();
    }

    /// Wait until the viewer has read enough answers to ask for more.
    pub fn wait_for_room(&self) {
        let w = self.lock();
        drop(self.changed.wait_while(w, |w| w.answers >= MOST_ANSWERS && !w.closed));
    }

    /// The next lines for the viewer; `None` when closed and empty.
    pub fn next(&self) -> Option<Vec<u8>> {
        let w = self.lock();
        let mut w = self.changed.wait_while(w, |w| w.items.is_empty() && !w.closed).unwrap_or_else(|e| e.into_inner());
        let item = w.items.pop_front()?;
        if matches!(item, Item::Answer(_)) {
            w.answers -= 1;
            self.changed.notify_all();
        }
        drop(w);
        Some(match item {
            Item::Screen(u) => format::screen(&u),
            Item::Tabs(l) => format::line("tabs", &l),
            Item::Answer(line) | Item::News(line) => line,
        })
    }
}

impl Waiting {
    fn put(&mut self, item: Item) {
        match item {
            Item::Screen(new) => {
                // Not past an answer: one about the tab's lines says how things were then.
                let since = self.items.iter().rposition(|i| matches!(i, Item::Answer(_))).map_or(0, |i| i + 1);
                let old = self.items.iter_mut().skip(since).find_map(|i| match i {
                    Item::Screen(old) if old.tab == new.tab => Some(old),
                    _ => None,
                });
                match old {
                    Some(old) => merge(old, new),
                    None => self.items.push_back(Item::Screen(new)),
                }
            }
            Item::Tabs(l) => {
                self.items.retain(|i| !matches!(i, Item::Tabs(_)));
                self.items.push_back(Item::Tabs(l));
            }
            Item::Answer(a) => {
                self.answers += 1;
                self.items.push_back(Item::Answer(a));
            }
            Item::News(n) => {
                if self.items.iter().filter(|i| matches!(i, Item::News(_))).count() >= MOST_NEWS
                    && let Some(oldest) = self.items.iter().position(|i| matches!(i, Item::News(_)))
                {
                    self.items.remove(oldest);
                }
                self.items.push_back(Item::News(n));
            }
        }
    }
}

/// One update that does what `old` and then `new` do.
fn merge(old: &mut ScreenUpdate, mut new: ScreenUpdate) {
    // A new size comes with every row.
    if (old.columns, old.rows) == (new.columns, new.rows) {
        let newer: Vec<u16> = new.changed.iter().map(|r| r.row).collect();
        old.changed.retain(|r| !newer.contains(&r.row));
        new.changed.append(&mut old.changed);
        new.changed.sort_by_key(|r| r.row);
    }
    *old = new;
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctx_protocol::{CellStyle, CursorShape, RowUpdate, StyledRun};

    fn screen(tab: u64, rows: u16, changed: &[(u16, &str)]) -> Item {
        let row = |(row, text): &(u16, &str)| RowUpdate {
            row: *row,
            runs: vec![StyledRun { text: text.to_string(), style: CellStyle::default(), cells: vec![] }],
            event: false,
            wraps: false,
            links: vec![],
        };
        Item::Screen(ScreenUpdate {
            tab,
            columns: 80,
            rows,
            changed: changed.iter().map(row).collect(),
            cursor: None,
            cursor_visible: true,
            title: None,
            full_screen: false,
            default_foreground: [0; 3],
            default_background: [0; 3],
            cursor_shape: CursorShape::Block,
            cursor_blink: false,
            mouse_tracking: false,
            at_prompt: false,
            password_input: false,
            history_first: 0,
            history_end: 0,
        })
    }

    fn lines(b: &Outbox) -> Vec<serde_json::Value> {
        b.close();
        std::iter::from_fn(|| b.next()).map(|l| serde_json::from_slice(&l).unwrap()).collect()
    }

    fn rows(v: &serde_json::Value) -> Vec<(u64, String)> {
        let rows = v["screen"]["changed"].as_array().unwrap();
        rows.iter().map(|r| (r["row"].as_u64().unwrap(), r["runs"][0]["text"].as_str().unwrap().into())).collect()
    }

    #[test]
    fn a_slow_viewer_gets_the_newest_screen_of_each_tab() {
        let b = Outbox::default();
        for i in 0..10_000u32 {
            b.put(screen(1, 24, &[(3, "old"), ((i % 2) as u16, &i.to_string())]));
            b.put(screen(2, 24, &[(0, "other")]));
            b.put(Item::Tabs(TabList { windows: vec![] }));
            b.put(Item::News(b"1\n".to_vec()));
        }
        let l = lines(&b);
        assert_eq!(l.len(), 2 + 1 + MOST_NEWS);
        let one = l.iter().find(|v| v["screen"]["tab"] == 1).unwrap();
        assert_eq!(rows(one), [(0, "9998".into()), (1, "9999".into()), (3, "old".into())]);
    }

    #[test]
    fn a_new_size_replaces_the_old_rows() {
        let b = Outbox::default();
        b.put(screen(1, 24, &[(20, "gone")]));
        b.put(screen(1, 5, &[(0, "all")]));
        assert_eq!(rows(&lines(&b)[0]), [(0, "all".into())]);
    }

    #[test]
    fn screens_do_not_pass_an_answer() {
        let b = Outbox::default();
        b.put(screen(1, 24, &[(0, "before")]));
        b.put(Item::Answer(b"{\"reply\":{}}\n".to_vec()));
        b.put(screen(1, 24, &[(0, "after")]));
        let l = lines(&b);
        assert_eq!((l.len(), rows(&l[0])[0].1.as_str(), rows(&l[2])[0].1.as_str()), (3, "before", "after"));
    }
}
