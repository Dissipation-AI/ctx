# ctx

`ctx` is the engine of CTX, an AI-first, low-memory terminal for macOS. One binary holds:

- **the server** (`ctx server`, started by launchd), which owns every shell, its pseudo-terminal,
  its screen and scrollback, and a saved record of every tab; and
- **the CLI**, which people, scripts and AI agents use to talk to it, in plain English sentences.

```
ctx open tab named "Dev server" at ~/code/site
ctx run in "Dev server" "npm run dev" without waiting
ctx wait until "Dev server" shows "Listening on"
ctx read last 3 commands in "Dev server"
ctx find "deploy" by claude since 30 days ago
ctx list tabs as toon
```

It replaces tmux for this workspace, and an agent's throwaway shell: agents run their commands in
named, persistent tabs that a person can watch and audit, and every tab is saved as it goes, so it
can be read, searched and reopened later, even after a reboot.

The full design is in [SPEC.md](SPEC.md). Generated references: the grammar
([docs/grammar.md](docs/grammar.md)), output schemas ([docs/output.md](docs/output.md)) and event
lines ([docs/events.md](docs/events.md)). What was measured and decided while building it:
[docs/phase0.md](docs/phase0.md).

## What's here

| | |
|---|---|
| `ctx-cli` | The sentence grammar (one table), parser, help, completion, plain-text answers |
| `ctx-protocol` | Messages, `as json` / `as toon` schemas, config and paths |
| `ctx-server` | Event loop, tabs, libghostty-vt emulation, scrollback store, activity log, CTX.app updates |
| `ctx-store` | Saved tabs (`.ctxlog` records), SQLite index, search |
| `ctx-ask` | `ctx ask` (map, reduce, verified evidence) and assist through `bro` |
| `ctx-mcp` | `ctx mcp`: one `shell` tool, for agents whose shell can't be hooked |
| `ctx-launch` | Starts each tab's shell under its own macOS identity |
| `launchers/` | The reviewed template for `ctx make launcher` |
| `shell/` | zsh and bash integration, the ssh bootstrap, zsh completion |
| `integrations/` | Hooks for Claude Code, Antigravity, Codex, Cursor, pi and opencode (`ctx install hooks for …`); the Gemini CLI extension; `ctx-skills`, agent skills for ctx and interactive programs |
| `evals/agents/` | The agent evaluation that gates those integrations |
| `scripts/budgets.sh` | Memory, latency and size budgets |

## Building

Rust 1.99 (see `rust-toolchain.toml`), plus what Ghostty's terminal library needs:

