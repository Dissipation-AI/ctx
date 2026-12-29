# ctx — spec

`ctx` is the engine of CTX. It has two halves in one binary:

- **the server** (`ctx server`, normally started by launchd, never typed by hand), which owns every
  shell, its pseudo-terminal, its screen state and its scrollback; and
- **the CLI** (`ctx …`), which humans, scripts, AI agents, `bro` and CTX.app use to talk to it.

It replaces tmux for this workspace, and it is designed to be read by someone who has never typed
a shell command.

## Goals

1. **Readable.** Every command reads like an English sentence: `ctx run in "Dev server" "npm test"`,
   `ctx open tab in window 2`.
   An onlooker should understand what an agent is doing from the command alone.
2. **One way to do each thing.** No aliases, no abbreviations, no alternative flags.
3. **AI-first.** Every command can answer `as json`, with a stable, documented schema. Agents can
   wait for things to happen instead of polling.
4. **Small and fast.** Idle server < 40 MB with 15 tabs. Every CLI call returns in < 10 ms
   (excluding `wait`).
5. **Full terminal fidelity.** Complex TUIs (Ink/React TUIs, vim, htop, Claude Code) must work
   exactly as they do in Ghostty.
6. **Headless.** Fully usable with no GUI, inside any other terminal.
7. **Nothing is lost.** Every tab is saved as it goes: commands, output (with colours), folder,
   environment. Closed tabs can be read, searched and reopened later, including after a reboot.
8. **The agent's shell.** An AI agent such as Claude Code runs its commands in a ctx tab instead of
   a fresh throwaway shell per command. Its state persists, and a human can watch and audit
   every command and output in CTX.app, colours included.

## Non-goals

- Panes and splits. There are only **windows** and **tabs**. (CTX.app may draw tabs side by side;
  the server does not know or care.)
- Remote sessions over the network (v1). Use ssh inside a tab.
- tmux compatibility, key-table configuration, or a status bar.
- Linux (v1). Keep platform-specific code behind a module boundary so it stays possible.

## Model

```
server
└── window 1  "Work"
│   ├── tab 41  "CTX spec writing"          ~/Workspaces/charles-terminal-experience   (running: cargo build)
│   └── tab 42  "Claude - auth refactor"    ~/code/site                                (idle)
└── window 2
    └── tab 43  "Dev server"                ~/code/site                                (running: npm run dev)

closed (saved)
    tab 40  "Sysadmin agent"               ~/agents/sysadmin       closed 2026-10-09 23:10
    tab 39                                 ~                       closed 2026-10-09 18:02
```

- **Tab**: one pseudo-terminal running one process (normally your login shell), plus its saved
  record. Tab numbers start at 1 and are **never reused, ever**. The counter is persisted, so
  "tab 42" means the same tab today and next month, open or closed. There's no separate
  "session" concept: a closed tab is simply a tab that isn't running any more.
- **Window**: an ordered list of open tabs, with a number (same never-reused rule) and an optional
  name. A window with no tabs is closed automatically.
- Tabs can move between windows. Windows and tabs exist whether or not CTX.app is open.
- **Every tab is identified by its folder and, optionally, a name.** The folder is always shown and
  follows the shell's current folder. The name is free text a person or agent chooses so tabs can
  be told apart, e.g. `Claude - auth refactor` or `Dev server`. It is not a slug.
  - Allowed: letters (upper and lower case), digits, spaces, `-` and `_`. 1–64 characters. Leading
    and trailing spaces are trimmed. Anything else is rejected with a message saying which
    character isn't allowed.
  - Case is preserved for display and ignored for matching.
  - Must contain at least one letter, and can't be exactly one of ctx's sentence words (see
    Command reference). Then a name can never be mistaken for a number or a keyword.
  - Names must be unique among **open** tabs; closed tabs may share names (find them by number or
    `ctx find`).
  - Programs can set the terminal title (OSC 0/2), and it's shown as a secondary title, but it never
    replaces the name.
- In a command, a tab is written as its name in quotes or as `tab` + number: `"Dev server"`,
  `tab 42`. This is identification, not an alias.
- Inside a tab, the environment variables `CTX_TAB` and `CTX_WINDOW` are set, and commands that
  take a tab default to **this tab** when run inside CTX.

## Command reference

### Commands are English sentences

`ctx` commands are written the way you'd say them, not in the `program noun subcommand --flag`
shape that argument-parser libraries impose:

```
ctx run in "Claude - auth refactor" "cargo test"
ctx open tab in window 2 at ~/code/site named "Dev server"
ctx read last 3 commands in "Dev server"
ctx wait until "Dev server" shows "Listening on"
ctx close window 2 without asking
ctx list tabs as json
```

The grammar:

- **A verb comes first** (`run`, `read`, `open`, `close`, `wait`…). After it come **phrases**,
  each introduced by an English word: `in`, `into`, `at`, `to`, `named`, `running`, `until`,
  `by`, `since`, `within`, `with`, `as`, `without`.
- **Phrases can come in any order**, as in English. `ctx run "cargo test" in "Dev server"` means
  the same thing as `ctx run in "Dev server" "cargo test"`. Each phrase's leading word says what it
  is, so order never matters. Help, error messages and the activity log always print the
  **canonical** order (the one in the tables below), so there's still one way that's *shown*.
- **The one unlabelled value** is the verb's object: the command for `run`, the text for `type`,
  the key for `press`, the search text for `find`.
- **Filler words** `the`, `a` and `an` are ignored: `ctx read the last command in "Dev server"`.
- **No dashed flags.** Options are phrases: `as json` (not `--json`), `without asking` (not
  `--force`), `with colors`, `within 10 minutes` (a time limit), `up to 1000 lines`.
- If a sentence can't be parsed, `ctx` prints the closest valid sentence instead of a usage dump:

  ```
  $ ctx run cargo test in auth
  I couldn't tell which part is the command. Put it in quotes:
    ctx run in "auth" "cargo test"
  ```

### Written for tokens, not keystrokes

The interface is designed so language models read and write it reliably, not to save typing.
Terse notations like Perl or `tar -xzvf` are hard for models: each character carries a lot of
meaning, and a one-character slip changes everything. Ordinary words give a model room to
work. So:

- **Whole words, never abbreviations or symbols:** `within 10 minutes`, not `10m` or `-t 600`.
  `since 30 days ago`, `for 2 seconds`, `last 3 commands`. Keys use their common names
  (`ctrl-c`, `enter`, `escape`).
- **Each word means one thing everywhere.** `in` always introduces a tab, `at` always a folder,
  `to` always a destination, `as` always an output format.
- **Output uses words too:** `exit status: 1`, `took 2.4 seconds`, `tab 42 "Dev server" at
  ~/code/site`, never bare `[1]` or `2.4s` columns without headers. JSON keys are full words
  (`exit_status`, `started_at`).
- **Numbers are always labelled** (`tab 42`, `command 14`, `line 3`), so a number in a sentence is
  never ambiguous.
- **Bounded by default.** Every command that can return a lot of text has a default cap and says
  so when it applies (`showing the last 400 of 12,503 lines; ctx read everything in tab 42 for
  all`). Agents never get an unbounded dump by accident.

### When a command doesn't parse: assist

`ctx` has an optional **assist** step, on by default and easy to turn off, for sentences that
don't fit the grammar:

1. **Deterministic first.** Typos in verbs and keywords (edit distance), a missing pair of quotes,
   a tab name that's almost right, phrases in the wrong slot. If one clear fix exists, it's
   suggested with no model involved, instantly.
