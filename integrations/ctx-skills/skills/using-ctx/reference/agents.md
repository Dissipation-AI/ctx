# Agents and their accounts

An agent is an OS account in the group `ctx-agents`. What it may read, write and drive is the OS's answer: file permissions and access lists. `ctx-fence` keeps the accounts; `ctx` is only the terminal.

## Who you are

- `id -un` says which account you run as. In an agent's tab it's the agent's name, and `$CTX_AGENT` is set.
- Your home (`/Users/<you>` or `/home/<you>`) is private: your CLAUDE.md, AGENTS.md, your programs' settings and logins, your own work. Only you and the person (and agents that administer you) can get in.
- Logins are yours to make: the first time `claude`, `codex` or `pi` runs as you, it asks you to log in, like any new user on the machine.

## What you can reach

- Your home, and the spaces and projects you're in: folders in `$CTX_SPACES` for the agents working on the same thing. `ctx-fence list spaces` says which. Put what others need there, not in your home.
- What the person shared with you: `ctx-fence show agent "<you>"` lists it. Anything else is refused by the OS ("Permission denied"). Ask the person; they run `ctx-fence allow agent "<you>" to read "<path>"`, or `… to write space "<space>"`. Tabs opened after that can use a new space.

## Tabs

- Every account has its own ctx server, which holds only its own tabs. `ctx read tab 4` is your tab 4; `ctx read tab 4 of agent "<name>"` is that agent's, and both can exist.
- You reach another agent's tabs if you observe it (read only) or administer it (also run, type, open, close). `ctx list tabs` and `ctx find` show every tab you can reach, each with its agent. The person's tabs are never among them.
- `ctx switch to agent "<name>"` opens a tab as an agent (the person, or an agent administering that one).

## Handing things to the person

`open <url or file>`, `xdg-open` and `pbcopy` in your tabs hand links, files and text to the person's session: a file opens from a read-only copy, and only documents and media open. They fail and say so when nobody has ctx open to receive them. `pbpaste` is refused: the person's clipboard isn't yours.

## Sentences

```
ctx-fence show agent "<you>"                 what you may reach, and your limits
ctx-fence list agents
ctx-fence list spaces                        spaces and projects, and who's in them
ctx list tabs                                yours, and those of agents you observe or administer
ctx read last 50 lines in tab 4 of agent "<name>"
ctx run in tab 4 of agent "<name>" "<command>"
```

Making, removing and limiting agents, sharing files and making spaces is the person's, or a managing agent's within its namespace: `ctx-fence help` lists the sentences.
