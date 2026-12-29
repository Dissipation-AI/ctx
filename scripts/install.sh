#!/bin/sh
# Install ctx for every account on this computer, agents' accounts included:
#   ctx and ctx-launch in /usr/local/bin;
#   ctx-fence, which makes agents' accounts and starts their ctx servers through a root helper,
#   with its record of the machine's accounts (agents ctx already made are written into it);
#   the ctx skills where Claude Code and Codex read skills for every account;
#   on a Mac with Homebrew, /opt/homebrew/bin on every account's PATH, so the agent programs you
#   install with it (brew install --cask claude-code antigravity-cli codex cursor-cli;
#   brew install pi-coding-agent opencode) are every agent's too, one copy you keep up to date.
# Build first as yourself: cargo build --release
# Then as an administrator: sudo scripts/install.sh <owner>   (whose agents these are: you)
# Afterwards `sudo ctx update` moves everything installed to the newest version together, and adds
# ctx-tui, the same tabs in a terminal for ssh logins.
# Undo: sudo scripts/install.sh --remove   (accounts, homes, spaces and the record stay)
# On a Mac the helper needs Full Disk Access to remove agents (macOS refuses even root without it):
#   System Settings > Privacy & Security > Full Disk Access, + , Cmd-Shift-G, the helper's path.
#   The helper is signed with a certificate made once on this Mac, so that grant survives updates.
set -eu
[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 1; }
here=$(cd "$(dirname "$0")/.." && pwd)
BIN=/usr/local/bin
if [ "$(uname)" = Darwin ]; then
    mac=1
    STATE="/Library/Application Support/ctx"
    RECORD="/Library/Application Support/ctx-fence"
    CLAUDE_SKILLS="/Library/Application Support/ClaudeCode/.claude/skills"
    HELPER=/Library/PrivilegedHelperTools/ctx-fence
    SERVICE=/Library/LaunchDaemons/com.ctx-fence.helper.plist
else
    mac=
    STATE=/var/lib/ctx
    RECORD=/etc/ctx-fence
    CLAUDE_SKILLS=/etc/claude-code/.claude/skills
fi
CODEX_SKILLS=/etc/codex/skills
BREW_PATH=/etc/paths.d/ctx-homebrew
SKILLS="using-ctx interactive-programs"

if [ "${1:-}" = --remove ]; then
    if [ $mac ]; then
        launchctl bootout system "$SERVICE" 2>/dev/null || true
        rm -f "$SERVICE" "$HELPER" "$BIN/ctx-fence" /var/run/ctx-fence-helper.sock "$BREW_PATH"
        rm -rf "$STATE/signing"
    else
        apt-get remove -y -q ctx-fence
    fi
    rm -f "$BIN/ctx" "$BIN/ctx-launch" "$BIN/ctx-tui"
    rm -f "$STATE/installed.json" "$STATE/update.log" "$STATE/update.lock" "$STATE/update-journal.json"
    for s in $SKILLS; do rm -rf "${CLAUDE_SKILLS:?}/$s" "${CODEX_SKILLS:?}/$s"; done
    echo "Removed ctx and ctx-fence. Agents' accounts, homes and spaces stay, and the record of them in $RECORD."
    exit 0
fi
[ $# = 1 ] || { sed -n 2,18p "$0" >&2; exit 2; }
owner=$1
id -u "$owner" >/dev/null
for b in ctx ctx-launch ctx-fence; do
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
for b in ctx ctx-launch ctx-fence; do cp "$here/target/release/$b" "$set/bin/"; done
cp -R "$here/integrations/ctx-skills/skills" "$set/skills"
"$set/bin/ctx" update-install "$set" --first "$owner"

# On Linux ctx-fence is a package: it brings PAM, sshd and systemd settings with it.
if [ ! $mac ]; then
    BUILT=1 "$here/ctx-fence/dist/linux/build-deb.sh" "$set/deb" >/dev/null
    chmod -R a+rX "$set/deb"
    apt-get install -y -q --reinstall --allow-downgrades "$set"/deb/ctx-fence_*.deb
fi

# The record: a git repo of root's that every account can read.
install -d -m 0755 "$RECORD" "$RECORD/agents.d" "$RECORD/spaces.d" "$RECORD/hooks.d"
[ ! $mac ] || install -d -m 0700 /var/db/ctx-fence
[ -d "$RECORD/.git" ] || git -C "$RECORD" init -q
for l in lock.d/ hooks.d/; do
    grep -qxF "$l" "$RECORD/.gitignore" 2>/dev/null || echo "$l" >>"$RECORD/.gitignore"
done
if [ ! -f "$RECORD/machine.toml" ]; then
    if [ $mac ]; then
        printf 'owner = "%s"\nuid_range = [600, 899]\nhome_root = "/Users"\nspaces_root = "/Users/Shared/Spaces"\n' "$owner"
    else
        printf 'owner = "%s"\nuid_range = [20000, 59999]\n' "$owner"
    fi >"$RECORD/machine.toml"
fi
# The owner, a person in the record (the account and its groups are left as they are).
o="$RECORD/agents.d/$owner.toml"
[ -f "$o" ] || printf 'name = "%s"\nkind = "human"\nuid = %s\n' "$owner" "$(id -u "$owner")" >"$o"
# Every member of ctx-agents gets a file, as it is now (its uid and full name).
if [ $mac ]; then
    members=$(dscl . -read /Groups/ctx-agents GroupMembership 2>/dev/null | sed 's/^GroupMembership://') || members=
    for n in $members; do
        f="$RECORD/agents.d/$n.toml"
        [ -f "$f" ] && continue
        uid=$(dscl . -read "/Users/$n" UniqueID 2>/dev/null | awk '{print $2}')
        [ -n "$uid" ] || continue
        full=$(dscl . -read "/Users/$n" RealName 2>/dev/null | sed -n 's/^RealName: *//p; /^RealName:$/{n;s/^ *//p;}' | head -1)
        full=$(printf '%s' "${full:-$n}" | sed 's/["\\]//g')
        printf 'name = "%s"\nkind = "agent"\nuid = %s\nfull_name = "%s"\n' "$n" "$uid" "$full" >"$f"
    done
fi
chmod 0644 "$RECORD"/machine.toml "$RECORD"/agents.d/*.toml
git -C "$RECORD" add -A
git -C "$RECORD" -c user.name=ctx-fence -c user.email=ctx-fence@localhost commit -q -m "install on $(uname -n)" 2>/dev/null || true

echo "Installed ctx in $BIN, ctx-fence (for $owner), and the skills in $CLAUDE_SKILLS and $CODEX_SKILLS."
echo "Next: ctx-fence apply   (makes the machine match its record; then ctx-fence make agent \"<name>\")"
if [ $mac ]; then
    echo "To let ctx-fence remove agents, give $HELPER Full Disk Access (once; it lasts through updates):"
    echo "  System Settings > Privacy & Security > Full Disk Access, +, Cmd-Shift-G, $HELPER"
fi