- [Zig 0.16](https://ziglang.org/download/) on `PATH` or in `ZIG`;
- network access on the first build (to fetch Ghostty's source), or `GHOSTTY_SOURCE_DIR` pointing
  at an extracted `libghostty-vt` source tarball.

```sh
cargo build --release      # target/release/ctx, ctx-launch and ctx-fence
cargo test
sudo scripts/install.sh "$USER"
```

To update everything that's installed (ctx, CTX.app, [ctx-tui](https://github.com/Dissipation-AI/ctx-tui), the root helper) to the newest versions that passed CI:

```sh
sudo ctx update            # all together, or nothing changes; open tabs keep running
ctx status                 # what's installed, and whether it matches
```

ctx installs for the whole computer, so agents' accounts run the same `ctx` you do: `ctx` and `ctx-launch` in `/usr/local/bin`, `ctx-fence` (which keeps the agents' accounts, see below) and its root helper under launchd or systemd, and the skills where Claude Code and Codex read them for every account. On a Mac with Homebrew it also puts `/opt/homebrew/bin` on every account's PATH (`/etc/paths.d/ctx-homebrew`), so the agent programs are one shared copy you install and update with Homebrew, any of `brew install --cask claude-code antigravity-cli codex cursor-cli` and `brew install pi-coding-agent opencode`; each agent still signs in as itself. On a Mac, removing agents needs one more step, once: macOS refuses to delete an account or its home, even for root, unless the program has Full Disk Access, so give it to the helper in System Settings > Privacy & Security > Full Disk Access (press +, then Cmd-Shift-G, and enter `/Library/PrivilegedHelperTools/ctx-fence`). The install script signs the helper with a certificate it makes once on your Mac and keeps in `/Library/Application Support/ctx/signing`, so macOS knows the helper by that certificate and the grant lasts through updates. `sudo scripts/install.sh --remove` takes it all out again; agents' accounts, homes and spaces stay until you remove them with `ctx-fence`.

## Trying it without touching your tabs

`CTX_HOME` puts everything (socket, saved tabs, config) in one folder:

```sh
export CTX_HOME=/tmp/ctx-try
ctx server &            # normally launchd starts it
ctx open tab named "Try"
ctx run in "Try" "echo hello"
```

## Using it with coding agents

ctx can sit between an agent and its shell tool: a hook rewrites each shell command into
`ctx run` in a tab named for the session, so the agent's terminal persists and every command is
recorded. The agent isn't told; no instruction file (CLAUDE.md, GEMINI.md, AGENTS.md) changes.
It installs through each agent's own plugin registry:

```sh
ctx install hooks for claude                 # for you; or antigravity, codex, cursor, pi, opencode
ctx install hooks for codex at ~/code/site   # for one project only
ctx remove hooks for claude                  # undo (also with `at`)
```

| Agent | For you | `at <folder>` |
|---|---|---|
| Claude Code | `claude plugin install` (user scope) | Claude's local scope |
| Antigravity | `agy plugin install` | the project's `.agents/plugins.json` |
| Codex | `codex plugin add` (trust it once in `/hooks`) | the project's `.codex/hooks.json` |
| Cursor CLI | `~/.cursor/hooks.json` (it has no plugin installer) | the project's `.cursor/hooks.json` |
| pi | `pi install` | `pi install -l` |
| opencode | a link in `~/.config/opencode/plugins` | a link in the project's `.opencode/plugins` |

New sessions pick it up. The installed hooks call this `ctx` by its full path, and the ctx server
must be running (launchd starts it). Agents that sandbox their shell (Antigravity, Codex, Cursor
with its sandbox on) block `ctx` from its server, so those commands run outside the sandbox with
your approval as the check. Each `integrations/<agent>/README.md` has the details.

### Skills: teaching agents to use ctx

`integrations/ctx-skills` holds two Agent Skills: `using-ctx` (getting around ctx, reading the messages that make an agent think its shell is broken, long jobs in their own tab, finding earlier work, arranging tabs for you) and `interactive-programs` (consoles and CLIs that need a terminal, setup wizards, REPLs, debuggers, ssh, adb and database shells, run in a tab and typed into). The agent loads them only when a task needs them.

They install on their own, separately from the hook, so you choose whether ctx changes what your agent loads:

```sh
ctx install skills for claude                 # for you; or antigravity, codex, cursor, pi, opencode
ctx install skills for cursor at ~/code/site  # for one project only
ctx remove skills for claude                  # undo (also with `at`)
```

`ctx install hooks for …` asks whether to add the skills too (yes by default) when you run it in a terminal; from a script or an agent it installs only the hook and prints the `ctx install skills` sentence.

| Agent | For you | `at <folder>` |
|---|---|---|
| Claude Code | `claude plugin install ctx-skills` (user scope) | Claude's local scope |
| Antigravity | `agy plugin install` | the project's `.agents/plugins.json` |
| Codex | `codex plugin add ctx-skills@ctx` | copied into the project's `.agents/skills` |
| Cursor CLI | copied into `~/.cursor/skills` | copied into the project's `.cursor/skills` |
| pi | `pi install` | `pi install -l` |
| opencode | copied into `~/.config/opencode/skills` | copied into the project's `.opencode/skills` |

`scripts/install.sh` also puts both skills where Claude Code (`/Library/Application Support/ClaudeCode/.claude/skills`, `/etc/claude-code/.claude/skills` on Linux) and Codex (`/etc/codex/skills`) load them for every account, agents' included; with those, the per-person install above is only for the other agents. Copies don't update with ctx; run `ctx install skills` (or the install script) again after updating. Without ctx installed, Claude Code can take them straight from GitHub: `claude plugin install ctx-skills --marketplace Dissipation-AI/ctx`. See [integrations/ctx-skills/README.md](integrations/ctx-skills/README.md).

### Agents without a hookable shell: `ctx mcp`

For an agent whose shell tool can't be hooked, `ctx mcp` is an MCP server (stdio) with one tool, `shell`, that stands in for it: `{command, timeout?}` in, output and `[exit status: N]` out. Each command runs in a tab named for the session (`Gemini 48211`: the client's name and the server's process id), opened in the server's folder on first use, so state persists and a person can watch, as with the hooks. A command still running at the timeout (default 120 seconds) keeps running, and the reply says how to wait for it. A single ctx sentence (`ctx list tabs`) runs as is; everything else ctx does, the agent reaches by running `ctx …` in that shell. The server's MCP instructions are the same block `ctx install instructions` writes. The Gemini CLI extension uses it; so does Claude Code with its Bash tool removed (`integrations/claude/README.md`). The hooked agents don't need it.

## Agents: who may reach what

An agent is an account of its own on the computer, in the group `ctx-agents`. The operating system decides what it may reach, with the same users, groups and access lists that keep people apart. `ctx-fence`, installed with ctx, keeps those accounts; `ctx` is the terminal and never changes one:

```sh
ctx-fence make agent "email-agent"         # an account with a private home
ctx switch to agent "email-agent"          # a tab as that account, in its home; run claude, codex, … there
ctx-fence allow agent "email-agent" to read ~/Context/career
ctx-fence forbid agent "email-agent" to read ~/Context/career
ctx-fence make agent "worker" from ~/templates/worker      # its home starts as this folder: instructions, programs, keys
ctx-fence allow agent "sys-admin" to join group hire       # it may make agents, with groups it is in itself
ctx-fence limit agent "email-agent" to 4G of memory
ctx-fence show agent "email-agent"
ctx-fence lock agent "email-agent"         # stop it; nothing starts as it until unlocked
ctx-fence remove agent "email-agent"       # its home is archived
```

**Homes are private.** Each agent's home is where every account's is (`/Users/<name>`, `/home/<name>` on Linux), readable only by the agent and you. It holds the agent's own logins (`claude`, `codex`, `pi` … each signed in as that account) and its instructions (`CLAUDE.md`, `AGENTS.md`). Its colour, limits and grants are in ctx-fence's record, out of its reach.

**Spaces are shared.** A space is a folder for the agents that work together on something, holding projects, and groups the OS checks:

```sh
ctx-fence make space "job-search"          # /Users/Shared/Spaces/job-search (/srv/spaces on Linux)
ctx-fence allow agent "email-agent" to write space "job-search"
ctx-fence forbid agent "email-agent" to read space "job-search"
ctx-fence list spaces
```

Every tab has the spaces folder in `CTX_SPACES`. A new member's tabs opened after it joined can use the space.

**Your files** stay closed to every agent until you share a folder or file, and only for as long as you do. Sharing opens only the path to it: whatever sits beside it on the way stays closed, including files made there later.

**Tabs.** Each account has its own ctx server, which holds only that account's tabs, and `ctx` sentences are about your own. To use an agent's tabs, open them in CTX.app, which shows every agent's beside yours, or run `ctx switch to agent "email-agent"` for a new one. From a script, run ctx as that account: `sudo -Hu email-agent ctx list tabs`.

An agent uses only its own tabs, never another agent's or yours: file permissions on the servers' sockets decide who connects, so the operating system refuses it before ctx is asked. Restarting your server leaves agents' tabs running. The boundary is the account: a program you run as yourself, an agent included, can type into your tabs.

**ctx-fence's helper** is the only part with root. It asks the kernel who is calling, answers only the group `hire`: the machine's owner, and agents you put there, which can give only the groups they are in themselves. It starts an account's ctx server when you switch to it. `open` and `pbcopy` in an agent's tabs reach your session through CTX.app or `ctx attach`, which open only links, documents and media.

## Licence

Apache-2.0.
