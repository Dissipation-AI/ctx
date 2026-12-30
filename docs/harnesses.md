# Proof per harness

`cargo test --test harnesses -- --ignored --test-threads 1` runs each harness on a short task against a throwaway ctx server: a shell call, a `CTX_SHELL=side` call, and (where the harness has them) a subagent that runs a command. Each test checks the tab tree it left and what ran in each tab.

## 2026-12-30

Sessions are read and saved by ctx-chat-sessions now. Antigravity 1.6.4, by hand, in a throwaway home, ctx and project inside a seatbelt: a turn with a shell call and a subagent left both sessions' .chat files with nobody asking, the subagent's naming its parent, and the subagent's tab followed its transcript. The `Stop` reply `{"decision": "stop"}` logged no complaint. pi's plugin was run without pi, by a script that sends it `agent_end` and `session_shutdown`. Claude Code and Codex: the hooks only, not the programs.

## 2026-12-28

One server per account (3227af0), installed on the Mac: Claude Code, Antigravity and pi pass again. pi ran on Gemini 3.1 Flash Lite, because 3.8 Flash was overloaded.

## 2026-12-05

| Harness | Version | Shell in session tab | `CTX_SHELL` terminal | Subagent tabs | Sessions (list, show, export) |
|---|---|---|---|---|---|
| Claude Code | 2.1.337, haiku | pass (test) | pass (test) | pass (test): session tab follows the transcript, its own shell tab | pass |
| Antigravity | 1.5.25 | pass (test) | pass (test) | pass (test): subagent session tab and its shell tab | pass |
| pi | Gemini 3.8 Flash | pass (test) | pass (test) | headless child (`pi -p`, how pi's subagent extension starts children): pass (test) | pass |
| Codex, opencode | | not run (optional) | | | Codex reader written from the rollout format, not checked on real files |

Antigravity: its print mode (`agy -p`) refuses every call a hook answers with `ask`, and ctx's hook asks because the call leaves agy's sandbox. So its test passes `--dangerously-skip-permissions` and runs inside a seatbelt profile that lets the test server, its tabs and agy write only to temporary folders and `~/.gemini` (agy.sb):

```
(version 1)(allow default)(deny file-write*)
(allow file-write* (subpath "/private/var/folders") (subpath "/private/tmp") (subpath "<home>/.gemini")
  (subpath "<home>/Library/Caches") (literal "/dev/null") (regex #"^/dev/(tty|ptmx|fd/)") (regex #"^/dev/ttys"))
```

Run it with `cargo test --test harnesses --no-run`, then `sandbox-exec -f agy.sb target/debug/deps/harnesses-<hash> --ignored --exact antigravity`. It uses the agy login of the account running it; in normal use each agent account signs in to its own agy.

Found while proving it: hooks wrote `ctx run in …`, and a stale `ctx` first on the PATH failed every routed command with a protocol mismatch; hooks now write their own ctx's path. Also: the CTX.app installer reinstalled only Claude's copy of ctx's plugin. Antigravity's copy still called `/usr/local/bin/ctx`, an older protocol, so every hook call failed and agy fell back to its own shell without saying so (agy 1.5 hooks fail open). The installer now refreshes Antigravity's copy too.

## Tabs close when the harness ends (2026-12-30)

By hand on macOS, each in a throwaway home and ctx, ended with `kill -9`. The server had the right process each time, found without its name:

| Harness | How | Result |
|---|---|---|
| Antigravity 1.6.6 | a real turn, killed during `sleep 25` | the tab stayed until the command ended, then closed |
| Codex 0.142.2 | a stand-in for the model on localhost, killed during `sleep 12` | the same; the harness is the native program, not npm's `node` wrapper |
| pi 1.5.0 | started, no turn, killed | its idle tab closed at once |
| Claude Code | not run for this; a running one is the direct parent of ctx's shell wrapper | the tests give its hook's and wrapper's calls |