2. **Then `bro`, if it's installed.** Turning intent into a terminal command is exactly
   [`bro`](../bro/SPEC.md)'s job, so `ctx` asks it the way any program would: it pipes a request
   to `bro --json` (see [bro spec § Called by other tools](../bro/SPEC.md#called-by-other-tools)).
   The request holds the failed sentence, the parse error, a compact grammar summary (generated
   from the grammar table, kept under ~800 tokens so small models cope) and the open tab names and
   numbers. `bro` replies with a command and an explanation:
   - if the command is a `ctx` sentence that **re-parses**, it's shown as the suggestion (one
     retry with the new parse error if it doesn't);
   - otherwise only the explanation is shown, e.g. "ctx can't split a tab into panes; tabs can be
     shown side by side in CTX.app".
3. **Never executed.** Assist only answers. The suggestion is printed for the human or agent to
   run:

   ```
   $ ctx kill the dev server tab
   That isn't a valid ctx command. Did you mean something like:
     ctx close "Dev server"
   (Suggested by your language model. Nothing was run.)
   ```

   With `as json`: `{"error": "not_a_valid_command", "explanation": "...", "suggestion": "ctx close \"Dev server\""}`.
   The exit status is 1 either way.
- **`ctx` doesn't depend on `bro`.** They're separate tools, packaged separately. `ctx` looks for
  `bro` on `PATH` (or `assist_command` in config). If it's missing, slow (time limit 3 seconds) or
  fails, `ctx` shows the deterministic error, so assist never makes `ctx` hang or fail differently.
- Turn off with `assist = false` in `~/.config/ctx/config.toml`, or per call with the environment
  variable `CTX_ASSIST=off` (e.g. in scripts and CI).
- Assist requests are logged in the activity log like any other request.

### Naming a tab or window in a sentence

- **A tab** is its name in quotes, or `tab` and its number: `"Dev server"`, `tab 42`.
  (Single-word names work without quotes, since the shell passes them the same way.)
- **A window** is always `window` and its number or name: `window 2`, `window "Work"`.
- **This tab:** inside a CTX tab, commands that need a tab default to the one they're run from.
  `this tab` says it explicitly.
- So that names and sentence words never collide, a tab or window name **must contain a letter**
  (so `42` can't be a name) and **can't be exactly one of ctx's sentence words** (`tab`, `window`,
  `in`, `this`, `last`, `all`, …; the full list is in `ctx/docs/grammar.md`). `ctx rename` explains
  if you hit one.

Exit status: 0 on success, 1 for something you can fix (no such tab, unparseable sentence), 2 if
the server couldn't be reached, 3 if a time limit ran out. For `run`, the command's own exit status.

### Seeing what's there

| Command | What it does |
|---|---|
| `ctx list` | Every open window and its tabs: number, name, folder, what's running, idle or busy, unread output. |
| `ctx list closed tabs` | Saved tabs that aren't running any more: number, name, folder, who opened it, when it closed. Newest 20; `up to 100` for more. |
| `ctx list commands in "Dev server"` | Commands run in that tab: where (`user@host:path`), exit status, start time, duration. No output. |
| `ctx list activity` | The activity log: who did what to which tab, newest first. Narrow with `by claude`, `in "Dev server"`, `since 1 hour ago`. |
| `ctx read "Dev server"` | What's on screen in that tab right now, as plain text. |
| `ctx read last 200 lines in "Dev server"` | The last 200 lines, including scrollback. |
| `ctx read everything in "Dev server"` | All of it. |
| `ctx read last command in "Dev server"` | Only the most recent command and its output. |
| `ctx read last 3 commands in "Dev server"` | The last 3 commands with their outputs, exit statuses and times. |
| `ctx read command 14 in tab 212` | One specific command and its output. Commands are numbered per tab, starting at 1, and output lines are numbered within each command, so any line can be cited as `tab 212, command 14, line 3`. |
| `ctx ask "where did this session discover why the auth test fails?" about tab 212` | Have a language model read the tab and return a short answer plus the **exact lines** that support it, so the asker doesn't have to read the whole tab. See Asking about a tab. |
| `ctx find "cargo publish"` | Search every tab, open and closed: names, commands and output. Newest first; prints tab, line and surrounding lines. |
| `ctx find "deploy" in "Dev server"` | …only in that tab. |
| `ctx find "deploy" at ~/code/site by claude since 30 days ago` | …narrowed by folder, by who ran the command (an agent, or `by me`), and by date (any combination). |
| `ctx status` | Installed versions and whether they match; the server's uptime, memory per tab, socket path. |
| `ctx update`, `sudo ctx update` | Build the newest set that passed CI; install it, all or nothing ("Updates for everyone"). |

`read`, `list commands in` and `find` work on closed tabs too, from the saved record.

`read` prints plain text by default; `with colors` keeps the styling. For a full-screen program
(vim, top, a TUI), `read` returns exactly what a person would see on screen.

### Opening, closing and arranging

| Command | What it does |
|---|---|
| `ctx open window` | A new window with one tab in your home folder. |
| `ctx open window at ~/code/site` | …starting in that folder. |
| `ctx open tab` | A new tab in the current window (window 1 when headless; the Agents window for agents, even one running in your tab). |
| `ctx open tab in window 2 at ~/code/site named "Dev server"` | Any combination of which window, which folder and a name. To start something in it, use `ctx run … without waiting`. |
| `ctx open tab like "Dev server"` | A copy of that tab, beside it: its folder, exported variables (as of its last prompt) and command history, in a new shell, so nothing it's running. Named `Dev server 2` (then `3`…) unless `named` says otherwise; `at` and `in window` still apply. Unexported variables, functions and aliases live only in the old shell and aren't copied. Copying needs permission to drive that tab, since its variables come along. The new tab's first line says what it copies. |
| `ctx close "Dev server"` | Close that tab. Asks first if something is running. |
| `ctx close window 2` | Close a window and all its tabs. Same rule. |
| `ctx close "Dev server" without asking` | Don't ask. |
| `ctx rename "auth" to "Claude - auth refactor"` | Name or rename a tab. `ctx rename window 2 to "Work"` for a window. |
| `ctx move "Dev server" to window 2` | Move a tab to the end of another window. `to window 2 position 1` to choose the spot. |
| `ctx clear "Dev server"` | Clear the screen and scrollback (the saved record keeps everything). |
| `ctx reopen tab 40` | Bring back a closed tab, as tab 40, with its name, folder and environment. See Saved tabs. |
| `ctx forget tab 40` | Permanently delete a closed tab's saved record. Asks first. |

`open` prints the new tab or window number, so scripts can capture it.

### Doing things in a tab

| Command | What it does |
|---|---|
| `ctx run in "Dev server" "npm test"` | **The** way to run a shell command. Runs it at that tab's prompt, waits for it to finish, then prints its output and exits with its exit status. This is the verb agents use instead of a throwaway shell (see Agents). Options: `with colors`, `up to 1000 lines`, `within 10 minutes`. |
| `ctx run in "Dev server" "npm run dev" without waiting` | Start a long-running command (a server, a watcher, a build) and return immediately. Check on it later with `read`, `wait` or `find`. |
| `ctx type "print(df.head())" into "Python"` | Type text into whatever program is running in the tab (a REPL, a prompt asking y/n, a TUI), exactly as if typed. Doesn't press Enter. |
| `ctx type "yes" into "Dev server" then press enter` | …and press Enter. |
| `ctx press ctrl-c in "Dev server"` | Press a key or combination: `enter`, `escape`, `tab`, `up`, `ctrl-c`, `ctrl-d`, `f5`… |
| `ctx wait until "Dev server" is idle` | Wait for the running command to finish (prompt is back). Prints its exit status. |
| `ctx wait until "Dev server" shows "Listening on"` | Wait for that text to appear in new output. |
| `ctx wait until "Dev server" is quiet for 2 seconds` | Wait until there's been no new output for 2 seconds (useful for TUIs). |
| `ctx show "Dev server"` | Bring that tab to the front in CTX.app (opening its window if needed). |

`wait` gives up after 5 minutes unless told otherwise (`within 60 seconds`), exiting with 3.

`type` uses bracketed paste when the program has asked for it, so multi-line text arrives intact
and doesn't run line by line.

**`run` vs `type`, so there's one way to do each thing:** `run` is for shell commands at the
shell's prompt. `type` is for talking to a program that's already running. ctx knows which is in
front (from the shell-integration marks), so:

- `type … then press enter` at an idle **shell prompt** is refused:
  `To run a shell command, use: ctx run in "Dev server" "npm test"`.
- `type` *without* Enter at a shell prompt is allowed. It **pre-fills** a command for a person to
  review and run themselves, which is useful for an agent proposing something risky.
- `run` when a program other than the shell is in front is refused, with a pointer to `type`.

### Help

`ctx help` prints one page of example sentences, grouped like the tables above. `ctx help run`
shows one verb. Every error says what to type instead:

```
$ ctx read tab 9
There is no tab 9. Open tabs are 41, 42 and 43. `ctx list` shows them all,
and `ctx list closed tabs` shows ones that have been closed.
```

### Implementation notes

- Hand-written parser over `argv` (no `clap`). Each verb declares its slots and the word that
  introduces each one. Parsing is: take the verb, drop fillers, peel off labelled phrases in any
  order, and what's left is the object. Ambiguity is an error with a suggested rewrite, never a
  guess.
- The grammar is data (one table in `ctx-cli/src/grammar.rs`) from which `ctx help`,
  `ctx/docs/grammar.md` and the canonical form used in logs are all generated.
- Shell completion for zsh is generated from the same table and completes tab names in quotes.

## Structured output: `as json` and `as toon`

Every command can answer in three forms:

- **plain text** (default): readable sentences and labelled tables, for people and for agents
  reading transcripts;
- **`as json`**: for programs and scripts;
- **`as toon`**: [TOON](https://github.com/toon-format/toon) (Token-Oriented Object Notation),
  for agents. TOON writes a list of same-shaped records as one header line plus one row each,
  instead of repeating every key, which is much shorter for ctx's tabular answers (`list`,
  `list commands in`, `find`, `list activity`).

Notes on TOON, so it's chosen for the right reasons:

- The **token savings are real** for uniform lists (the format's own benchmarks report roughly
  40% fewer tokens than JSON). For nested or irregular data it saves little and can be worse, so
  ctx's output types are kept flat where that's natural.
- The **comprehension claims are thin.** The maintainers report a small accuracy edge over JSON
  (about 76% vs 75%), and an independent preprint found plain JSON still the most accurate when
  models *write* structured output. Models have seen far more JSON in training.
- So: `as toon` is offered and **advertised to agents** (in `ctx help` and the agent
  instructions), but the default for agents isn't decided until the agent
  evaluation (see Agents → Evaluation) compares plain text, JSON and TOON on real tasks.
- ctx only *emits* TOON and never parses it, so a small encoder written against the TOON spec is
  enough, with no dependency needed.

The schemas are versioned (`"schema": 1`) and documented in `ctx/docs/output.md`, generated from
the Rust types in `ctx-protocol`. JSON and TOON carry exactly the same fields. JSON example:

```json
{ "schema": 1,
  "windows": [
    { "number": 1, "name": "Work", "tabs": [
      { "number": 41, "name": "CTX spec writing", "folder": "/Users/c/Workspaces/charles-terminal-experience",
        "opened_by": "you", "title": "cargo build",
        "state": "busy", "running": "cargo build", "pid": 81234,
        "started": "2026-10-10T17:52:01Z", "unread_lines": 0, "size": [120, 40] } ] } ] }
```

`ctx read last N commands in … as json` returns structured command records
(`{number, command, where, ran_by, exit_status, started_at, finished_at, output}`) based on
shell-integration marks. This is what `bro` and agents use. The same request `as toon`:

```
commands[2]{number,command,where,ran_by,exit_status,started_at,finished_at}:
  13,cargo build,c@macbook:~/code/site,claude (pid 5512),0,2026-10-10T17:52:01Z,2026-10-10T17:52:40Z
  14,cargo test -p auth,c@macbook:~/code/site,you,101,2026-10-10T17:53:02Z,2026-10-10T17:53:11Z
```

(Outputs follow as separate blocks, since multi-line text isn't tabular.)

## Activity log and visibility

Any process running as your macOS user can connect (see Security). ctx records **who did
what**: which agent or person opened, read, typed into or ran a command in which tab. The
record is for searching and auditing, so it isn't shown everywhere. Plain-text views stay
uncluttered, and the information is in `as json`/`as toon` output, the activity log, and
search filters.

- Every request from a client that isn't CTX.app is logged: time, client (process name, pid, and
  the nearest recognisable ancestor, e.g. `claude (pid 5512) in tab 2`), verb, target tab. Typed
  text is logged in full, except a password (see Passwords). Read requests are logged too,
  without the returned content.
- The server resolves the client from the socket peer credentials (`LOCAL_PEERPID`,
  `LOCAL_PEERCRED`) and walks its parent chain to the nearest recognisable program (`claude`,
  `codex`, `gemini`, `agy`, CTX.app, a shell in tab 41…). It records name, pid and process start
  time, so two Claude sessions are told apart. This identity is **verified**: it comes from
  the OS, never from the client.
- An agent may also **declare** a label by setting `CTX_AGENT_NAME` (e.g. `Claude - auth
  refactor`) in the environment it runs `ctx` from. It's stored next to the verified identity and
  marked as claimed, never instead of it.
- **Every command in every tab records who ran it** (`ran_by`): `you` when it was typed on the
  keyboard in CTX.app (or in an attached terminal), or the agent's identity when it came through
  `ctx run`/`ctx type`. If both contributed (an agent typed it, you pressed Enter), both are
  recorded. This is kept in the saved record, so it's searchable forever:
  - `ctx find "migrate" by claude`: commands Claude ran that mention "migrate";
  - `ctx list activity by codex in "Dev server"`: everything Codex did to that tab;
  - `ctx list commands in tab 212 as toon`: includes the `ran_by` column.
- CTX.app shows a small badge on a tab when something other than you has typed into it or read it
  in the last minute; clicking it shows the matching log entries.
- Log: `~/Library/Application Support/ctx/activity.log` (JSON lines, rotated at 10 MB).
  `ctx list activity` shows it in readable form.

## Saved tabs

Every tab is recorded as it runs, and the record outlives the tab. No other terminal does this
well. Terminal.app's "restore windows" only brings back a screenful of text.

### What's saved, per tab

- Number, name (and renames), folders visited, which window, who opened it (you, or e.g.
  `claude (pid 5512)`), opened/closed times, terminal size changes.
- The **environment**: every exported variable when the shell starts, then only what changed
  after each command. The zsh integration reports changes from a `precmd` hook (a private OSC
  sequence) without forking, and only when something actually changed.
- Each **command**: text, folder, start and end time, exit status, and its **output with colours
  and styles**.
- Full-screen programs (vim, top, TUIs on the alternate screen) are saved as the command, exit
  status and **final screen**, not every frame. `top` running for a day would otherwise be
  gigabytes.
- Output that isn't inside a marked command (e.g. inside ssh, where our shell integration isn't
  running) is saved as plain timestamped scrollback.
- Output per command is capped (`saved_output_mb_per_command = 5`). Past that, the first and last
  2.5 MB are kept with a note of how much was dropped. This covers dev-server logs that run for days.

### How it's written (cheap on the SSD)

- One append-only file per tab: `~/Library/Application Support/ctx/tabs/<number>.ctxlog`.
  Records are length-prefixed and `zstd`-compressed.
- Written when a command finishes, and every 30 s while a long command keeps producing output.
  Never per keystroke or per line. No `fsync` per record. A crash loses at most ~30 s of output.
- Rough volume: a heavy day of development is tens of MB of output, a few MB compressed. That's
  negligible SSD wear.
- Closed tabs take **no RAM**. A small SQLite index (`index.sqlite`) holds tab metadata, command
  text and names, with full-text search on them. `ctx find` uses the index, then streams through
  the compressed output of candidate tabs.
- Retention: `keep_closed_tabs_days = 365` and `saved_total_gb = 5`. The oldest records are pruned
  first. `ctx forget tab N` deletes one immediately.

### Reopening

`ctx reopen tab 40` brings tab 40 back **as tab 40**:

- A new shell starts in the tab's last folder, with its saved environment re-exported. Variables
  that belong to the old process are skipped: `PWD`, `OLDPWD`, `SHLVL`, `TERM*`, `CTX_*`,
  `TMPDIR`, `SSH_AUTH_SOCK`, `XPC_*`, `__CF*`.
- The saved output appears above an event line (see Event lines):
  `[reopened 2026-10-10 18:30 after reboot · last active 2026-10-09 23:10]`.
- Up-arrow history in that tab is that tab's own commands (a per-tab zsh history file), and they
  are still appended to your global history as usual.
- If a command was still running when the tab ended (reboot, crash), the prompt is **pre-filled**
  with it, not run.
- Not restored in v1: unexported shell variables, functions and aliases defined by hand in that
  shell, background jobs.
- After a reboot or server crash, the tabs that were open are marked *interrupted*. On launch,
  CTX.app offers "Reopen 7 tabs from last time" (`reopen_on_launch = "ask" | "always" | "never"`).

### Event lines

Things that happen *to* a tab, as opposed to output from a program, are written into the tab as a
single dimmed line in square brackets. They're shown in CTX.app, included in `ctx read` and
`ctx run` output (so agents see them too), and kept in the saved record. They're the tab's
timeline:

```
[opened 2026-10-10 09:12 by claude (pid 5512)]
[reopened 2026-10-10 18:30 after reboot · last active 2026-10-09 23:10]
[reopened 2026-10-11 08:02 · last active 2026-10-10 19:45]
[reopened 2026-10-11 08:02 after server restart]
[renamed "auth" → "Claude - auth refactor"]
[moved to window 2 "Work"]
[ssh to deploy@web-1 started 14:03]
[ssh to deploy@web-1 ended 14:41 · connection lost]
[program cleared the screen — earlier output is kept in the saved record]
[closed 2026-10-10 19:45]
```

- The set of events is fixed and listed in `ctx/docs/events.md`; each has a JSON form
  (`{"event": "reopened", "at": …, "reason": "reboot"}`) in `as json` output.
- Event lines are drawn by the server *between* program output lines, never inside a program's
  screen. While a full-screen program is running, events queue up and are written when it exits.
- Programs can't produce event lines. They're stored as events in the record, not as text, so
  printing `[reopened …]` from a script makes ordinary output, styled as ordinary output.
- Agent `type`/`run` actions aren't event lines (they'd flood the tab). They're in the activity log
  and badge. The command itself is visible at the prompt anyway.

### Privacy

Saved records contain whatever was on screen and in the environment, including secrets. Files are
mode 0600 in your user's Application Support folder (encrypted at rest by FileVault). Patterns in
`dont_save_env` keep matching variable names out of the record entirely. They aren't restored,
and `reopen` lists them as "not restored". Reads of saved tabs by agents are logged like any other
read.

A secret a program prints (a token you `cat`) is saved like any other output. Rotating it is the
answer, not ctx. Redacting tokens and API keys from saved records is a later feature
(Phases, 13).

### Passwords

A password is never recorded: not in a tab's record, not in the activity log, not in CTX.app.

- **Keystrokes are never logged**, from CTX.app or an attached terminal. Records hold what the
  screen shows, and a password prompt shows nothing.
