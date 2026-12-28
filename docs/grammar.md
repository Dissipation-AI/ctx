# ctx grammar

_Generated from `ctx-cli/src/grammar.rs`. Don't edit by hand._

Every `ctx` command is a sentence: a verb, then phrases, each introduced by its word, in any order.
The one unlabelled value is the verb's object. `the`, `a` and `an` are ignored before words ctx knows.
Help, errors and the activity log print the canonical order shown here.

A tab is its name in quotes, `tab <number>`, or `this tab`. A window is `window <number>` or `window "<name>"`.

## Seeing what's there

### `list`

List open tabs, closed tabs, a tab's commands, the activity log, launchers or agents.

```
ctx list tabs|closed tabs|commands|activity|launchers|agents [in "<tab>"] [by me|<agent>] [since <number> minutes|hours|days ago] [up to <number>] [as json|toon]
```

- `ctx list tabs`: Every open window and its tabs: number, name, folder, what's running, idle or busy, unread output.
- `ctx list closed tabs`: Saved tabs that aren't running any more. Newest 20; `up to 100` for more.
- `ctx list commands in "Dev server"`: Commands run in that tab: where, exit status, start time, duration. No output.
- `ctx list activity by claude since 1 hour ago`: The activity log: who did what to which tab, newest first.
- `ctx list launchers`: Scoped launchers ctx made, and which tabs are running them now.
- `ctx list agents`: The agents (accounts in ctx-agents): administrators, grants, spaces, limits and tabs.

### `read`

Print what's in a tab: the screen, recent lines, or commands with their output.

```
ctx read ["<tab>" | everything | last <number> lines | last command | last <number> commands | command <number>] [in "<tab>"] [with colors] [up to <number> lines] [as json|toon]
```

- `ctx read "Dev server"`: What's on screen in that tab right now, as plain text.
- `ctx read last 200 lines in "Dev server"`: The last 200 lines, including scrollback.
- `ctx read everything in "Dev server"`: All of it.
- `ctx read last command in "Dev server"`: Only the most recent command and its output.
- `ctx read last 3 commands in "Dev server"`: The last 3 commands with their outputs, exit statuses and times.
- `ctx read command 14 in tab 212`: One specific command and its output. Cite a line as `tab 212, command 14, line 3`.

### `find`

Search every tab, open and closed: names, commands and output.

```
ctx find "<text>" [in "<tab>"] [at <folder>] [by me|<agent>] [since <number> minutes|hours|days ago] [up to <number> results] [as json|toon]
```

- `ctx find "cargo publish"`: Search every tab, open and closed. Newest first, with surrounding lines.
- `ctx find "deploy" in "Dev server"`: …only in that tab.
- `ctx find "deploy" at ~/code/site by claude since 30 days ago`: …narrowed by folder, by who ran the command, and by date.

### `ask`

Have a language model read a tab and answer with the exact lines that support it.

```
ctx ask "<text>" [about "<tab>" or all tabs] [at <folder>] [by me|<agent>] [since <number> minutes|hours|days ago] [within <number> seconds|minutes|hours] [as json|toon]
```

- `ctx ask "where did this session discover why the auth test fails?" about tab 212`: A short answer plus the exact, checked lines that support it.
- `ctx ask "which command fixed the build?" about all tabs at ~/code/site since 7 days ago`: Ask about several tabs at once.

### `status`

Installed versions and whether they match; the server's uptime, memory per tab, socket path.

```
ctx status [as json|toon]
```

- `ctx status`: Installed versions and whether they match; the server's uptime, memory per tab, socket path.

## Opening, closing and arranging

### `open`

Open a window or a tab.

```
ctx open window|tab [in window <number or name>] [at <folder>] [named "<name>"] [like "<tab>"] [under "<tab>"] [as json|toon]
```

- `ctx open window`: A new window with one tab in your home folder.
- `ctx open window at ~/code/site`: …starting in that folder.
- `ctx open tab`: A new tab in the current window (the Agents window for agents).
- `ctx open tab in window 2 at ~/code/site named "Dev server"`: Any combination of window, folder and name. Prints the new tab's number.
- `ctx open tab like "Dev server"`: A copy beside it: same folder, exported variables and history, without what it's running.
- `ctx open tab under "Dev server" named "Dev server logs"`: A child of that tab, shown under it in the tab tree and kept beside it in its window.

