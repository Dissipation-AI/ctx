---
name: using-ctx
description: Reads and drives ctx tabs other than your own - the named, recorded shells people watch in CTX.app. Use when the task names a ctx tab or mentions ctx or CTX.app, when you must read, stop or restart a program in a tab that someone else opened, when you look for commands that were run earlier, or when a shell call returns a ctx message such as `Tab N "…" is running …; open another tab`.
---

# Working with ctx tabs

ctx is a terminal whose server keeps every shell as a **tab** with a number and a name. Tabs keep their folder, variables and running program, and every command and its output is recorded. The `ctx` CLI takes English sentences, never flags: `ctx help` lists them, `ctx help <verb>` gives one verb's grammar.

## Your own shell

If ctx's hook is installed, your shell tool already runs each command in a tab named for your session (`Claude 4db0312f`, `Antigravity 8c1e…`). The tool reports "a pre-tool hook changed the arguments" each time; that is the hook, and it's expected. Plain commands work as usual and the tab keeps your folder and exported variables between calls. A background command gets its own copy of the tab, so a server you start keeps running after you finish. You don't need ctx sentences for ordinary work.

### More terminals of your own: `CTX_SHELL`

Start a command with `CTX_SHELL=<label>` to run it in another terminal of your session, `<session tab> - <label>`, opened on first use with your folder and exported variables, and kept between calls like your main one:

```
CTX_SHELL=web cd site && bun run build        # a terminal for the site, its own folder
CTX_SHELL=api cd api && source .venv/bin/activate
CTX_SHELL=api pytest -x                        # still in api/, venv still active
```

A terminal busy with a running program refuses the call (pick another label, or `ctx read`/`ctx wait` it; type into a REPL with the `interactive-programs` skill). A background command's note says which label reaches its tab. Each terminal keeps its own folder.

## CTX folders

Every tab has these folders in its environment:
- `$CTX_AGENTS` (`~/Agents`, the user's tabs only): a link per agent to its private home, with its CLAUDE.md or AGENTS.md, and `Spaces`.
- `$CTX_SPACES`: spaces, folders shared by the agents that are members of each (agents' tabs too).
- `$CTX_CONTEXT` (`~/Context`): the user's documents (resumes, tickets, calendars, PDFs). Read only what the task needs.
- `$CTX_WORKSPACES` (`~/Workspaces`): monorepos of related projects.

When you look for a project, an agent or a document, look in these first, not all over the home folder.

## Sentences for other tabs

Quote tab names; `tab 4` for a number.

```
ctx list tabs                                    every tab, what it runs (busy/idle), unread output
ctx read last 40 lines in "Dev server - site"    recent output, scrollback included
ctx read last 3 commands in "Dev server - site"  commands with their output, exit status and time
ctx press ctrl-c in "Dev server - site"          stop what it is running
ctx wait until "Dev server - site" is idle within 30 seconds
ctx run in "Dev server - site" "bun run dev" without waiting
ctx wait until "Dev server - site" shows "Local:" within 1 minutes
ctx open tab named "Tests - site" at /abs/folder
ctx find "Traceback" since 1 hour ago           search every tab, open or closed
```

Chain sentences with `&&` to save round trips. `run` waits for the command and prints its output (`within 10 minutes` caps the wait; the command keeps running). A tab keeps the folder it was left in, so use absolute paths.

### Restarting a program in someone's tab

Read why it failed, fix the code, then restart it in the same tab, so the user's tab keeps serving:

```
ctx read last 40 lines in "Dev server - site"
ctx press ctrl-c in "Dev server - site" && ctx wait until "Dev server - site" is idle within 30 seconds
ctx run in "Dev server - site" "<the command it was running>" without waiting && ctx wait until "Dev server - site" shows "<its ready line>" within 1 minutes
```

`ctx read last 3 commands in "<tab>"` shows the exact command it was started with.

## More

- A ctx message makes the shell look broken (`Tab N … is running`, output cut short, `Operation not permitted`, a refused name): [reference/troubleshooting.md](reference/troubleshooting.md)
- Claude Code auto mode denies or questions a ctx call: [reference/auto-mode.md](reference/auto-mode.md)
- Long jobs in their own tab, reusing what earlier agents ran, keeping output small, arranging tabs and windows for the user: [reference/layout-and-records.md](reference/layout-and-records.md)
- You run as an agent's account (`$CTX_AGENT` is set), something is "Permission denied", or you share files, make agents or hand the user a link or file: [reference/agents.md](reference/agents.md)
- Driving a REPL, debugger, console or wizard: the `interactive-programs` skill.