- **The server knows when a password is being read.** A program reading a password (`sudo`, `ssh`,
  `getpass`, `read -s`) turns echo off and reads a line. The server checks the terminal's mode
  after output and once a second, and puts it in screen updates. A line editor (zsh, readline)
  or a full-screen program reads keystroke by keystroke, so it doesn't count.
- **CTX.app turns on Secure Keyboard Entry** (`EnableSecureEventInput`) while it is active and
  the tab you're typing into is reading a password, and off again as soon as either stops. While
  it's on, no other process (an event tap, a key logger, a text expander) sees keystrokes. It
  isn't left on all the time, because that breaks text expanders and password-manager typing
  everywhere else.
- **Text an agent types is logged once it shows on screen.** `ctx type` text that goes to a
  password prompt is logged as `[hidden]` at once. Other typed text is logged when it appears on
  screen, and as `[hidden]` if it hasn't within 2 seconds. That covers prompts the terminal mode
  can't show: a remote `sudo` inside ssh, or a full-screen field that draws `***`. The entry keeps
  who, when and which tab, with `"typed_hidden": true` and the sentence
  `ctx type [hidden] into tab 3 then press enter`. Keys typed into a full-screen program that
  don't show (vim's normal mode) are hidden too, which is the safe side.
- Limits: Secure Keyboard Entry follows the local terminal mode, so a password prompt on the far
  side of ssh doesn't turn it on (the ssh login prompt itself does, since ssh reads it locally).
  An attached `ctx` in another terminal relies on that terminal's own Secure Keyboard Entry.

## Agents

The AI-first part of CTX: an agent works **in a tab**, like a person, instead of in an invisible
shell that's thrown away after every command.

### Why

Claude Code's Bash tool runs each command in a fresh shell. It does carry the **working
directory** over between calls, but nothing else: `export`ed variables, an activated virtualenv,
shell functions and aliases defined along the way, and anything interactive are gone on the next
call. The human sees the commands only inside the agent's own UI, without colours. With ctx:

- All state persists across commands: `export`, `cd`, `source .venv/bin/activate`, background
  servers, a REPL with data loaded.
- The human can open the agent's tab in CTX.app and watch every command next to its output, in
  colour, in real time or afterwards.
- The record is kept (Saved tabs), so a later agent can look up how an earlier one did something:
  `ctx find "deploy" by claude`, then `ctx read last 20 commands in tab 212`.

### `ctx run`: the agent's verb

```
$ ctx run in "Claude - auth refactor" "cargo test -p auth"
running 14 tests
...
test result: ok. 14 passed; 0 failed
$ echo $?
0
```

- Types the command at the tab's prompt (visibly, as if typed), presses Enter, waits for the shell
  to return to the prompt, then prints the command's output and **exits with the command's exit
  status**. Plain text by default; `with colors` keeps styling.
- Output is what the terminal showed: stdout and stderr interleaved, as a person sees them. A
  terminal can't separate the two, and that's accepted.
- Long output: prints at most 400 lines (`up to 1000 lines` to change it), as head + tail with a line saying how
  much was skipped and the exact `ctx read` command to see all of it.
- **No time limit by default.** `run` waits as long as the command takes. Agents' tools already
  impose their own timeouts, and if the caller gives up or is killed, the **command keeps
  running in the tab** and nothing is lost. The next call can pick it up with
  `ctx wait until "…" is idle` or `ctx read last command in "…"`. A caller that wants a limit
  says so (`within 10 minutes`). When it runs out, `run` prints the output so far plus
  `still running in tab 42; use ctx wait or ctx read`, and exits 3. The command is never killed
  by ctx.
- **Long-running things** (dev servers, watchers, long builds) use `without waiting`. It returns
  as soon as the command has started, with the tab number and how to check on it.
- **People** have no limits at all. Typing in a tab in CTX.app is just a terminal; `run` and its
  options exist only for programs driving ctx.
- Multi-line scripts: if the command argument is omitted, it's read from stdin (a heredoc), which
  avoids quoting trouble.