### `close`

Close a tab or a window. Asks first if something is running.

```
ctx close "<tab>" or window <number> [without asking] [as json|toon]
```

- `ctx close "Dev server"`: Close that tab. Asks first if something is running.
- `ctx close window 2`: Close a window and all its tabs. Same rule.
- `ctx close "Dev server" without asking`: Don't ask.

### `rename`

Name or rename a tab or a window.

```
ctx rename "<tab>" or window <number> [to "<name>"] [as json|toon]
```

- `ctx rename "auth" to "Claude - auth refactor"`: Name or rename a tab.
- `ctx rename window 2 to "Work"`: Name a window.

### `move`

Move a tab to another window.

```
ctx move "<tab>" [to window <number or name>] [position <number>] [as json|toon]
```

- `ctx move "Dev server" to window 2`: Move a tab to the end of another window.
- `ctx move "Dev server" to window 2 position 1`: …and choose its place.
- `ctx move "Dev server" to new window`: Give a tab a window of its own.

### `clear`

Clear a tab's screen and scrollback (the saved record keeps everything).

```
ctx clear "<tab>" [as json|toon]
```

- `ctx clear "Dev server"`: Clear the screen and scrollback. The saved record keeps everything.

### `reopen`

Bring back a closed tab with its number, name, folder and environment.

```
ctx reopen "<tab>" [as json|toon]
```

- `ctx reopen tab 40`: Bring back closed tab 40 as tab 40, with its name, folder and environment.
- `ctx reopen tabs from last session`: Every tab that was open when the server last stopped (reboot, crash, restart), back in its window.

### `forget`

Permanently delete a closed tab's saved record.

```
ctx forget "<tab>" [without asking] [as json|toon]
```

- `ctx forget tab 40`: Permanently delete a closed tab's saved record. Asks first.

## Doing things in a tab

### `run`

Run a shell command at a tab's prompt, wait for it, print its output and exit with its exit status.

```
ctx run [in "<tab>"] ["<text>"] [with colors] [up to <number> lines] [within <number> seconds|minutes|hours] [without waiting] [as json|toon]
```

- `ctx run in "Dev server" "npm test"`: The way to run a shell command: runs it at the tab's prompt, waits, prints its output, exits with its exit status.
- `ctx run in "Dev server" "npm run dev" without waiting`: Start a long-running command and return immediately.
- `ctx run in "Build" "cargo build" within 10 minutes`: Stop waiting after 10 minutes; the command keeps running in the tab.

### `type`

Type text into the program running in a tab, exactly as if typed.

```
ctx type "<text>" [into "<tab>"] [then press <key>] [as json|toon]
```

- `ctx type "print(df.head())" into "Python"`: Type into whatever program is running in the tab. Doesn't press Enter.
- `ctx type "yes" into "Dev server" then press enter`: …and press Enter.

### `press`

Press a key or a combination in a tab.

```
ctx press <key> [then <key>…] [in "<tab>"] [as json|toon]
```

- `ctx press ctrl-c in "Dev server"`: Press a key or combination: enter, escape, tab, up, ctrl-c, ctrl-d, f5…
- `ctx press escape then enter in "Editor"`: Several keys in order.

### `wait`

Wait for something to happen in a tab instead of polling.

```
ctx wait [until "<tab>" is idle|shows "<text>"|is quiet for <duration>] [within <number> seconds|minutes|hours] [as json|toon]
```

- `ctx wait until "Dev server" is idle`: Wait for the running command to finish. Prints its exit status.
- `ctx wait until "Dev server" shows "Listening on"`: Wait for that text to appear in the output.
- `ctx wait until "Dev server" is quiet for 2 seconds`: Wait until there's been no new output for 2 seconds.

### `show`

Bring a tab to the front in CTX.app.

```
ctx show "<tab>" [as json|toon]
```

- `ctx show "Dev server"`: Bring that tab to the front in CTX.app (opening its window if needed).

### `attach`

Connect this terminal to a tab (no GUI needed). Press ctrl-] to detach.

```
ctx attach [to "<tab>"]
```

- `ctx attach to tab 4`: Use a tab from this terminal. Press ctrl-] to detach; the tab keeps running.

## For agents

### `install`

Route an agent's shell tool through ctx tabs (hooks), add ctx's skills, or write ctx's instruction block.

