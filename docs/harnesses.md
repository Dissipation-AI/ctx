# Proof per harness

`cargo test --test harnesses -- --ignored --test-threads 1` runs each harness on a short task against a throwaway ctx server: a shell call, a `CTX_SHELL=side` call, and (where the harness has them) a subagent that runs a command. Each test checks the tab tree it left and what ran in each tab.

## 2026-12-05

| Harness | Version | Shell in session tab | `CTX_SHELL` terminal | Subagent tabs | Sessions (list, show, export blind, review) |
|---|---|---|---|---|---|
| Claude Code | 2.1.337, haiku | pass (test) | pass (test) | pass (test): session tab follows the transcript, its own shell tab | pass |
| Antigravity | 1.5.25 | pass (live, interactive) | not run: see below | not run: see below | pass (review: Gemini 3.8 Flash, 12 s) |
| pi | Gemini 3.8 Flash | pass (test) | pass (test) | headless child (`pi -p`, how pi's subagent extension starts children): pass (test) | pass |
| Codex, opencode | | not run (optional) | | | Codex reader written from the rollout format, not checked on real files |

Antigravity: its print mode (`agy -p`) auto-denies every call a hook answers with `ask`, and ctx's hook asks because the call leaves agy's sandbox. So its test passes `--dangerously-skip-permissions`; run it by hand. The interactive run routed its first command to `Antigravity <id>` under the tab agy ran in, then waited for approval. The subagent path (parent from `conversation_summaries.db`) is covered by reading real subagent conversations (`ctx list sessions by agy` shows `(subagent of …)`).

Found while proving it: the CTX.app installer reinstalled only Claude's copy of ctx's plugin. Antigravity's copy still called `/usr/local/bin/ctx`, an older protocol, so every hook call failed and agy fell back to its own shell without saying so (agy 1.5 hooks fail open). The installer now refreshes Antigravity's copy too.
