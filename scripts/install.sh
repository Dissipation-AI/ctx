#!/bin/sh
# Install ctx for every account on this computer, agents' accounts included:
#   ctx and ctx-launch in /usr/local/bin;
#   the ctx skills where Claude Code and Codex read skills for every account;
#   on a Mac with Homebrew, /opt/homebrew/bin on every account's PATH, so the agent programs you
#   install with it (brew install --cask claude-code antigravity-cli codex cursor-cli;
#   brew install pi-coding-agent opencode) are every agent's too, one copy you keep up to date.
# Build first as yourself: cargo build --release
# Then as an administrator: sudo scripts/install.sh <owner>   (whose ctx this is: you)
# Afterwards `sudo ctx update` moves everything installed to the newest version together, and adds
# ctx-tui, the same tabs in a terminal for ssh logins.
# Undo: sudo scripts/install.sh --remove
# Two programs of their own that ctx works without: fence, for agents' accounts (the ctx-fence
# repository), and ctx-chat-sessions, which reads and keeps agents' sessions.
set -eu
[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 1; }
here=$(cd "$(dirname "$0")/.." && pwd)
BIN=/usr/local/bin
if [ "$(uname)" = Darwin ]; then
    mac=1
    STATE="/Library/Application Support/ctx"
    CLAUDE_SKILLS="/Library/Application Support/ClaudeCode/.claude/skills"
else
    mac=
    STATE=/var/lib/ctx
    CLAUDE_SKILLS=/etc/claude-code/.claude/skills
fi
CODEX_SKILLS=/etc/codex/skills
BREW_PATH=/etc/paths.d/ctx-homebrew
SKILLS="using-ctx interactive-programs"

if [ "${1:-}" = --remove ]; then
    [ ! $mac ] || rm -f "$BREW_PATH"
    rm -f "$BIN/ctx" "$BIN/ctx-launch" "$BIN/ctx-tui"
    rm -f "$STATE/installed.json" "$STATE/update.log" "$STATE/update.lock" "$STATE/update-journal.json"
    for s in $SKILLS; do rm -rf "${CLAUDE_SKILLS:?}/$s" "${CODEX_SKILLS:?}/$s"; done
    echo "Removed ctx."
    exit 0
fi
[ $# = 1 ] || { sed -n 2,14p "$0" >&2; exit 2; }
owner=$1
id -u "$owner" >/dev/null
for b in ctx ctx-launch; do
    [ -x "$here/target/release/$b" ] || { echo "build ctx first (as $owner: cargo build --release)" >&2; exit 1; }
    # A build older than its source would install yesterday's ctx. Cargo's dep-info file
    # (target/release/<bin>.d) lists exactly the source files the binary was built from.
    newer=$(sed 's/^[^:]*: //; s/\\ /%SP%/g' "$here/target/release/$b.d" | tr ' ' '\n' | sed 's/%SP%/ /g' |
        while IFS= read -r f; do
            if [ -n "$f" ] && [ "$f" -nt "$here/target/release/$b" ]; then echo "$f"; break; fi
        done)
    [ -z "$newer" ] || { echo "target/release/$b is older than $newer; rebuild first (as $owner: cargo build --release)" >&2; exit 1; }
done

# The built ctx puts the pieces in place itself, all or none, as `sudo ctx update` does.
# ($owner runs the new ctx from there too, so it's a folder every account can read.)
set=$(mktemp -d /tmp/ctx-install.XXXXXX); chmod 755 "$set"
trap 'rm -rf "$set"' EXIT
mkdir "$set/bin"
for b in ctx ctx-launch; do cp "$here/target/release/$b" "$set/bin/"; done
cp -R "$here/integrations/ctx-skills/skills" "$set/skills"
"$set/bin/ctx" update-install "$set" --first "$owner"

echo "Installed ctx in $BIN, and the skills in $CLAUDE_SKILLS and $CODEX_SKILLS."