```
ctx install hooks|skills|instructions [for claude|codex|gemini|antigravity|cursor|pi|opencode|agents] [at <folder>] [as json|toon]
```

- `ctx install hooks for claude`: Installs ctx's Claude Code plugin for you (`claude plugin install`): Bash runs in a tab per session.
- `ctx install hooks for antigravity`: Installs ctx's Antigravity plugin (`agy plugin install`): run_command runs in a tab per conversation.
- `ctx install hooks for codex`: Also cursor, pi and opencode, each through its own plugin registry (Cursor: its hooks.json).
- `ctx install hooks for claude at ~/code/site`: Only for that project (Claude's local scope).
- `ctx install hooks`: For every one of those agents whose program is on your PATH. Also `ctx install skills`.
- `ctx install skills for claude`: Installs ctx's skills (using ctx, interactive programs in tabs). Any hook agent; `at <folder>` for one project.
- `ctx install instructions for claude`: Writes to ~/.claude/CLAUDE.md, between ctx's markers.
- `ctx install instructions for codex`: Writes to ~/.codex/AGENTS.md.
- `ctx install instructions for gemini`: Writes to ~/.gemini/GEMINI.md.
- `ctx install instructions for agents at ~/code/site`: Writes to that project's AGENTS.md (or CLAUDE.md if that's what it uses).

### `remove`

Remove ctx's hooks, skills or instruction block, or delete a launcher.

```
ctx remove hooks|skills|instructions|launcher [for claude|codex|gemini|antigravity|cursor|pi|opencode|agents] [at <folder>] [as json|toon]
```

- `ctx remove hooks for antigravity`: Uninstall ctx's plugin; the agent's shell is its own again.
- `ctx remove skills for cursor`: Remove ctx's skills; the hook, if any, stays.
- `ctx remove instructions for claude`: Remove the block; nothing outside ctx's markers is touched.
- `ctx remove launcher "sysadmin"`: Delete a launcher, and remind you to remove its entry in System Settings.

### `mcp`

Serve ctx to an agent over MCP (stdin and stdout). Started by the agent, not typed.

```
ctx mcp
```

- `ctx mcp`: Run the MCP server: one `shell` tool whose commands run in a ctx tab.

## Permissions: scoped launchers

### `make`

Build a small signed launcher that holds a macOS permission for one program in one folder.

```
ctx make launcher [named "<name>"] [for <program>] [at <folder>] [allowing any arguments] [signed by "<name>"] [as json|toon]
```

- `ctx make launcher named "sysadmin" for ~/.local/bin/claude at ~/Agents/sys-admin`: Generate, build and sign a launcher for that program and folder.
- `ctx make launcher named "sysadmin" for ~/.local/bin/claude at ~/Agents/sys-admin allowing any arguments`: Pass arguments through.

### `rebuild`

Rebuild a launcher from the current template.

```
ctx rebuild launcher [as json|toon]
```

- `ctx rebuild launcher "sysadmin"`: Rebuild after a ctx update. Says whether a re-grant is needed.

## Other

### `restart`

Restart the ctx server (after an update). Open tabs are interrupted and can be reopened.

```
ctx restart server [without asking] [as json|toon]
```

- `ctx restart server`: Restart the server, e.g. after installing a new ctx. Asks first if tabs are open.

### `update`

Update every installed piece of ctx together: ctx, CTX.app and the root helper.

```
ctx update [without asking] [as json|toon]
```

- `ctx update`: Build the newest versions that passed CI and check them, without installing. `sudo ctx update` installs them, all together or not at all.

### `help`

Example sentences for every verb, or one verb in detail.

```
ctx help ["<text>"]
```

- `ctx help`: One page of example sentences.
- `ctx help run`: One verb in detail.

## Agents: each is its own account; the OS's file permissions decide what it reaches

