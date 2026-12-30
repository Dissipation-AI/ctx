# `ctx view as json`: the format viewers read

A viewer is a program that shows tabs: CTX.app, `ctx-tui`, or yours. It starts `ctx view as json` and keeps it running: one line of JSON per message, what happens on its output and what the person does on its input. ctx's server is the terminal emulator, so a viewer draws rows of styled text and needs no emulator of its own.

This is format **1**. The first line says which one it is. New kinds of line, new fields and new requests may come without a new number, so ignore what you don't know; anything that would break a viewer gets a new number. The protocol between ctx and its server is private and changes freely.

- `ctx view as json`: your tabs. Starts the server if it isn't running.
- `ctx view of agent "<name>" as json`: another account's tabs, if the operating system lets you use them. One process shows one account.
- `without starting`: end at once if the server isn't running, rather than start it.

It ends when you close its input, or when the server goes away. To come back after a restart or an update, run it again.

## A viewer in 40 lines

`python3 viewer.py 3` shows tab 3 in your terminal, live; ctrl-] leaves.

```python
import json, os, subprocess, sys, termios, threading, tty

view = subprocess.Popen(["ctx", "view", "as", "json"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
tab = int(sys.argv[1])
CODES = {"bold": 1, "faint": 2, "italic": 3, "underline": 4, "inverse": 7, "invisible": 8, "strikethrough": 9}

def ask(**line):
    view.stdin.write(json.dumps(line).encode() + b"\n")
    view.stdin.flush()

def drawn(run):
    codes = ["0"] + [str(code) for name, code in CODES.items() if run.get(name)]
    for name, code in ("foreground", 38), ("background", 48):
        if name in run:
            codes.append("%d;2;%d;%d;%d" % (code, *run[name]))
    return "\x1b[%sm%s" % (";".join(codes), run["text"])

def draw(screen):
    out = "".join("\x1b[%d;1H%s\x1b[0m\x1b[K" % (r["row"] + 1, "".join(map(drawn, r["runs"]))) for r in screen["changed"])
    if screen["cursor"]:
        out += "\x1b[%d;%dH" % (screen["cursor"][1] + 1, screen["cursor"][0] + 1)
    os.write(1, (out + "\x1b[?25" + "lh"[screen["cursor_visible"]]).encode())

def typing():
    while (keys := os.read(0, 1024)) and b"\x1d" not in keys:
        ask(text={"tab": tab, "text": keys.decode(errors="ignore")})
    view.stdin.close()

size, saved = os.get_terminal_size(), termios.tcgetattr(0)
tty.setraw(0)
os.write(1, b"\x1b[?1049h\x1b[2J")
ask(size={"tab": tab, "columns": size.columns, "rows": size.lines})
ask(watch={"tabs": [tab]})
threading.Thread(target=typing, daemon=True).start()
last = {}
for last in map(json.loads, view.stdout):
    if "screen" in last:
        draw(last["screen"])
termios.tcsetattr(0, termios.TCSANOW, saved)
print("\x1b[?1049l" + last.get("ended", {}).get("message", "Left the tab; it keeps running."))
```

## Lines out

Each is an object with one key, its kind.

| Line | When |
|---|---|
| `{"hello": {"format": 1, "ctx": "0.1.0+deaa122f0a63", "protocol": 16, "account": "c", "uid": 501}}` | First. `ctx` and `protocol` are for people to read; check `format`. |
| `{"tabs": {"windows": [...]}}` | Next, and whenever a window or tab changes. The fields are those of `ctx list tabs as json` ([output.md](output.md)), plus `places`: every place in the window in order, your tabs by number and other accounts' by place (see below). |
| `{"screen": {...}}` | A tab you watch changed: see below. |
| `{"activity": {...}}` | Another program typed into, read or changed something: an entry of `ctx list activity as json`. |
| `{"show": {"tab": 3}}` | Bring this tab to the front (`ctx show`). |
| `{"clipboard": {"tab": 3, "text": "..."}}` | A program in the tab asks to set the clipboard (OSC 52). You decide. |
| `{"reply": {"id": 7, "ok": {...}}}` | The answer to your request 7. |
| `{"reply": {"id": 7, "error": {"error": "no_such_tab", "message": "..."}}}` | Or why there's none. `error` is one of the words in [output.md](output.md). |
| `{"ended": {"reason": "lost", "message": "..."}}` | Last, unless you closed the input. `not_running`, `denied` (the operating system said no), `older_server` or `newer_server` (than this ctx), `lost`, `failed`. `message` is for the person. |

Read slowly and nothing piles up: the updates of a tab become one, and only the newest list counts.

### `screen`

```json
{"screen": {"tab": 3, "columns": 80, "rows": 24,
  "changed": [{"row": 0, "runs": [{"text": "error", "foreground": [205, 49, 49], "bold": true}, {"text": ": no such file"}]}],
  "cursor": [15, 0], "cursor_visible": true, "cursor_shape": "block", "cursor_blink": false,
  "title": null, "full_screen": false, "foreground": [0, 0, 0], "background": [255, 255, 255],
  "mouse_tracking": false, "at_prompt": true, "password_input": false, "history_first": 0, "history_end": 120}}
```

