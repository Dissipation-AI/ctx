#!/bin/sh
# Install ctx for every account on this computer, agents' accounts included:
#   ctx and ctx-launch in /usr/local/bin;
#   the ctx helper, the root daemon that makes agents' accounts and spaces and starts their tabs;
#   the ctx skills where Claude Code and Codex read skills for every account;
#   on a Mac with Homebrew, /opt/homebrew/bin on every account's PATH, so the agent programs you
#   install with it (brew install --cask claude-code antigravity-cli codex cursor-cli;
#   brew install pi-coding-agent opencode) are every agent's too, one copy you keep up to date.
# Build first as yourself: cargo build --release
# Then as an administrator: sudo scripts/install.sh <owner>   (the account the ctx server runs as)
# Afterwards `sudo ctx update` moves everything installed to the newest version together.
# Undo: sudo scripts/install.sh --remove   (agents' accounts, homes and spaces stay)
# On a Mac the helper needs Full Disk Access to remove agents (macOS refuses even root without it):
#   System Settings > Privacy & Security > Full Disk Access, + , Cmd-Shift-G, the helper's path.
#   The helper is signed with a certificate made once on this Mac, so that grant survives updates.
set -eu
[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 1; }
here=$(cd "$(dirname "$0")/.." && pwd)
BIN=/usr/local/bin
SOCK=/var/run/ctx-helper.sock
if [ "$(uname)" = Darwin ]; then
    HELPER=/Library/PrivilegedHelperTools/ctx-helper
    SERVICE=/Library/LaunchDaemons/com.ctx.helper.plist
    RULES="/Library/Application Support/ctx/helper.toml"
    SIGNING="/Library/Application Support/ctx/signing"
    STATE="/Library/Application Support/ctx"
    CLAUDE_SKILLS="/Library/Application Support/ClaudeCode/.claude/skills"
else
    HELPER=/usr/local/libexec/ctx-helper
    SERVICE=/etc/systemd/system/com.ctx.helper.service
    RULES=/etc/ctx/helper.toml
    STATE=/var/lib/ctx
    CLAUDE_SKILLS=/etc/claude-code/.claude/skills
fi
CODEX_SKILLS=/etc/codex/skills
BREW_PATH=/etc/paths.d/ctx-homebrew
SKILLS="using-ctx interactive-programs"

stop_helper() {
    if [ "$(uname)" = Darwin ]; then
        launchctl bootout system "$SERVICE" 2>/dev/null || true
    else
        systemctl disable --now com.ctx.helper 2>/dev/null || true
    fi
}

if [ "${1:-}" = --remove ]; then
    stop_helper
    rm -f "$BIN/ctx" "$BIN/ctx-launch" "$HELPER" "$SERVICE" "$SOCK" "$RULES" "$BREW_PATH"
    [ "$(uname)" = Darwin ] && rm -rf "$SIGNING"
    rm -f "$STATE/installed.json" "$STATE/update.log" "$STATE/update.lock" "$STATE/update-journal.json"
    for s in $SKILLS; do rm -rf "$CLAUDE_SKILLS/$s" "$CODEX_SKILLS/$s"; done
    [ "$(uname)" = Darwin ] || systemctl daemon-reload
    echo "Removed ctx. Agents' accounts, homes and spaces stay; remove them first with ctx if you want them gone."
    exit 0
fi
[ $# = 1 ] || { sed -n 2,15p "$0" >&2; exit 2; }
owner=$1
id -u "$owner" >/dev/null
for b in ctx ctx-launch ctx-helper; do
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
for b in ctx ctx-launch ctx-helper; do cp "$here/target/release/$b" "$set/bin/"; done
cp -R "$here/integrations/ctx-skills/skills" "$set/skills"
"$set/bin/ctx" update-install "$set" --first "$owner"
echo "Installed ctx in $BIN, the helper (for $owner), and the skills in $CLAUDE_SKILLS and $CODEX_SKILLS."
if [ "$(uname)" = Darwin ]; then
    echo "To let ctx remove agents, give $HELPER Full Disk Access (once; it lasts through updates):"
    echo "  System Settings > Privacy & Security > Full Disk Access, +, Cmd-Shift-G, $HELPER"
fi