- `ctx make agent named "email-agent"`: A new agent: its own account and private home (/Users/email-agent; ~/Agents/email-agent links to it), with ctx's hooks and skills for its agent programs.
- `ctx switch to agent "email-agent"`: Open a tab as the agent, in its home (like su). Run claude, codex, pi… there.
- `ctx switch tab 5 to agent "email-agent"`: Tab 5 becomes the agent's: its tab opens in that place, and tab 5 closes if nothing is running in it.
- `ctx allow agent "email-agent" to read ~/Context/career`: Let it read that folder (an access-list entry).
- `ctx allow agent "foreman" to write agent "email-agent"`: Make foreman an administrator of email-agent.
- `ctx allow every agent to read ~/Context/style-guide.md`: Every agent may read it.
- `ctx forbid agent "email-agent" to write ~/Context/career`: Take write back; reading stays.
- `ctx forbid agent "email-agent" to read ~/Context/career`: Take all access back.
- `ctx show agent "email-agent"`: Its account, administrators, grants, limits and tabs.
- `ctx limit agent "email-agent" to 8 GB of memory`: Also: 200 processes, low priority, normal priority, nothing.
- `ctx rename agent "email-agent" to "Email"`: The full name shown beside the account name.
- `ctx lock agent "email-agent"`: Stop everything it runs, and let nothing start as it (no tab, login or scheduled job) until it's unlocked. Its files stay.
- `ctx unlock agent "email-agent"`: It may start again; nothing it ran is restarted.
- `ctx reset agent "email-agent"`: Rewrite its ctx-agent.toml as yours, with the defaults (after it replaced the file).
- `ctx set up agent "email-agent"`: Install ctx's hooks and skills for each agent program it can run (done when it's made; again after you add or update one).
- `ctx remove agent "email-agent"`: Delete the account; its home stays. Add `with its files` to trash it too.
- `ctx make space named "research"`: A folder agents work in together: only the agents you add, and you, may use it.
- `ctx add agent "email-agent" to space "research"`: It may read and write the space (its new tabs).
- `ctx take agent "email-agent" out of space "research"`: It may no longer use the space.
- `ctx list spaces`: Every space, its folder and the agents in it.
- `ctx remove space "research"`: Delete the space's group; its folder stays. Add `with its files` to trash it.

## Sessions: every harness's sessions in one format, to read, follow and review blind

- `ctx list sessions by claude at ~/code/site up to 20`: Agent sessions from every harness (claude, antigravity, pi, codex, ctx-harness), newest first.
- `ctx show session "4db0312f"`: A session as text: the conversation, each tool call and some of its output.
- `ctx follow session "4db0312f"`: The same, printed as the session goes on (subagent tabs run this).
- `ctx export session "4db0312f" blind`: The session in ctx's one format (JSON Lines); `blind` strips what tells which harness or model made it.
- `ctx review session "4db0312f" with "gemini-3.8-flash"`: A model reviews the blind session against a fixed rubric (the model from [review] in the config).

## Values

- "<tab>"
- window <number or name>
- <folder>
- <number>
- <number> seconds|minutes|hours
- <number> minutes|hours|days ago
- "<text>"
- <key>
- json|toon
- me|<agent>

Keys: enter, escape, tab, backspace, delete, space, up, down, left, right, home, end, pageup, pagedown, insert, f1–f12, any single character, with `ctrl-`, `alt-`, `shift-` or `cmd-` in front (`ctrl-c`, `shift-tab`).

## Reserved words

Tab and window names must contain a letter and can't be exactly one of these words:

`a`, `about`, `activity`, `agents`, `ago`, `all`, `allowing`, `an`, `antigravity`, `any`, `arguments`, `as`, `ask`, `asking`, `at`, `attach`, `by`, `clear`, `close`, `closed`, `colors`, `command`, `commands`, `cursor`, `day`, `days`, `everything`, `find`, `for`, `forget`, `help`, `hooks`, `hour`, `hours`, `idle`, `in`, `install`, `instructions`, `into`, `is`, `json`, `last`, `launcher`, `launchers`, `like`, `line`, `lines`, `list`, `make`, `mcp`, `me`, `minute`, `minutes`, `month`, `months`, `move`, `named`, `open`, `opencode`, `pi`, `position`, `press`, `quiet`, `read`, `rebuild`, `remove`, `rename`, `reopen`, `restart`, `results`, `run`, `screen`, `second`, `seconds`, `server`, `show`, `shows`, `signed`, `since`, `skills`, `status`, `tab`, `tabs`, `the`, `then`, `this`, `to`, `today`, `toon`, `type`, `under`, `until`, `up`, `update`, `wait`, `waiting`, `week`, `weeks`, `window`, `with`, `within`, `without`, `yesterday`

## Exit status

0 on success, 1 for something you can fix (no such tab, a sentence that didn't parse), 2 if the server couldn't be reached, 3 if a time limit ran out. `ctx run` exits with the command's own exit status.