- `changed`: only the rows that changed, each whole; all of them the first time and after a new size or new colours. What isn't in a row's runs is blank.
- A run's `foreground` and `background` are there when they aren't the tab's own (`foreground` and `background` of the screen). `bold`, `italic`, `faint`, `underline`, `inverse`, `strikethrough`, `invisible`, `blink` and `wide` are there when true.
- Each character takes one cell (two in a `wide` run), unless the run has `cells`: then `[[0, 1], [3, 2]]` says that a cell's text starts at byte 0 and takes one column, and the next starts at byte 3 (of the UTF-8) and takes two. Place text by this, not by your own width table.
- A row may also have `event` (a line ctx wrote, not a program), `wraps` (it goes on in the next row) and `links` (`[{"start": 4, "end": 9, "uri": "https://..."}]`, in columns).
- `cursor` is column and row from 0, or null. `cursor_shape`: `block`, `bar`, `underline`, `hollow`.
- `mouse_tracking`: the program wants the mouse. `password_input`: it reads a password. `at_prompt`: the shell waits for a command.
- Lines above the screen are numbered `history_first` up to, not including, `history_end`.

## Lines in

One request each, with `"id"` beside it if you want its reply: `{"id": 7, "history": {"tab": 3, "count": 100}}`. Without an `id`, nothing comes back, not even an error. Replies can come in another order than the requests.

| Request | |
|---|---|
| `{"watch": {"tabs": [3, 4]}}` | Send these tabs' screens, and no others. Starts with each whole. |
| `{"key": {"tab": 3, "key": "ctrl-c", "text": null}}` | A key by the name `ctx press` has for it. `text`: what it types, for a key ctx has no name for. |
| `{"text": {"tab": 3, "text": "ls\r"}}` | Text as typed. |
| `{"paste": {"tab": 3, "text": "..."}}` | Pasted text, bracketed if the program asked for that. |
| `{"size": {"tab": 3, "columns": 80, "rows": 24}}` | The tab's size. |
| `{"focus": {"tab": 3, "focused": true}}` | For programs that ask. |
| `{"mouse": {"tab": 3, "action": "press", "button": 1, "column": 4, "row": 2}}` | `press`, `release` or `motion`; button 1 left, 2 right, 3 middle, 4 and 5 the wheel up and down, 0 none. Also `shift`, `alt`, `ctrl`. |
| `{"look": {"tab": 3, "palette": [16 colours], "foreground": [..], "background": [..], "cursor": [..], "dark": false, "cursor_shape": "bar", "cursor_blink": true}}` | The colours to draw it in, also told to programs that ask. |
| `{"history": {"tab": 3, "from": 40, "count": 100}}` | Lines above the screen, the last `count` without `from`. The reply: `first`, `end`, `from` and `lines`, each with `runs` and `event`. A line isn't cut to the tab's width. |
| `{"search": {"tab": 3, "text": "error", "limit": 100}}` | Where it is, in capitals or not. The reply: `more`, and `matches` with `line` (above the screen) or `row` (on it), `start` and `end` in characters. |
| `{"saved": {"tab": 3}}` | A closed tab's commands with their output in colour. |
| `{"processes": {"tab": 3}}` | What runs in it, as a tree. |
| `{"starters": {"limit": 10}}` | What you usually start tabs with. |
| `{"accounts": {}}` | The other accounts whose tabs you may use: `name`, `uid`, `running`. |
| `{"place": {"tabs": [2645699854340], "after": 3, "gone": [], "show": false}}` | Give other accounts' tabs a place in your windows, or drop it (`gone`). |
| `{"sentence": ["rename", "tab", "3", "to", {"text": "in"}]}` | Any other ctx sentence, a word each, answered as with `as json`. Put what the person wrote as `{"text": ...}`: it's then never taken for one of ctx's words. |

A sentence that would stop something running answers `needs_confirmation`: ask the person, then send it `without asking`. Settings: `["list", "settings"]`, or `ctx list settings as json` before there's a server.

## Tabs of several accounts

Your own server keeps your windows. Run one `ctx view of agent` for each account in `accounts` that is running, and show its tabs where your windows' `places` have them. The place of an account's tab is its `uid` times 2^32 plus the tab's number; your own tabs' places are their numbers. A tab with no place yet gets one with `place`.

## What the person's side decides

`open`, `xdg-open` and `pbcopy` in an agent's tab hand a link, a document or text to the person's session. `ctx view` does it, by its own rules (web and mail links; documents, never programs, from a copy; clipboard text), and a viewer never sees it. What another account's server sends is checked here too: control characters are taken out of its text, and a server that sends what can't be is cut off.

What a viewer sends counts as the person's own typing and isn't in the activity log. That a `ctx view` started, and which program started it, is.