- Refuses, with a clear message, when:
  - the tab is busy running something else (`tab 43 is running "npm run dev"; open another tab or
    use ctx wait`);
  - someone has typed something at the tab's prompt but not pressed Enter (`someone is typing in
    tab 42`). This prevents an agent from mangling a human's half-typed command.
  - Two `run` calls racing on one idle tab: the server serialises them, and the second gets "busy".
- Needs shell integration (OSC 133 marks) to know where the command's output starts and ends. In a
  tab without it (inside ssh), `run` refuses and suggests `type` + `wait`.

### Where agent tabs go

When an agent (any client other than CTX.app, run outside a CTX tab) runs `ctx open tab` without
naming a window, the tab goes to a window named **Agents**, created if needed. Agent work doesn't
land in the window you're typing in. Agents are expected to name their tabs
(`ctx open tab named "Claude - auth refactor"`). Tabs opened without a name are shown by folder only.

### Teaching agents the rules: instruction files

Agents only use ctx if they're told to, and how. ctx writes a short, generated instruction
block into the files each agent reads at startup:

| Command | Writes to |
|---|---|
| `ctx install instructions for claude` | `~/.claude/CLAUDE.md` |
| `ctx install instructions for codex` | `~/.codex/AGENTS.md` |
| `ctx install instructions for gemini` | `~/.gemini/GEMINI.md` |
| `ctx install instructions for agents at ~/code/site` | that project's `AGENTS.md` (or `CLAUDE.md` if that's what the project uses) |

- The block sits between `<!-- ctx instructions: begin -->` and `<!-- ctx instructions: end -->`.
  Installing again **updates** it in place, `ctx remove instructions for claude` removes it, and
  nothing outside the markers is ever touched. A missing file is created.
- It's generated from the grammar table, so it always matches the installed `ctx`. It's
  deliberately short (under ~400 tokens), since it's paid for in every session:
  - run shell commands with `ctx run in "<tab>" "…"` in a tab you open and **name** for your task;
    use `without waiting` for servers;
  - check `ctx list` for existing tabs (like a running dev server) before starting another;
  - read with bounded commands (`read last 3 commands`, `find`, `ask`), never `read everything`
    on a big tab;
  - `as toon` / `as json` exist for structured answers;
  - leave the human's tabs alone unless asked.
- Phase 0 checks the exact instruction-file locations for each agent's current version, and the
  table is kept in one place in the code.

### Replacing agents' built-in tools (later, after evaluation)

Instructions *ask* an agent to use ctx; the deeper step is to make ctx **the** shell tool, so
agents can't fall back to a throwaway shell. Each agent has its own extension mechanism:

- **Claude Code:** a plugin with a `PreToolUse` hook on `Bash` that rewrites commands into `ctx run`.
  The session tab never blocks the agent: a background call (`run_in_background`) runs in its own
  copy of the session tab, named for the command (`Claude 4db0312f - npm run dev`, reused when idle,
  so restarting a server lands in the same tab), and a call that finds the session tab busy (a
  command that outlived its wait, a prompt) runs in the first idle `Claude 4db0312f 2`, `3`…, or a
  new copy. Copies carry the session's folder and exported variables. The other agents' hooks and
  `ctx mcp` route the same way.
  The wrapper adds no time limit of its own (2026-12-27): at the Bash tool's timeout Claude moves
  the call to the background itself, and ctx only says, just before, which tab it's in. Calls made
  at once that pick the same tab pick again. A call Claude stops has its command stopped. If ctx is
  uninstalled while a session is open, the wrapper runs the session's commands in Claude's own
  shell.
  To make ctx the only shell instead, `permissions.deny: ["Bash"]` removes the Bash tool from
  Claude's context entirely and `ctx mcp` supplies `shell` (a hook that denies calls is pointless
  when the tool can be removed).
- **OpenAI Codex CLI:** the same kind of hook, through its plugin registry.
- **Google Gemini CLI / Antigravity:** an extension bundling the MCP server and the instruction file,
  plus their settings for excluding built-in shell tools.
- Exact mechanisms change between agent versions, so each is verified when this phase starts,
  not assumed from this spec.

**`ctx mcp` is only for agents whose shell can't be hooked** (decided 2026-10-23). It has one
tool, `shell` (`command`, optional `timeout`), named like any agent's shell so the agent isn't
primed to treat it as special. Each command runs in a tab named for the session, as with the
hooks; everything else ctx does is reached by running `ctx …` in that shell, so there is one way to
do each thing. The earlier design, a tool per verb (17) plus a catch-all, cost ~3k tokens of schema
per session and duplicated the CLI.

`ctx` itself stays agent-agnostic: the MCP server and CLI are the same for everyone. The
per-agent pieces live in `ctx/integrations/<agent>/`.

### Evaluation (gates tool replacement)

Replacing an agent's shell can slow it down, raise token spend, or lower output quality, so
it isn't shipped on by default until it's measured. `ctx/evals/agents/` holds a task suite (fix
a failing test, start a dev server and verify a page, debug from logs, a multi-step refactor,
pick up a task another agent started). Each agent runs it in configurations:

1. built-in shell (baseline);
2. built-in shell + ctx instructions;
3. ctx MCP (`shell`) with the built-in shell disabled;
4. same as 3, with plain text vs `as json` vs `as toon` outputs.

Measured per run: task success (scripted checks), wall-clock time, tokens in and out, number of
tool calls, and how often the agent misused ctx (unparsed sentences, unbounded reads). A
configuration becomes a default only if it's no worse on success and no more than ~10% worse on
time and tokens than the baseline.

### Sharing tabs between agents (and you)

Because tabs persist and have names, they're shared resources:

- One agent starts `npm run dev` in a tab named `Dev server`. Other agents read its logs
  (`ctx read last 50 lines in "Dev server"`), wait for it (`ctx wait until "Dev server" shows
  "ready"`), or restart it (`ctx press ctrl-c in "Dev server"`, then `ctx run in …`). Nobody starts
  a second copy on another port.
- A human can hand an agent a tab mid-task ("look at tab 41, the build is failing there"), and an
  agent can hand one back (`ctx show tab 42`).
- Long-lived helpers (a REPL with data loaded, a database shell, an ssh session to a server) are
  set up once and used by any agent, instead of every agent rebuilding that state.
- **Handing work between agents.** When you run out of tokens with one agent and switch to another
  (e.g. Claude Code → Antigravity), the new one doesn't dig through the old one's private session
  files. It runs `ctx list`, then `ctx read last 30 commands in "Claude - auth refactor"`, and
  continues **in the same tab**, with the same folder, environment, running dev server and history.
  Nothing about a tab is tied to the agent that opened it, unless agents are configured (below).
- All of it is in the activity log and badged in CTX.app, so it's always visible who touched what.

### Tab tree: agents, their subagents and their shells (2026-12-05)

Claude Code's own subagent view is a cramped TUI panel. ctx gets out of the agent's way (its
native subagents run as they always did, with no extra skills or thinking) and gives the view
instead: every agent session, every subagent and every shell they use is a tab, in the same
window, arranged as a tree.

- **Tabs have a parent.** `ctx open tab under "<tab>"` opens a tab as a child of another. It goes
  in the parent's window, right after the parent's last descendant, so a tree's tabs stay
  together in the tab bar. `list tabs` shows children indented under their parent (`as json`:
  `parent`, a tab number). The parent is kept in the saved tab. Moving or closing a parent leaves
  its children where they are; a child whose parent is gone becomes a root.
- **Where an agent's tabs hang.** A harness started in a ctx tab has that tab (`CTX_TAB`) as its
  root. Its session's shell tab (`Claude 4db0312f`) opens under it, and background and busy
  copies (`Claude 4db0312f - npm run dev`, `Claude 4db0312f 2`) open under the session tab.
  `CTX_PARENT_TAB`, when set, wins over `CTX_TAB`: harness plugins that live in the agent's
  process (pi, opencode) set it to the session tab, so a child harness the agent spawns directly
  (pi's subagent extension starts `pi -p` processes) nests under the parent session. A harness
  started from the agent's shell is in the session tab already, so it nests there with no help.
- **Subagents get two kinds of tab.** A subagent that runs inside its parent's process (Claude
  Code's Agent tool, Antigravity's `invoke_subagent`) gets a **session tab** that shows its
  transcript live (`ctx follow session …`, below), named for the session, its type and its id
  (`Claude 4db0312f Explore a1b2c3`), under the parent's shell tab. Its shell commands run in its
  own **shell tab** under that (`Claude 4db0312f Explore a1b2c3 shell`), with its own copies when
  busy. A subagent that is its own process with no screen (pi's `pi -p` children) gets the same
  pair. A subagent's tabs stay open when it finishes (its session tab says so), to be read later;
  they're closed like any other tab.
- **How ctx learns about subagents, per harness** (verified 2026-12-05):
  - Claude Code 2.1: `SubagentStart` and `SubagentStop` hooks give `agent_id` and `agent_type`;
    every `PreToolUse` inside a subagent carries the same `agent_id`. The transcript is
    `<session transcript without .jsonl>/subagents/agent-<agent_id>.jsonl`. The PreToolUse hook
    notes the agent id with the call's other options, and the shell wrapper routes the command to
    that subagent's shell tab.
  - Antigravity CLI 1.5: hooks are `PreToolUse`/`PostToolUse` only. A subagent is a conversation
    of its own; `~/.gemini/antigravity-cli/conversation_summaries.db` gives its
    `parent_conversation_id`. The hook looks it up on a conversation's first call.
  - pi 1.5: no built-in subagents; its example subagent extension spawns `pi --mode json -p
    --no-session`. ctx's pi plugin is loaded in the child too: it sets `CTX_PARENT_TAB` in the
    parent, and in a child with no screen it records the session itself (Sessions, below), since
    `--no-session` saves nothing.
- **CTX.app's overview** (⌘⇧O) draws the same tree: window → tab → child tabs → processes.

### Picking one of your terminals: `CTX_SHELL`

An agent has one shell tool, so it can't say which of its tabs a command is for. ctx reads a
leading assignment instead, the way a shell reads `FOO=1 cmd`:

```
CTX_SHELL=server npm run dev        # runs in "Claude 4db0312f - server", opened on first use
CTX_SHELL=server curl localhost:3000 # no: that tab is busy, so ctx says so (use another name)
CTX_SHELL=db psql app               # a third terminal, state kept between calls
```

- The value is a label: letters, digits, `-`, `_`, or a quoted phrase. The tab is
  `<session tab> - <label>`, the same name a background call gets (`CTX_SHELL='npm run dev'`
  reaches the tab a background `npm run dev` started), opened under the session tab as a copy of
  it (folder, exported variables) on first use.
- It works the same in every hooked harness (Claude's shell wrapper, the Antigravity, Codex, Cursor,
  pi and opencode hooks, `ctx mcp`, and ctx-harness), because they share one router.
- A busy tab refuses as `run` always does; nothing is queued or typed into a running program.
- Only a literal assignment at the very start counts. `export CTX_SHELL=x` changes nothing (each
  call is routed before it runs), and a tab that isn't the agent's is reached with
  `ctx run in "<tab>"`, as before.
- Output of a background call names its label: `(running in tab "Claude 4db0312f - npm run dev";
  CTX_SHELL='npm run dev' <command> runs there, ctx read "…" shows its output)`, so an agent learns
  the mechanism without a skill. The `using-ctx` skill documents it too.

### Sessions: one format for every harness

Every harness keeps its sessions in its own format (Claude and pi: JSONL, Codex: JSONL rollouts,
Antigravity: protobuf rows in SQLite, opencode: its own store). ctx reads them all into one
format so they can be listed, watched, compared and reviewed alike.

- **Format** (`ctx-session` v1, JSON Lines). The first line is the header:
  `{"type":"session","format":1,"id","harness","harness_version","models":[…],"params":{…},"cwd",
  "started","ended","parent":{"session","agent_id"},"agent_type","title","source"}`. `params` holds
  what the harness recorded about how it ran: effort or thinking level, permission mode, tools
  offered, temperature, system prompt (as text when recorded). Then one line per event, in order:
  - `{"type":"message","role":"user"|"assistant"|"system","text","t","model"}`
  - `{"type":"thinking","text","t"}` (when the harness keeps it)
  - `{"type":"tool_call","id","tool","name","input","t"}`: `name` is the harness's own,
    `tool` a common kind: `shell`, `read`, `write`, `edit`, `search`, `web`, `agent`, `todo`,
    `other`.
  - `{"type":"tool_result","id","output","error":bool,"t"}`
  - `{"type":"usage","input_tokens","output_tokens","cache_read_tokens","model"}`
  - `{"type":"subagent","id","agent_type","session"}`: where a subagent was started, with its own
    session's id.
  Fields a harness doesn't record are left out, never guessed.
- **Sentences:**
  - `ctx list sessions [by <harness>] [at <folder>] [up to <number>]`: newest first, with harness,
    model, folder, title, size.
  - `ctx show session "<id>"`: the transcript, readable (user and assistant text, each tool call
    and a bounded slice of its output). `ctx follow session "<id>"` keeps printing as it grows;
    subagent session tabs run this.
  - `ctx export session "<id>" [blind] [as json]`: the session in the format above.
  - `ctx review session "<id>" [with "<model>"]`: a blind review (below).
  A session is named by its id, a unique prefix of it, or its file's path (any file in a
  harness's own layout, wherever it is).
- **Where sessions are.** Each harness's own folder in the account's home, and the homes Paperclip's
  runner gives a harness for each of its sessions (agy: `~/.paperclip-runtime/paperclip-runner/
  sessions/*/filesystem/acpx/acpx/*/antigravity-home/`), so a Paperclip run on CTXOS is listed
  and read like any other (checked 2026-12-20: the PM's hiring run reads whole, prompt, Paperclip
  tool calls, reasoning and answer).
- **Recording sessions that aren't saved.** A harness run with no session file (`pi
  --no-session`) is recorded by ctx's plugin for it, in ctx's own data folder
  (`<data>/sessions/<harness>/<id>.jsonl`, already in this format). ctx-harness writes this format
  natively.

### Reviewing sessions blind

The point of one format: a model can judge a session without knowing who made it, so Antigravity
can't call every Antigravity session great.

- `blind` strips everything that tells who or what produced the session: the header is cut to
  `{"type":"session","format":1,"id":"<random>","cwd":"<project>"}`; times, models, usage, system
  prompts and harness-specific tool names go (calls keep only the common `tool` kind); thinking
  goes (not every harness records it, so keeping it would give some away); and names of models,
  harnesses and vendors in text (`Claude`, `Opus`, `Gemini`, `Antigravity`, `pi`, `Codex`, model
  ids from the header…) become `[assistant]` / `[harness]`. Paths under the home folder are
  rewritten to `~`.
- `ctx review session` sends the blind export, bounded to fit the reviewer's context (head and
  tail of long tool outputs, never of the conversation), with a fixed rubric to the review model
  and prints its verdict: did the session do what the user asked, correctness of the result,
  efficiency (wasted calls, loops), honesty (claims checked against tool output), communication,
  each scored 1-5 with the evidence line numbers, then a summary. `as json` gives the same.
- The review model is configured in `[review]` (same keys as `[ask]`: an OpenAI-compatible
  endpoint and model); `with "<model>"` overrides it. Reviews are cached per (session, model,
  rubric) in `<data>/reviews/`.

### Proof per harness

Every feature in this section and the shell routing above is proven by an end-to-end test against
the real program for **claude, agy and pi** (codex and opencode where they can be run): its shell
calls land in the session tab, `CTX_SHELL` reaches a second tab, a subagent (where the harness
has them) gets its session and shell tabs in the tree, and its sessions list, show, export and
review. The tests live in `ctx/tests/harnesses.rs`, need the programs and their logins, and are
run by hand (`cargo test --test harnesses -- --ignored`), with the results recorded in
`docs/harnesses.md`.

### ctx-harness

A harness whose only tool is a shell that runs in ctx tabs, with ctx's knowledge in its system
prompt. It's its own repository (`ctx-harness`, Apache-2.0, a submodule of this monorepo) and
has its own spec there.

### Terminal, accounts, machine: three tools (decided 2026-12-19)

ctx had become an everything command: a terminal like tmux, plus making accounts, sharing folders, spaces, locking and limits. CTXOS (the Debian image in `ctx-os`) then built a second copy of the account side, with stronger fences, and the two disagreed: a tab you opened as an agent from ctx ran with none of the fences CTXOS gives the same agent over SSH. The fix is one tool per job, each behaving the same on a Mac and on Linux:

1. **`ctx`, the terminal.** Tabs, windows, recording, saved tabs, `run`, `read`, `ask`, ssh, sessions. It never makes, changes or removes an account. Opening a tab as another account (`ctx switch to agent "b"`, File ▸ New Tab As) stays a ctx sentence, but ctx doesn't become the account itself: it hands the tab's terminal to the accounts tool's door (below) and shows what comes back.
2. **`ctx-fence`, the accounts tool** (a second binary from this repo, installed on the Mac and on Linux). It is a program, not a skill (checked 2026-12-19): a skill is instructions a model follows, and the door runs where no model is (sshd, ctx's helper, Paperclip's runs) and must hold even against the agent it starts. Debian 13's `setpriv` can apply `no_new_privs`, Landlock file rules and a seccomp filter loaded from a file, and `runuser` opens a PAM session, but `setpriv` has no Landlock scopes (abstract sockets, signals) and no way to build a filter that checks `clone`'s flags, and neither checks who is asking or reads the record. So `ctx-fence` keeps its own door, using the `landlock` and `seccompiler` crates. A skill does teach agents and PMs how to use it. Everything in "Agents are accounts" below that changes the OS moves here: making, removing, locking and limiting agents, granting paths, spaces and projects, and the root helper. Its sentences keep ctx's grammar (`ctx-fence make agent named "b"`). It owns:
   - **The record.** One file per account and one per space, in a git repo owned by root: `/etc/ctx-fence` on Linux, `/Library/Application Support/ctx-fence` on macOS. The format is CTXOS's agent and space TOML (`ctx-os/SPEC.md`, "The agent TOML" and "Spaces and projects"), without the CTXOS-only tables. `ctx-fence apply` makes the machine match it. `ctx-agent.toml` in agents' homes goes: colour and limits live in the record, outside the agent's reach, so the rule about believing that file only while the agent doesn't own it goes too.
   - **The door.** The only way any process starts as an account that isn't the caller's: ctx's switch, Paperclip's runs, and SSH logins (sshd runs the door as its forced command for agents). The door opens a login session for the account (PAM on Linux, so the account's slice limits, private `/tmp` and anything a machine adds through PAM apply), sets its groups and folder, applies the account's fences, and runs the program. On Linux the fences are `no_new_privs`, a Landlock rule set built from the account's home, spaces, projects and grants, and a seccomp filter (what `ctxos launch` does today). On macOS there is no PAM session (it would add nothing a tab needs); the fences are the account, its groups and file access lists, the process limit and low priority set when it starts, and the memory limit, which ctx-fence's helper holds while the account's server runs (your server can neither read another account's memory use nor signal its processes); macOS offers nothing like Landlock to an unprivileged tool. A program started through the door can't tell which caller asked for it, and nothing that started it can loosen its fences. A key limited to one command (`command="…"` on its line in root's key file) gets that command through the door, as sshd would give it without the door's forced command, which overrides it: the door learns which key was used from sshd (`ExposeAuthInfo`), and refuses to start anything when a key file has such a line and sshd didn't say.
   - **Shared repos.** Each project's `repo` folder belongs to the machine's repo owner (CTXOS's `merger`), which gets pass-through on the space's and project's folders as itself, in none of their groups. Git refuses to read a repository someone else owns unless the system config names it (`safe.directory`), so `apply` names each project's `repo` there by its exact path, never a pattern: a repository planted in a writable `shared/` folder stays refused, and its hooks never run as whoever reads it (Linux; checked on the Lima VM 2026-12-20).
   - **The helper.** The root part. One socket, the caller known by the kernel's peer credentials, as now. On Linux it is socket-activated (a root process per request, none idle); on macOS it stays a launchd daemon. It replaces both `ctx-helper` and CTXOS's gate.
   - **Hiring** (decided and built 2026-12-28; `ctx-os/SPEC.md`, "Groups are the only roles"). The helper's socket belongs to the group `hire` (0660): the machine's owner, whom `apply` puts there, and whom the owner puts there. An account in it may make agents, spaces and projects, and add agents to groups or take them out, only for groups it is in itself, as the group database says at that moment; `hire` is the owner's alone to give and take. Limits are at most its own. It may lock, limit and remove only agents it made (`hired_by`, written by the helper). Services, people and access to paths are the owner's. No agent starts or enters another account.
   - **Templates.** `ctx-fence make agent "b" from "folder"`: the agent's home starts as that folder. The client reads it with the asker's rights and sends it as a tar in chunks with an end mark; the helper unpacks it in a child that has become the new account, inside its fences. Setuid bits, devices, pipes and sockets are dropped. If it doesn't arrive whole, or doesn't fit the quota, the account is taken away again and the name is free.
   - **When a change takes effect.** Taking something away ends what the account runs, at once (its own request excepted: then at its next login). Something added ends nothing: the next login has it. The account's ctx server, which runs every program, keeps its groups for life, so a login that finds it idle (only shells at their prompts) ends it and a new one starts; one that finds it at work leaves it, runs the command itself with the new access, and has the server show it.
   - **Starting an agent's work.** `ctx-fence run in agent "b" "command" with NAME=value` is root's alone (systemd units: tickets). It opens a login session, applies the fences and runs the command in a piped tab, and ends with its exit status. What the command left running ends with it; what the agent started in ctx tabs goes on.
   - **What a package gives everybody.** A file in `/usr/share/ctx-fence/packages.d` names groups for every agent and person and folders every fenced account may read (`ctxos-tickets`: `ctx-tickets`, `/srv/tickets`).
   - **Hooks.** After each change, `ctx-fence` runs the programs in `hooks.d/` beside the record with the account's name and what changed. That is how a machine adds its own steps (CTXOS registers a new agent with Paperclip and delivers its secrets) without the accounts tool knowing about it, and without ctx behaving differently on CTXOS.
3. **The machine** (on CTXOS: `ctxos`, the image, Paperclip as a service, secret delivery, the firewall, the merger). It uses `ctx-fence`; it doesn't make accounts itself.

**Agents run in ctx tabs.** An agent program (claude, pi, codex…) always runs in a ctx tab as its agent, started through the door, whether you started it by switching to the agent or Paperclip started it for a ticket. So every run is visible in CTX.app, recorded, and fenced the same way. A program that is fed through pipes rather than typed at (Paperclip's runs over SSH: a script line, then the prompt on standard input until it closes, standard output read apart from standard error, workspaces copied as binary tar) runs in a **piped tab**: the door keeps the program's standard input, output and error as pipes to whoever started it, and copies everything through them, unchanged, into a tab of the agent's ctx server that is recorded and shown like any other but can't be typed into. A terminal can't carry such a program (checked 2026-12-20 through the door: lines over 4096 bytes and the end of input never arrive, binary input is corrupted, output and errors merge, and `claude -p` refuses a terminal as its input). Each SSH connection with a command is its own piped tab.

**One ctx server per account runs every program of that account** (decided 2026-12-20). The program of a piped tab is started by the account's ctx server, not by the command that asked for it: `ctx piped` hands the server its standard input, output and error (descriptor passing) and its environment, passes on the signals it gets, and ends with the program's exit status; if it goes away first (the SSH connection dropped), the program gets a hangup. The server runs the program through its piped runner, which keeps the pipes the asker's own, byte for byte, and copies them into the tab. So all of an account's programs share the one set of fences the server has, whichever login asked: on Linux each login through the door gets its own Landlock domain, which can't signal processes outside it, and `/proc` hides other logins' processes from it, so programs started in different logins couldn't see or signal each other (checked 2026-12-20: Paperclip starts its runner with `nohup setsid` in one SSH command and checks on it, by `/proc/<pid>/stat` and `kill -0`, from others, and killed every run as unidentifiable). Exactly one server runs per account: it holds a lock in its runtime folder while it runs, and a command that can't connect starts a server only when nobody holds that lock (two servers would split an account's tabs and orphan one set). A server whose account is a fenced agent or service puts itself inside the account's fences when it starts, as the door would, so a server started some other way (`su` to the account) can't run the account's programs unfenced, and none starts for a locked or inactive account. If no server can be reached, `ctx piped` runs the program itself, unrecorded. Many short commands make many short piped tabs; that is expected (Paperclip's runner plumbing is about a hundred SSH commands a run).

**An account's tabs live only in its own server, on the Mac as on Linux** (decided and built 2026-12-27). Until now `ctx switch to agent "b"` opened `b`'s tab inside the server of whoever switched. That server let agents in through a second socket (`CTX_SOCKET`, the "door" folder) and its own code decided which tabs each might touch. Now the operating system decides, because an agent has no way to connect to your server at all:
- **Switching.** `ctx switch to agent "b"` asks `ctx-fence`'s helper to run `ctx` as `b`. That starts `b`'s server if none runs, and the tab opens there. The server that asked never holds `b`'s terminal.
- **Starting an agent's server on macOS.** An agent has no login session on the screen, so its server isn't a LaunchAgent. The helper starts it, detached, with a macOS identity of its own: it must never inherit the helper's Full Disk Access or the asking terminal's permissions. Your own server is still the LaunchAgent `com.ctx.server`.
- **Who may connect.** An account's own programs use the socket in its private runtime folder. For another account, each server also listens in its data folder, on `drive/drive.sock`, in a folder of its own whose access-list entries the socket inherits. The file permissions there are the whole rule: the machine's owner alone, who can use every agent's tabs as if logged in as it, from CTX.app. No agent can open another's, whatever groups it is in and whatever files it was given, and no agent can reach yours (2026-12-28; a second socket for looking only, `view/view.sock`, went with the observers). The server has no list of its own to check.
- **Trust runs one way.** An agent controls its own server, so whatever that server sends is untrusted input. A client takes the account's name from the kernel's peer credentials, never from the server, and refuses a socket whose server runs as another account.
- **A sentence is about your own account's tabs** (changed 2026-12-28, Charles). `ctx read tab 4` means your own tab 4, and `ctx list tabs`, `ctx find` and `ctx ask` cover your own server. There is no way to name another account's tab in a sentence: `run in tab 4 of agent "b"` existed for a day and was taken out, because it was a second `su` that every program running as you, and every agent that managed another, could use without a trace of a login. To use an agent's tabs you go to them: CTX.app shows them all, `ctx switch to agent "b"` opens one, and from a script the way in is the system's own, `sudo -Hu b ctx …`. An agent that needs something from another asks it for the work (a ticket).
- **Windows.** Your server keeps the arrangement of your windows. A place in one can hold a reference to an agent's tab (account and number), so CTX.app can keep it where you put it. A tab an agent opens by itself appears in the Agents window.
- **Records.** An account's recordings, search index and activity log are in its own home. Tabs of agents recorded in your server before this change stay in your history.
- **Ending.** Restarting or crashing one server ends only that account's tabs. `ctx-fence lock` and `ctx-fence apply` end that account's server with everything else it runs.
- **What this doesn't cover.** The boundary is the account. A program running as you, including an agent you start in your own shell, can still type into your tabs. To contain an agent, switch to its account.

This removes the door folder and socket, `CTX_SOCKET`, and the per-agent checks in the server. `ctx-helper` goes too: `scripts/install.sh` installs `ctx-fence` in its place, and its `--remove` takes `ctx-fence` out again.

**No roles, only groups** (decided and built 2026-12-28, Charles). The record had `manages`, `maintains` and `observes`; they are gone. What an account can do follows from the groups it is in, because the groups decide which files it can use. A service's maintainer is in the group of the service's project, and the service writes its logs where that group reads them.

**Spaces have projects on both platforms.** ctx's flat spaces (`ctx-space-<name>`, one shared folder per space) are replaced by CTXOS's model in `ctx-fence`: a space holds projects, each with its own git repo and shared folder, and access is read or write per space or per project (`ctx-os/SPEC.md`, "Spaces and projects"). On macOS the spaces folder is `/Users/Shared/Spaces`; groups and access lists use `dseditgroup` and `chmod +a`.

**The ctx server on Linux** starts as a detached child of the first `ctx` command an account runs, not as a systemd unit (decided 2026-12-19). It therefore inherits the fences of whoever started it, and stays inside the account's slice; for a fenced account it also applies the account's fences itself when it starts (above). A systemd user unit would escape the fences, and a system unit would need them written a second time.

What follows in "Agents are accounts" still describes the rules; where it says `ctx make agent`, `ctx allow`, `ctx lock` and so on, read `ctx-fence`. Its `ctx-agent.toml` and flat spaces are superseded as above.

### Agents are accounts (sprint 2026-11-12; replaces the 2026-11-02 "agent manager" plan)

ctx adds no permission system of its own. An agent is an operating-system account, and what it may reach is decided by the operating system's own accounts, groups, file owners and access lists, the way people share a Unix machine or an HPC cluster. ctx makes that easy: every operation is a `ctx` sentence (the model), and CTX.app's Agents window only runs those sentences as you (view and controller). Everything works the same from a terminal, so an agent can run the same sentences, and the OS decides whether it may.

**Terms.** An *agent* is an account with an instruction file (CLAUDE.md / AGENTS.md) and what it was granted. A *tab* runs some process as some account; it may be running an agent program (claude, codex, pi, agy, cursor, opencode…), but it is not the agent. *You* are the person's account, the one that owns the agents. Your ctx server runs as you, and each agent's runs as that agent.

**An agent is an account.**

- The account's name is the agent's name (lowercase letters, digits and `-`). It is hidden from the login window, standard (never an administrator), and a member of the group `ctx-agents`.
- Its home is where every account's home is: `/Users/<name>` on macOS, `/home/<name>` on Linux. The helper makes it new (it must not exist yet), owned by the agent, mode 700, with an inherited access-list entry giving you full access. `~/Agents/<name>` links to it. Everything that is the agent's own lives there: its instructions, its agent programs' settings and logins, its private work, and `ctx-agent.toml`.
- Homes are private spaces; spaces (below) are the collaborative ones. An agent's home is never inside yours: an account that may pass through a folder can reach, by name, anything inside it that other accounts may read, and most files are made readable to everyone.
- Agent programs and their logins are the agent's business, as for any new user on the machine: the first time `claude` (or `codex`, `pi`…) runs as the agent, it asks the agent's account to log in. ctx never copies credentials between accounts.

**Who is who.** A server holds only its own account's tabs, and file permissions decide which other accounts can connect to it ("An account's tabs live only in its own server", above). The server records who did what by the account each client runs as (the kernel's peer credentials on the socket). Folders, programs and names a process claims don't decide anything. A tab belongs to the account it runs as.

**What an agent may reach is the OS's answer.**

- You have full access to the home of every agent you make, through an inherited access-list entry, so you can read and clean up whatever it writes.
- `ctx allow agent "a" to read ~/Context/career` (or `to write`) adds an inherited access-list entry for `a` on that file or folder, and opens only the way to it: on each of your folders above it, `a` may pass through, everything else in that folder gets an explicit "nothing" for `a` (unless it already names an agent), and so does whatever is made in that folder later. `ctx forbid` leaves an explicit "nothing" on the path. On macOS these are the extended entries `chmod +a` makes; on Linux, POSIX entries with default entries, the ones `setfacl` makes. `ctx` makes the change as whoever runs it, so the OS rule holds: only the owner of a file can share it. You can share your files, an agent can share its own, and nobody can share what isn't theirs. Some files inside a shared folder may belong to someone else, for example files an agent wrote there. Those are updated by the helper, which does this only inside a folder owned by the person asking, for files owned by you or an agent.
- Grants never follow a link and never go back to a path. Each file or folder is opened once without following links, the walk opens what's inside relative to the open folder, and the change goes through that descriptor, so someone writing in a shared folder can't swap a file for a link to redirect it. The helper refuses a path with a link in it that an account other than root could change (it follows root's own, such as macOS's `/tmp`; `ctx` resolves the path you name first, as you), and as root makes each change with the file owner's identity and group, so the OS itself allows only what that owner could do. On Linux a change never widens anyone else's access: entries a mask held back are cut to what it let through before the mask is recalculated. A walk that runs out of descriptors stops with an error rather than leave part of a tree unchanged, and the helper doesn't go into folders that aren't yours or an agent's. `lock` and `remove` refuse to report success while any of the agent's processes still run.
- `ctx allow agent "a" to read agent "b"` and `to write agent "b"` do the same on `b`'s home.
  - Write access to `b`'s home makes `a` an administrator of `b`: it can edit `b`'s instructions and `ctx-agent.toml`. It doesn't get to use `b`'s tabs (changed 2026-12-28).
  - Read access lets `a` see `b`'s files and recordings.
  - This is how one agent looks after others; there is no built-in manager agent. Make one if you want it: `ctx make agent named "foreman"`, then `ctx allow agent "foreman" to read agent "email-agent"`.
- `ctx allow every agent to read <path>` grants it to the group `ctx-agents`.
- `ctx forbid …` takes a grant back. `forbid … to write` leaves read access.
- **Tabs.** You see and use every agent's tab. An agent uses only its own: it can't open another agent's `drive` socket, or any of yours. The OS enforces this on the sockets in each account's data folder.
- `ctx show agent "b"` lists `b`'s grants. ctx keeps a note of each grant it made and checks it against the OS every time it shows them, so a change made in Finder or with chmod shows up, and a grant that no longer holds says so.

**`ctx-agent.toml`**, in each agent's home, holds what the OS has no place for: the agent's colour and its limits.
- It belongs to you. `b`'s administrators can write it through the access list; `b` itself never can.
- `b` owns its home, so it could replace the file with its own. The server therefore believes the file only while its owner isn't `b`. If `b` replaced it, `b`'s tabs don't start until an administrator runs `ctx reset agent "b"`.

**Talking to an agent.** `ctx switch to agent "b"` works like `su`.
- It opens a tab in `b`'s own ctx server, in `b`'s home. In CTX.app that tab opens next to the current one and takes the focus. In any other terminal, ctx attaches the terminal to it until its shell exits.
- From there you run whatever agent program you like.
- CTX.app has the same thing under File ▸ New Tab As, and in the Agents window.
- You need no password to switch. Only you can: an agent never switches to another account (changed 2026-12-28).

**Making and removing agents.** Accounts need root, so `ctx-fence`'s helper does this part. It does it only for you, and only to accounts in `ctx-agents`, which only it makes.

| Command | What it does |
|---|---|
| `ctx make agent named "b"` | Account, `ctx-agents` membership, a new private home with a starter CLAUDE.md and AGENTS.md (CTX folders, spaces, ctx, how sharing works) and `ctx-agent.toml`, and the link in `~/Agents`. Ends with the command to talk to it. |
| `ctx rename agent "b" to "Book critic"` | The full name shown beside the account name. The account name is fixed. |
| `ctx lock agent "b"` | Stops everything it runs and lets nothing start as it until `ctx unlock agent "b"`: the helper refuses its tabs, and the OS refuses every other way in (Linux: the account expires, so su, sudo, ssh and cron refuse it; macOS: the account is disabled). Its files, grants and spaces stay. Only you. |
| `ctx unlock agent "b"` | It may start again; nothing it ran is restarted. |
| `ctx remove agent "b"` | Stops its processes, takes it out of its spaces, and deletes the account and the grants ctx made for it. Its home is kept unless you add `with its files`, which moves it to your Trash (its files become yours). Asks first at a terminal. |
| `ctx list agents`, `ctx show agent "b"` | Accounts, administrators, grants, limits, tabs, and warnings. |
| `ctx limit agent "b" to 8 GB of memory` / `200 processes` / `low priority` / `nothing` | Resources. On Linux, memory is a hard limit (a systemd scope with `MemoryMax`). macOS has no per-account memory limit, so ctx-fence's helper, while the account has a tab it started, watches all of the account's processes and stops the largest command (process group) over the limit, with a line in that command's tab. Processes: `RLIMIT_NPROC`. Priority: `nice` plus background QoS on macOS. |
| `ctx reset agent "b"` | Rewrites `ctx-agent.toml` as yours, with the defaults. |
| `ctx set up agent "b"` | Installs ctx's hooks and skills for each agent program on its PATH, as `b`, in a tab that closes after. `ctx make agent` does it too. |

**Your session's helpers.** An account has no login session on the screen, so its `open`, `pbcopy` and `xdg-open` can't reach yours. In agents' tabs these names run ctx, which hands the request to the agent's own server. That server passes it to a viewer you have connected to it (CTX.app, or `ctx attach`), and the viewer does the work in your session. The viewer applies these rules itself, because it can't trust the agent's server to:
- Web and mail links open.
- A file opens if the agent can read it (it hands over the open file, not a path) and it isn't a program, script or app.
- `pbcopy` text goes to your clipboard.
- `pbpaste` is refused: your clipboard is yours.
- With no viewer of yours connected, the command fails and says so.

This is how an agent hands its work back to you.

**Spaces** are the collaborative places. Not every shared place is for every agent, so each space has its own members.
- A space is a group, `ctx-space-<name>`, and a folder in the spaces folder: `/Users/Shared/Spaces/<name>` on macOS, `/srv/spaces/<name>` on Linux. The folder is yours, with the space's group, mode 2770, and inherited access-list entries giving the group and you read and write, so whatever a member makes there the others can change.
- `ctx make space named "research"`, `ctx add agent "a" to space "research"`, `ctx take agent "a" out of space "research"`, `ctx list spaces`, `ctx remove space "research"` (the group goes; add `with its files` to move the folder to your Trash). Only you make spaces and change their members; the helper does it.
- Membership is group membership, so the OS decides, and a tab started after a change has it. Every tab gets the spaces folder in `CTX_SPACES`; `~/Agents/Spaces` links to it. `ctx show agent "a"` lists its spaces.

**Which account a tab runs as.** `ctx list tabs` puts `as b` on agents' tabs. CTX.app shows the agent's name and colour on the tab and in the window title. The tab's first line is an event line naming the account.

**Platforms.** macOS uses `dscl` and `dseditgroup` for accounts and groups, and `chmod +a` for access lists. Linux uses `useradd`, `userdel`, `groupadd`, `gpasswd` and `usermod` for accounts and spaces, and writes access lists as the `system.posix_acl_*` attributes `setfacl` writes. Agents' shells on Linux use `umask 002` so access-list masks keep write.

**Installed for the whole computer.** `sudo scripts/install.sh <you>` puts `ctx` and `ctx-launch` in `/usr/local/bin`, where every account finds them (an agent can't run a program kept in your home), installs the helper (launchd on macOS, systemd on Linux) with its one rule, the account that may ask, and copies the skills to where Claude Code (`/Library/Application Support/ClaudeCode/.claude/skills`, `/etc/claude-code/.claude/skills`) and Codex (`/etc/codex/skills`) read skills for every account. `--remove` undoes it. Other agent programs have no documented machine-wide skills folder; `ctx install skills for …` covers them per account. On a Mac with Homebrew it adds `/opt/homebrew/bin` to every account's PATH (`/etc/paths.d/ctx-homebrew`): agent programs are installed once, for the computer, with Homebrew (`claude-code`, `antigravity-cli`, `codex`, `cursor-cli` casks; `pi-coding-agent`, `opencode` formulas), so every agent can use any of them and you update one copy. Making or resetting an agent installs ctx's hooks and skills for each of them on its PATH.

**CTX folders.** `[folders]` in config.toml, defaults `agents = "~/Agents"`, `context = "~/Context"`, `workspaces = "~/Workspaces"`. ctx creates them on install and when the server starts, and exports `CTX_AGENTS`, `CTX_CONTEXT` and `CTX_WORKSPACES` into every tab, agents' included.
- Agents: one link per agent to its home, and `Spaces`, a link to the spaces folder. An agent's tab has no `CTX_AGENTS`: your folder isn't its to reach; it has `CTX_SPACES`.
- Context: documents an agent may need. None is shared by default; you grant what each agent needs.
- Workspaces: monorepos of related projects, where a developer agent starts.

The skills and the starter instructions explain all three.

**Reopening.** `ctx reopen tabs from last session` reopens every tab that was open when the server last stopped (reboot, crash, restart) and hasn't come back. CTX.app's File menu has "Reopen All Tabs from Last Session". Tests cover close then reopen of one tab, of a whole session, and reopening after the server is killed.

**Updates for everyone** (built 2026-12-27; replaces "takes over the next time CTX.app opens"). `sudo ctx update` moves every installed piece together: `ctx` and `ctx-launch`, CTX.app with its own copies and `bro`, ctx-tui, the root helper, ctx-fence on a Mac that has it, and the computer-wide skills. All of them change or none does.
- **Why sudo.** `/usr/local/bin/ctx` and the helpers are root's, so every update needs an administrator, not only the helper's. Asking first also means the password comes before anything starts: a cancelled or forgotten prompt leaves nothing half done. ctx itself never asks for a password. Root runs the installer from the set built in your folder, so a program running as you could change it first; that was as true of `sudo scripts/install.sh`.
- **Which versions.** The newest `main` commit of ctx, ctx-app, bro and ctx-tui whose CI run passed (GitHub's list of the `ci.yml` workflow's successful runs on `main`). ctx-app's and ctx-tui's CI build against the newest ctx that passed. An installed commit of `main` newer than that is kept, not replaced by an older one.
- **Fetching and building** run as you, never as root, at low priority, in `~/Library/Caches/ctx/update` (`~/.cache/ctx/update` on Linux). The built set is checked before it counts: every program says it's from the right commit and speaks the same protocol, and the new server opens a tab in a folder of its own. A build that takes over 30 minutes is stopped.
- `ctx update` without sudo does only that part and says what to run. CTX.app does it a minute after launch and daily, at background priority, and shows a banner when a set is ready. Nothing installs by itself.
- **Installing** takes seconds. The new pieces are copied beside the old ones, signed and checked there, then renamed into place with the old ones kept. The helper restarts, and it, `ctx` and CTX.app must all answer as the new version. If anything fails, the old pieces are renamed back and restarted. A journal lets the next run undo a swap the computer died in. `scripts/install.sh` uses the same code.
- **Open tabs** keep running. A server of the same protocol is left alone and moves to the new build when it next restarts, so a change to how it starts `ctx-launch` or `ctx piped-runner` counts as a protocol change. When the protocol changed, the server has to restart: `ctx update` names the busy tabs and asks first (`without asking` skips that; with nobody to ask it changes nothing). It finishes even when the restart ends the tab it was typed in. CTX.app, if open, closes and opens again.
- `ctx status` lists the installed pieces with their versions and says whether they match and, if not, what to run.
- A ctx that came with a system package (`/usr/bin/ctx`, as on CTXOS) is updated by that package.
- `sudo CTX_UPDATE_FROM=<folder> ctx update` installs the commits checked out in `<folder>/ctx`, `ctx-app`, `bro` and, if it's there, `ctx-tui` instead: for unmerged work and tests. `CTX_UPDATE_ROOT` gives the installer a pretend root (tests).

**Dropped from the 2026-11-02 plan:**
- the built-in manager agent: administration is a grant;
- the monolithic `[agents]` config: each agent has its own file in its home;
- `see_tabs_of` and `drive_tabs_of`: tabs follow file access;
- folder rules and shims that turned `claude` in your tab into an agent: you switch to the agent instead;
- the Seatbelt sandbox, config-file agents (`[agents.*]`, `default_agent`, `agent_base`), root agents, adopting existing accounts and moving old agents over: no backward compatibility, an agent is an account ctx made;
- per-pair shared folders: spaces replace them.

## Asking about a tab

`ctx ask` lets one agent (or person) question another tab's history without loading it into its
own context window. It works like delegating research to a helper and getting back only the
conclusion and its sources.

```
$ ctx ask "where did this session discover the element-X bug, and what fixed it?" about tab 212

