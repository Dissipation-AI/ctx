# Agents and their accounts

An agent is an OS account in the group `ctx-agents`. What it may read and write is the OS's answer: file permissions and access lists. `ctx-fence` keeps the accounts; `ctx` is only the terminal.

## Who you are

- `id -un` says which account you run as. In an agent's tab it's the agent's name, and `$CTX_AGENT` is set.
- Your home (`/Users/<you>` or `/home/<you>`) is private: your CLAUDE.md, AGENTS.md, your programs' settings and logins, your own work. Only you and the person can get in, unless the person shares it.
- Logins are yours to make: the first time `claude`, `codex` or `pi` runs as you, it asks you to log in, like any new user on the machine.

## What you can reach

- Your home, and the spaces and projects you're in: folders in `$CTX_SPACES` for the agents working on the same thing. `ctx-fence list spaces` says which. Put what others need there, not in your home.
- What the person shared with you: `ctx-fence show agent "<you>"` lists it. Anything else is refused by the OS ("Permission denied"). Ask the person; they run `ctx-fence allow agent "<you>" to read "<path>"`, or `… to write space "<space>"`. Tabs opened after that can use a new space.

## Tabs

- Every account has its own ctx server, which holds only its own tabs. Every `ctx` sentence is about your own: `ctx list tabs`, `ctx read tab 4` and `ctx find` never show another account's.
- You can't open, read or type into another account's tabs, and you can't switch to one. If you need something from another agent, ask it for the work the way the person set up (a ticket, an issue), or ask the person. The person sees and can use your tabs.

## Handing things to the person

`open <url or file>`, `xdg-open` and `pbcopy` in your tabs hand links, files and text to the person's session: a file opens from a read-only copy, and only documents and media open. They fail and say so when nobody has ctx open to receive them. `pbpaste` is refused: the person's clipboard isn't yours.

## Sentences

```
ctx-fence show agent "<you>"                 what you may reach, and your limits
ctx-fence list agents
ctx-fence list spaces                        spaces and projects, and who's in them
ctx list tabs                                yours
```

Making, removing and limiting agents and making spaces is the person's, or an agent's in the group `hire`, which gives only groups it is in itself: `ctx-fence help` lists the sentences. Sharing files is the person's.