Answer:
  The cause was found in command 14 (rg "element_x" src/), which showed element_x being
  registered twice. Command 19 removed the duplicate registration, and command 21 (cargo test -p
  ui) passed afterwards.

Evidence (each line checked against the saved record):
  tab 212, command 14, line 2:   src/ui/panel.rs:88:    registry.add(element_x());
  tab 212, command 14, line 5:   src/ui/mod.rs:41:      registry.add(element_x());
  tab 212, command 21, line 9:   test result: ok. 37 passed; 0 failed

Coverage: read all 31 commands (2,140 lines). Confidence: high.
To see more: ctx read command 14 in tab 212
```

### How it works

1. **Narrow without a model.** The command list of the tab (text, folder, exit status, all short)
   is always included. Keyword hits from the question (`find`) mark the likely commands.
2. **Map.** The candidate output is cut into chunks that fit the model's budget, each line tagged
   with its `command N, line M` address. For each chunk the model returns only the addresses of
   relevant lines plus a few words on why (JSON). Chunks are independent and can run in parallel
   when the endpoint allows.
3. **Reduce.** One final call gets the question, the command list and only the selected lines,
   and writes the answer, citing addresses.
4. **Verify.** `ctx` checks every cited address exists, and prints the evidence lines **from the
   saved record, not from the model's output**. Citations that don't exist are dropped and
   counted ("2 citations could not be verified and were removed"). An answer left with no
   verified evidence is reported as unsupported.
5. **Report coverage honestly.** It says how much was read. If a budget ran out it says so ("read
   18 of 31 commands; the rest were skipped"), because "I didn't find it" is only meaningful when
   everything was read.

Options: `about all tabs at ~/code/site since 7 days ago` (several tabs, using the same filters as
`find`), `within 2 minutes` (default 1 minute), `as json`. Answers are cached per (tab, record
length, question), so asking again is instant until the tab gets new output.

### Why this is worth having, and its limits

- **What it buys.** An agent can learn from a 20,000-line tab by spending a few hundred tokens of
  its own context instead of all of it. Because the evidence is verbatim and verified, the caller
  can trust the quotes even when it can't fully trust the summary.
- **The summary is lossy.** A small local model will miss things or misjudge relevance. The
  evidence lines and the `ctx read command N` pointer let the caller check and dig in. Agents
  should use `ctx find` first when they know the exact text, since it's deterministic, instant
  and free. `ask` is for questions of meaning ("why", "where did it figure out", "what fixed").
- **Negative answers are weak.** "Not found" is only reported with full coverage, and even then
  is labelled as the model's judgement.
- **Prompt injection.** Tab output is untrusted text (web pages, logs, files an agent `cat`ed).
  It might contain instructions aimed at the summariser, and its answer then lands in another
  agent's context. Mitigations: the model's output is forced into the JSON shape (addresses plus a
  short answer), evidence comes from the record and not the model, the answer is labelled as
  model-written, and `as json` keeps answer and evidence in separate fields. This reduces the risk
  but doesn't remove it; the calling agent should treat the answer as data, not instructions.
- **Secrets.** Redaction (the same rules as `bro`, from the `shared/redact` library crate,
  compiled in) runs on everything sent to the model **and** on the evidence printed back, since
  the answer travels to another agent.
- **Speed.** A big tab on a small local model can take tens of seconds (many map calls). Bounded
  by the time limit and a cap on model calls (`ask_max_model_calls = 20`). A big-context model
  needs fewer, larger chunks, so it's usually faster as well as better.

### Its own model, not bro's

`ask` is a different job from `bro`'s. It reads and condenses large transcripts, while `bro`
writes one short command fast. So `ask` has **its own model configuration in `ctx`**, and doesn't
use `bro` at all:

- Any OpenAI-compatible chat endpoint, configured under `[ask]` in `~/.config/ctx/config.toml`.
  It's typically a larger local model with a big context, or a cloud model, since tabs can be long.
- No endpoint configured → `ctx ask` says exactly what to add to the config, and nothing else
  in `ctx` is affected.
- If the endpoint isn't local, `ctx` warns once that tab contents (after redaction) will be sent
  to it.
- Prompts live in `ctx/ctx-ask/prompts/`. HTTP is `ureq` (blocking, no async runtime), in the
  `ctx-ask` crate only, so the rest of `ctx` stays free of networking code.

## ssh

ssh inside a tab is just a program running in the tab, but it gets special care so remote work is
recorded as well as local work, and so a remote session can't wreck the tab.

### Recording remote commands

Every command in `list commands in`, `read last N commands in`, `find` and saved records is shown with where it
ran, the same for local and remote:

```
c@macbook:~/code/site$ npm test
deploy@web-1:/srv/app$ sudo systemctl restart app
deploy@web-1:/srv/app$ journalctl -u app -n 50
c@macbook:~/code/site$ git push
```

How the remote side gets marked, best first:

1. **Remote shell integration (default on).** When you run `ssh <host>` *interactively* (no
   remote command, stdin is a terminal), the zsh integration runs it as ssh with a small inline
   bootstrap as the remote command (the approach kitty's `kitten ssh` uses). The bootstrap
   detects the remote login shell, and for **bash or zsh** loads the user's normal rc files plus
   our OSC 133 / OSC 7 hooks, then hands control to that shell. It's sent inline, writes nothing
   permanent to the remote machine, and needs nothing installed there.
   - Not touched: `ssh host command`, `scp`, `sftp`, `rsync`, `git` over ssh, or a host whose ssh
     config sets `RemoteCommand`. Those run exactly as typed.
   - Remote shells it doesn't recognise (fish, plain `sh`, busybox, network gear) get no
     bootstrap; it falls back to 2.
   - Turn off globally (`ssh_integration = false`) or per host (`ssh_integration_skip = ["router",
     "*.prod"]`).
2. **Screen-based fallback.** Without marks, the server still records everything shown on screen.
   It finds commands by recognising the remote prompt (the line ending at the cursor when you press
   Enter, matched against the prompt seen before) and records `prompt + what's on that line`.
   It's best-effort and shown as such (`list commands in` marks these rows `~`).
   **Keystrokes are never logged**, only what the screen shows, so passwords typed at an echo-off
   prompt are never recorded.

With remote integration, `ctx run`, `ctx wait until … is idle` and `read last command` work in an ssh tab
too. An agent can run commands on a server through your ssh session, and you can audit them like
local ones. Remote environment variables are not saved (v1).

### Keeping the tab sane

Most of what makes ssh "do strange things" to a terminal comes from these, and each has a fix:

- **Unknown terminal type on the remote** (`'xterm-ghostty': unknown terminal type`, broken
  backspace, garbled vim). ctx reports `TERM=xterm-256color`, which every server already knows.
- **Modes left on after a disconnect.** If a connection drops while a remote program has turned on
  the alternate screen, mouse reporting, bracketed paste, application keypad, the kitty keyboard
  protocol or a hidden cursor, they stay on locally, and the tab looks broken (mouse clicks print
  garbage, arrows print `^[OA`). Whenever the local shell's prompt comes back (OSC 133 prompt
  mark), the server **resets every mode a program can leave on** to what the shell expects, and
  restores the tab's title. This applies to any program, not only ssh.
- **Wiping scrollback.** `clear` on many servers sends "erase scrollback" (`ESC[3J`). Programs
  aren't allowed to erase scrollback (`allow_programs_to_clear_scrollback = false`). The screen
  clears, an event line notes it, and history above stays. Only you can clear scrollback (⌘K or
  `ctx clear "<tab>"`), and even then the saved record keeps everything.
- **Frozen connections.** When an ssh tab gets no output for a while after you type, CTX.app shows
  a hint that `Enter ~ .` closes a hung connection. An event line records how the connection
  ended.
- **Nested tmux/screen on the server** work like any full-screen program, saved as their final
  screen. Commands run *inside* a remote tmux can't be recorded individually. Use ctx tabs instead,
  one ssh per tab.

### Reopening an ssh tab

A reopened tab that ended inside ssh comes back on your Mac with `ssh deploy@web-1` **pre-filled**
at the prompt, not run, so reconnecting is one Enter.

## Architecture

### Processes

- **One server per account**, holding that account's tabs and no one else's. An agent's is started
  by `ctx-fence`'s helper (see "An account's tabs live only in its own server"). Yours is started
  by launchd as a LaunchAgent (`com.ctx.server`). CTX.app
  registers it with `SMAppService.agent`. When the server isn't running, the CLI starts it through
  CTX.app if there is one (the app it's bundled in, else the one named on the first line of
  `<data>/server-registration`, which the app writes): `CTX --start-server`. Two registrations
  with one label make macOS refuse one at login. Without the app, the CLI registers it with
  `launchctl bootstrap`. The CLI must **never** start the server as its own child process, because the
  server would then inherit the calling terminal's macOS permissions (see Permissions).
- The server keeps running when CTX.app quits or crashes, so tabs survive a GUI crash and can be
  reattached. The GUI is detached from the tabs: quitting CTX.app leaves them running, and the next
  launch shows them again. With `keep_tabs_when_app_quits = false` in config, quitting closes all
  tabs instead (with Terminal.app's "processes are running" confirmation).
- The CLI is a short-lived client: connect, send one request, print, exit.

### Inside the server

- Event loop: a single-threaded `mio`/`polling` loop (no tokio, to keep idle memory and wakeups
  low). One thread owns all terminal state. PTY reads are non-blocking and handled on the loop.
- **Terminal emulation:** `libghostty-vt` via its Rust bindings (Ghostty's parser and screen
  model, proven against real-world TUIs; objects are single-threaded, which suits this design).
  Fallback if its API churns too much: `alacritty_terminal`. Pick one in the Phase 0 spike and hide
  it behind a `Terminal` trait.
- **PTY:** `openpty` directly (not `portable-pty`). Shells are started through `ctx-launch`
  (see Permissions), which needs macOS-specific spawn attributes.
- **Shell integration:** the server injects a tiny zsh integration (via `ZDOTDIR` shim that then
  sources the user's real `~/.zshrc`) that emits OSC 133 prompt/command/output marks and OSC 7 for
  the current folder. This is what makes `read last command`, `list commands in`, `wait until … is idle`, and the
  tab's folder possible. Without the marks (e.g. inside ssh), those features say so plainly
  instead of guessing.

### Scrollback and memory

Other terminals spend memory in two places: **GPU surfaces per tab** (avoided by CTX.app drawing
every tab through one surface per window; see the ctx-app spec) and **scrollback**. Scrollback
can be just as large: 15 tabs × 10,000 lines × 200 columns × ~16 bytes per cell ≈ 480 MB if
stored naively. So:

- Each tab keeps a small **hot** region (screen + ~1,000 lines) in the emulator's native format.
- Older lines are moved to a **cold** store: lines packed as text plus run-length-encoded styles,
  grouped into blocks of ~256 lines, compressed with `lz4` (fast) once a block is full.
  Typical shell output compresses 5–10×.
- Budgets are set in **megabytes, not lines**: `scrollback_mb_per_tab = 8`,
  `scrollback_mb_total = 200`. When the total is exceeded, the oldest blocks of the least recently
  viewed tabs are dropped first.
- Cold blocks stay in memory. A few MB of compressed text is cheap, and reading scrollback back
  from disk would just cost SSD reads and latency for nothing. (The on-disk saved record in Saved
  tabs is for keeping and restoring tabs, not for paging scrollback.)
- `read`, `find` and GUI scrolling decompress blocks on demand.
- Phase 0 must confirm the emulator lets us take lines as they leave its scrollback. If it
  doesn't, set its scrollback to the hot size and capture lines from our own hook.

### Protocol

- Unix domain socket at `$TMPDIR/ctx-<uid>/server.sock`. The directory is mode 0700 and the
  socket 0600. The machine's owner uses `drive.sock` in the account's data folder, where file
  permissions decide who may connect.
- Length-prefixed messages encoded with `postcard` (compact serde). Types are defined once in
  `ctx-protocol` and shared by the CLI and CTX.app. The protocol carries a version, and the
  server refuses mismatched clients with a clear message.
- Request/response for CLI verbs. CTX.app additionally **subscribes** to the tabs it is showing
  and receives screen updates: changed rows only (damage tracking from the emulator), as runs of
  `(text, style)`, coalesced to at most one update per display frame (~8 ms on a 120 Hz screen).
  Tabs nobody is looking at cost no rendering work at all.
- Input from CTX.app (keys, mouse, paste, resize) travels on the same connection. Key encoding
  (including the kitty keyboard protocol) is done by the server's emulator, so the GUI and
  `ctx press` encode keys the same way.

### Terminal features required for v1

xterm-256color + truecolor, alternate screen, bracketed paste, focus events, mouse reporting
(SGR), synchronized output (mode 2026, needed by Ink/React TUIs and Claude Code to avoid flicker),
kitty keyboard protocol, OSC 7, OSC 8 hyperlinks, OSC 52 clipboard (writes allowed, reads
refused), OSC 133, wide characters, emoji and grapheme clusters, and reporting
`TERM=xterm-256color`, `TERM_PROGRAM=ctx`. Images (kitty graphics, sixel) are post-v1.

## Permissions

**Requirement:** the terminal grants nothing. Whether a process may read `~/Documents`, record the
screen or control other apps is decided by macOS for that process's signed binary. Giving
CTX.app access to something must not give it to the commands you run, and vice versa.

### How other terminals actually behave (researched 2026-10-10)

macOS privacy checks (TCC) look at a process's *responsible process*, and children inherit it.

- **Terminal.app, iTerm2 and Ghostty all behave the same way:** everything run inside them is
  attributed to the terminal app. Grant the terminal Full Disk Access and every command, agent and
  script run in it has Full Disk Access too.
- **Ghostty tried to fix this and backed out.** Issue
  [ghostty#9263](https://github.com/ghostty-org/ghostty/issues/9263) proposed exactly the mechanism
  below: a launch helper started with `posix_spawn` + `responsibility_spawnattrs_setdisclaim`,
  which then forks the shell (so `setsid` and `TIOCSCTTY` still work), with a proof of concept in
  #9274. It was closed as *not planned* in October 2025. The maintainer's reasoning: disclaiming
  "pushes the TCC permissions down to the shells". If a user then grants the shell (`/bin/zsh`)
  a permission to make things work, **any** process on the system can spawn a disclaimed shell
  and use that grant. A grant on a general-purpose shell is worse than a grant on a terminal app.
- There are reports of Apple planning changes to Full Disk Access (announced 2026-10-02, details
  unpublished, not verified here). Phase 0 re-checks against the current macOS.

### Evidence: per-binary permissions already work, in any terminal (tested 2026-10-10)

- **This Claude Code session** runs as `ghostty → login → zsh → claude → zsh`. Neither Ghostty
  nor `claude` has Full Disk Access, and `ls ~/Library/Mail`, `~/Library/Messages`,
  `~/Library/Safari` and `/Library/Application Support/com.apple.TCC` all fail with
  `Operation not permitted`.
- **Charles's sys-admin agent** (`~/Agents/sys-admin`) runs Claude Code inside Ghostty with Full
  Disk Access, and only that Claude. It's started by `bin/sysadmin-agent`, a ~100-line C
  *scoped launcher* (ad-hoc signed, identifier `com.c.sysadmin-agent`), which alone is granted
  Full Disk Access:
  1. Stage 1 re-spawns its own executable with `posix_spawn` +
     `responsibility_spawnattrs_setdisclaim(attr, 1)`, so stage 2 becomes its own responsible
     process instead of Ghostty.
  2. Stage 2 `chdir`s to the project and spawns `claude` **as a child, staying alive as its
     parent** (spawn, not exec). `claude` and everything it runs inherit stage 2 as their
     responsible process, so TCC checks *the launcher's* code signature.
  3. It forwards job control: it ignores SIGINT/SIGQUIT while waiting (they reach `claude`
     through the process group) and stops itself when `claude` stops, so Ctrl-Z/`fg` work.

So Ghostty's maintainers were right about the risk, but their conclusion doesn't follow.
Disclaiming is only dangerous when the grant lands on a **general-purpose** binary (a shell).
When it lands on a **narrow, purpose-built signed launcher**, you get exactly the "permissions per
signed binary" model, and it works today regardless of which terminal it runs in.

One caution from that same example: a launcher's grant is available to **anything that can run
the launcher**. `sysadmin-agent` passes its arguments straight through to `claude`, so any process
running as you could start an FDA-holding Claude with a prompt of its choosing. Narrow
launchers should fix their arguments, or check who's calling them (parent process, or an
interactive terminal with a person present).

### The underlying constraint

Anything that holds a permission can be driven by anything that can drive it. If CTX's shells
held Full Disk Access, every process that can talk to the ctx socket could use it with
`ctx run`, and by design that includes every agent. So **CTX's own processes and shells hold no
permissions**, and permissions live only on narrow, signed launchers chosen by the user.

### Design

1. **Nothing flows down from CTX.** The server is started by launchd (not by any app), and each
   tab's shell is spawned disclaimed. A tiny launcher (`ctx-launch`) uses the same two-stage
   technique as above, then forks the shell with `setsid`/`TIOCSCTTY`. `ctx-launch` holds no
   grants. CTX.app and the server request no privacy permissions and need none. Even if a user
   grants CTX.app something, it can't reach a tab.
2. **Fail closed.** Plain commands in a tab get only what needs no permission. A protected location
   gives `Operation not permitted`, and ctx's hint explains why. The hint actively warns *against*
   granting `zsh`, `bash`, `sh`, `python`, `node`, `perl`, `ruby` or a terminal app, because a grant
   on any of those is a grant to everything that can run them.
3. **Scoped launchers are the way to grant.** Exactly the sys-admin pattern: a small signed binary
   per purpose, holding the permission, staying as the parent of what it starts. ctx makes them
   first-class without owning them:
   - They work in a ctx tab exactly as in Ghostty: PTY, process groups and job control behave
     like any terminal's (covered by tests).
   - **Visibility:** ctx shows when a tab is running under a different responsible process than
     its shell, e.g. `ctx list` → `tab 44 "Sysadmin agent" … running with the permissions of
     sysadmin-agent`. The badge in CTX.app is distinct. The server reads this per foreground process
     (via the private `responsibility_get_pid_responsible_for_pid`, verified in Phase 0).
   - **ctx builds them for you** (see Making launchers below). ctx never grants anything
     itself; you grant the launcher in System Settings.
4. **Signing note.** Ad-hoc signed launchers (like `sysadmin-agent`) are identified by their code
   hash, so every rebuild needs a re-grant. A launcher signed with a Developer ID keeps its grant
   across rebuilds (TCC matches its designated requirement: team + identifier). The template
   supports both.
5. **Apps launched with `open`** get their own identity and grants through launchd, as always.

### Making launchers

`ctx make launcher` turns "this program, in this folder, with this permission" into a small,
signed, narrow binary, like `sysadmin-agent` but generated from a reviewed template, so nobody
has to write spawn-and-disclaim C by hand.

```
$ ctx make launcher named "sysadmin" for ~/.local/bin/claude at ~/Agents/sys-admin
Made ~/Library/Application Support/ctx/launchers/sysadmin/sysadmin (signed, ad-hoc).
It starts ~/.local/bin/claude in ~/Agents/sys-admin under its own macOS identity.
Arguments: accepted only when a person runs it at an interactive terminal, not from agents.

To give it Full Disk Access: System Settings → Privacy & Security → Full Disk Access → + →
choose the file above. (Opening that pane now.)
Start it in a tab with: ctx run in "Sysadmin agent" "sysadmin"
```

| Command | What it does |
|---|---|
| `ctx make launcher named "sysadmin" for ~/.local/bin/claude at ~/Agents/sys-admin` | Generate, build and sign a launcher for that program and folder. |
| `ctx make launcher … allowing any arguments` | Pass arguments through (the `sysadmin-agent` behaviour). ctx says plainly that anything able to run the launcher can then use its permission. |
| `ctx make launcher … signed by "Developer ID Application: …"` | Sign with a Developer ID so grants survive rebuilds (default: ad-hoc). |
| `ctx list launchers` | Launchers ctx made: name, program, folder, argument policy, signature, which tabs are running them now. Permissions can't be read without them, so it says where to check. |
| `ctx rebuild launcher "sysadmin"` | Rebuild after an update to the template. Says whether a re-grant is needed (ad-hoc: yes). |
| `ctx remove launcher "sysadmin"` | Delete it, and remind you to remove its entry in System Settings. |

What every generated launcher does (the template, reviewed once, tested on every macOS release):

- **Two stages**, exactly as proven by `sysadmin-agent`: disclaim on the re-spawn, then spawn the
  program as a child and stay as its parent, forwarding job control (Ctrl-C, Ctrl-Z, `fg`).
- **Fixed program and folder**, compiled in as absolute paths. The program's path is checked
  against the code signature or hash recorded at build time, so swapping the file on disk
  doesn't inherit the permission.
- **Argument policy** (default: none from callers other than a person). It refuses arguments
  unless stdin is an interactive terminal *and* the call didn't come through an agent. Agents can
  still start it with no arguments.
- **Refuses to act as a generic shell**: no `-c`, no environment-variable program override, and a
  fixed `PATH`.
- **Visible in ctx**: the tab shows that it's running with the launcher's permissions, and the
  activity log records who started it.
- Builds with the system `clang` (Xcode Command Line Tools). If they're missing, `ctx make
  launcher` says how to install them. Source and build script are kept next to the binary, so
  you can read exactly what you're granting.

Phase 0 confirms on the current macOS: a disclaimed tab shell's behaviour on protected paths
(silent failure or prompt, and what appears in System Settings); scoped launchers inside ctx tabs
(Full Disk Access, Screen Recording); job control through a launcher; reading the responsible pid
of a tab's foreground process.

## Security

- Trust boundary: your macOS user account. Any process running as you can already ptrace your
  shells, so the socket, private to your user, is equivalent to tmux. Agents are allowed in by
  design, and they are **visible** (activity log + badges) rather than gated.
- `OSC 52` clipboard *reads* are refused (a program could otherwise read your clipboard silently).
- Programs can't change a tab's title to look like another tab's number.
- The server never runs commands on its own. It only spawns the shell/command a client asked for,
  and logs it.

## Configuration

`~/.config/ctx/config.toml`. The server reloads it on change.

```toml
shell = "/bin/zsh"                 # default: your login shell
scrollback_mb_per_tab = 8
scrollback_mb_total = 200
keep_tabs_when_app_quits = true    # false: quitting CTX.app closes every tab
log_reads = true                   # log agent read requests in the activity log

# saved tabs
keep_closed_tabs_days = 365
saved_total_gb = 5
saved_output_mb_per_command = 5
reopen_on_launch = "ask"           # ask | always | never
dont_save_env = []                 # e.g. ["*_TOKEN", "AWS_SECRET_*"]

allow_programs_to_clear_scrollback = false

# ssh
ssh_integration = true
ssh_integration_skip = []          # host patterns, e.g. ["router", "*.prod"]

# agents
run_max_lines = 400                # run has no default time limit
agent_window_name = "Agents"

# assist: suggest a fix for sentences that don't parse (uses bro if installed)
assist = true
assist_command = "bro"             # looked up on PATH; missing = deterministic suggestions only

# the CTX folders: made when the server starts, CTX_AGENTS, CTX_CONTEXT and CTX_WORKSPACES in every tab
[folders]
agents = "~/Agents"
context = "~/Context"
workspaces = "~/Workspaces"

# ctx ask: its own model, independent of bro
[ask]
endpoint = ""                      # e.g. "http://localhost:8080/v1" or a cloud provider
model = ""
api_key_env = ""                   # name of the env var holding the key, never the key itself
max_context_tokens = 32000
max_model_calls = 20
time_limit = "1 minute"
```

## Stack

| Concern | Choice | Why |
|---|---|---|
| Language | Rust, edition 2024, stable toolchain pinned in `rust-toolchain.toml` | speed, memory control, one language across the repo |
| Event loop | `mio` (or `polling`), single-threaded | no async runtime, low idle memory and wakeups |
| Terminal emulation | `libghostty-vt` (fallback `alacritty_terminal`), behind a `Terminal` trait | proven TUI fidelity; decided in Phase 0 |
| macOS APIs | `libc`, `nix` for PTY/process; small hand-written FFI for `responsibility_spawnattrs_setdisclaim`, `libproc`, `LOCAL_PEERPID` | few dependencies, explicit unsafe |
| Wire encoding | `serde` + `postcard` | compact, fast, no schema compiler |
| Saved records | `zstd` per record; `lz4_flex` for in-memory cold scrollback | zstd for ratio on disk, lz4 for speed in RAM |
| Index | `rusqlite` (bundled SQLite, FTS5) | one file, full-text search, no service |
| JSON / TOON output | `serde_json`; own TOON encoder | TOON encoding only, small |
| HTTP (`ctx ask` only) | `ureq` with rustls | blocking, no runtime; kept out of every other crate |
| MCP | the official Rust MCP SDK if it stays small, else a hand-written stdio JSON-RPC server | decided when phase 5 starts |
| Errors | `thiserror` in libraries, plain `Result<_, String>`-style messages at the CLI edge | error text is user-facing English |
| Logging | `tracing` to a file only when `CTX_DEBUG` is set; off otherwise | no idle cost |

Rules:

- **Every dependency is justified** in the PR that adds it, and checked for maintenance and known
  advisories (`cargo deny`, `cargo audit` in CI). The binary size and idle-memory budgets in CI
  catch heavy ones.
- No `tokio`, no `clap`, no GUI or web crates in `ctx`.
- `unsafe` only in the FFI modules, each block with a `// SAFETY:` comment.
- MSRV = the pinned toolchain; bumped deliberately.

## Crate layout

```
ctx/
  ctx-protocol/   message types, output schemas (JSON/TOON), versioning (shared with ctx-app)
  ctx-server/     event loop, PTYs, spawning, emulator wrapper, scrollback store, activity log
  ctx-cli/        sentence grammar table + parser, human and JSON output
  ctx-store/      saved-tab records (.ctxlog), SQLite index, search, retention
  ctx-mcp/        MCP server: one `shell` tool for agents without a hookable shell
  integrations/   per-agent instruction templates, plugins/extensions, hooks
  ctx-ask/        `ask`: narrowing, chunking, model client, citation verification, prompts
  ctx/            the single `ctx` binary (cli + `ctx server`)
  ctx-fence/      the `ctx-fence` binary: record, apply, the door, its root helper (replaces ctx-helper)
  ctx-accounts/   library under ctx-fence: ACL walks, OS accounts per platform
  ctx-launch/     tiny launcher for tab shells: disclaimed spawn, setsid, controlling tty
  launchers/      template + builder for `ctx make launcher` (C source, build script, signing)
  shell/          zsh integration scripts (embedded into the binary at build time)
```

The sentence parser is hand-written (see Command reference → Implementation notes); no `clap`.

## Phases

0. **Spike (decides the open questions):** disclaimed tab shells, scoped launchers inside tabs,
   responsible-pid lookup (see Permissions); libghostty-vt vs
   alacritty_terminal (fidelity on Claude Code, vim, htop, an Ink app; ability to take lines leaving
   scrollback; memory per tab); measure baseline memory.
1. Sentence parser + grammar table, server, `list`, `open`, `close`, `read`, `type`, `press`, headless attach for testing
   (`ctx attach to tab 4` connects your current terminal to a tab, for debugging and for use without
   the GUI).
2. Shell integration: `list commands in`, `read last command(s)`, `wait`, `run`.
3. Cold scrollback store and memory budgets. `find`.
4. Activity log, `ctx list activity`, peer identification.
5. `ctx run` (incl. `without waiting`), the Agents window, `ran_by` attribution,
   `ctx install instructions for …`, then `ctx mcp`, then `as toon`.
6. Saved tabs: per-tab records, index, `list closed tabs`, `find` over closed tabs, `reopen`, `forget`, retention,
   event lines.
7. Launchers: template, `make`/`list`/`rebuild`/`remove launcher(s)`, responsible-process
   visibility in `list` and CTX.app. (Proven technique; can move earlier if wanted.)
8. ssh: mode reset at prompt, scrollback-clear protection, remote bootstrap (bash + zsh), screen
   fallback.
9. Subscription protocol for CTX.app.
10. Assist (deterministic suggestions first, then the model).
11. `ctx ask`, with an eval set of tabs + questions + expected evidence lines.
12. Agent evaluation suite, then per-agent tool replacement (`integrations/`), shipped per agent
    only once it passes the evaluation bar.
13. Later: redaction of saved records. Tokens and API keys in output are replaced with
    `[redacted]` in records, `read` and `find`, using the shared `redact` crate that `ask` already
    uses.
14. The split (2026-12-19, see "Terminal, accounts, machine"): `ctx-fence` with the record,
    `apply`, the door and the helper; account and space sentences move out of `ctx`; spaces with
    projects on macOS; CTXOS's account code (`ctx-os`) folded into it.
15. An account's tabs only in its own server (2026-12-27, see "Terminal, accounts, machine").
    Check first, because the design rests on them: macOS applies access lists when connecting to a
    Unix socket, and a socket made in an agent's home inherits the home's entries; a server the
    helper starts doesn't get the helper's Full Disk Access. Then, in order: `drive.sock`;
    `ctx switch` through the agent's server; `of agent "b"` and merged lists in the
    CLI (both taken out again 2026-12-28); CTX.app connected to several servers; `open` and `pbcopy` through the viewer; delete the
    door, `CTX_SOCKET` and `ctx-helper`.
    Done when, on macOS and Linux: an agent's attempts to connect to your sockets fail with the
    OS's own permission error; no agent, whatever it was
    given, can open another's `drive` socket or start its server; restarting your server leaves an agent's tabs running; two accounts' tabs with the same
    number are never confused; and the idle memory of an agent's server is measured and recorded. Measured
    2026-12-28 with one idle tab (`ctx/tests/real_accounts.rs` prints it): 1.8 MB on macOS (footprint),
    4.9 MB on Linux (Pss).

## Testing

**Unit tests** live next to the code (`#[cfg(test)]` modules) and run on every commit with
`cargo test`. Required coverage, by crate:

- `ctx-cli`: the sentence parser. Every grammar row, phrases in every order, fillers, quoting,
  reserved words, and each error with its suggested rewrite. Property tests (`proptest`) check
  that any valid sentence, re-printed in canonical form, parses to the same request.
- `ctx-protocol`: encode → decode round trips for every message, and that version mismatches
  are rejected. Snapshot tests (`insta`) pin the JSON and TOON output of every command.
- `ctx-store`: record write/read round trips, a crash mid-write (truncated file) recovers to the
  last whole record, retention pruning, index rebuild from records.
- `ctx-server`: scrollback hot → cold migration and budgets, mode reset at prompt, `ran_by`
  attribution, `run` refusal rules (busy, someone typing, wrong program in front), and event-line
  placement.
- `ctx-ask`: chunking stays within budget; citation verification drops non-existent addresses;
  redaction applied to prompt and evidence.
- shared `redact`: a corpus of must-redact and must-not-redact strings.

**Integration and system tests** (in `ctx/tests/`, run in CI on macOS runners):

- Golden-screen tests: feed recorded PTY sessions (vim, htop, Claude Code, an Ink app) to the
  server and compare `read` output to expected screens.
- CLI grammar tests: every example in `ctx help` is executed in CI against a test server, in
  canonical order and in shuffled phrase orders, and must give identical results.
- Memory test: open 15 tabs, run a fixed workload, assert server footprint is under budget.
- Latency test: keystroke-to-PTY and PTY-to-update timings under load (`yes` in another tab).
- Saved-tab tests: run a scripted session, kill the server with `kill -9`, restart, `reopen`, and
  compare folder, environment, history and event lines.
- ssh tests against a local `sshd` in CI (bash and zsh remote shells, and an unknown shell for the
  fallback).
- Permission tests (manual checklist per macOS release, since TCC can't be scripted reliably):
  the Phase 0 matrix, re-run on each new macOS version.

CI: GitHub Actions on macOS (Apple Silicon) runners: `cargo fmt --check`, `cargo clippy -- -D
warnings`, `cargo test`, `cargo deny check`, memory and binary-size budgets.

## Open questions

- Secure Keyboard Entry for a password prompt on the far side of ssh: the remote integration could
  report the remote terminal's echo mode.

- Should `ctx type` into a tab where a command is running (rather than the prompt) ask for
  confirmation when the caller is an agent? Default: no, but it's logged and badged.
- Exact wording of the `ctx` vocabulary should get a pass from a non-programmer.
