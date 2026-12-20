#!/bin/sh
# Install ctx-fence on a Mac: the binary, its root helper (a launchd daemon started per request),
# and the record, with ctx's existing agents written into it. Run after building as yourself:
#   cargo build --release -p ctx-fence
#   sudo ctx-fence/dist/macos/install.sh <owner>     (the account that runs CTX, e.g. c)
# Then `ctx-fence apply` (as the owner or root) makes the Mac match the record.
# Undo: sudo ctx-fence/dist/macos/install.sh --remove   (accounts, homes and the record stay;
# ctx then starts agents' tabs through ctx-helper again).
set -eu
[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 1; }
here=$(cd "$(dirname "$0")/../../.." && pwd)
BIN=/usr/local/bin/ctx-fence
HELPER=/Library/PrivilegedHelperTools/ctx-fence
SERVICE=/Library/LaunchDaemons/com.ctx-fence.helper.plist
R="/Library/Application Support/ctx-fence"
STATE=/var/db/ctx-fence
SIGNING="/Library/Application Support/ctx/signing"

if [ "${1:-}" = --remove ]; then
    launchctl bootout system "$SERVICE" 2>/dev/null || true
    rm -f "$SERVICE" "$HELPER" "$BIN" /var/run/ctx-fence-helper.sock
    # Without the record ctx goes back to its own helper; the record is kept beside it.
    [ -f "$R/machine.toml" ] && mv "$R/machine.toml" "$R/machine.toml.removed"
    echo "ctx-fence removed. The record is in $R (machine.toml renamed)."
    exit 0
fi
owner=${1:?usage: install.sh <owner> | --remove}
id -u "$owner" >/dev/null 2>&1 || { echo "no account $owner" >&2; exit 1; }
built="$here/target/release/ctx-fence"
[ -x "$built" ] || { echo "build first: cargo build --release -p ctx-fence" >&2; exit 1; }

install -d -m 0755 /usr/local/bin /Library/PrivilegedHelperTools
install -m 0755 "$built" "$BIN"
install -m 0755 "$built" "$HELPER"
# Signed with the certificate ctx's installer made on this Mac (if it did), so a Full Disk
# Access grant to the helper (needed to remove agents' homes) survives updates.
if [ -f "$SIGNING/ctx.keychain-db" ]; then
    kc="$SIGNING/ctx.keychain-db"
    security unlock-keychain -p "$(cat "$SIGNING/password")" "$kc"
    sha=$(/usr/bin/openssl x509 -noout -fingerprint -sha1 -in "$SIGNING/cert.pem" | sed 's/.*=//; s/://g')
    # Older macOS finds the identity only in a keychain on root's search list (as ctx's installer).
    set --
    while IFS= read -r l; do l=${l#*\"}; set -- "$@" "${l%\"*}"; done <<KC
$(HOME=/var/root security list-keychains -d user)
KC
    HOME=/var/root security list-keychains -d user -s "$@" "$kc"
    HOME=/var/root codesign -f -s "$sha" --keychain "$kc" -i com.ctx-fence.helper "$HELPER" ||
        echo "couldn't sign the helper; Full Disk Access will need granting again after updates" >&2
    HOME=/var/root security list-keychains -d user -s "$@"
fi

# The record: a git repo of root's, readable by every account (the door reads it as the agent).
install -d -m 0755 "$R" "$R/agents.d" "$R/spaces.d" "$R/hooks.d"
install -d -m 0700 "$STATE"
[ -d "$R/.git" ] || git -C "$R" init -q
for l in lock.d/ hooks.d/; do
    grep -qxF "$l" "$R/.gitignore" 2>/dev/null || echo "$l" >>"$R/.gitignore"
done
# ctx's agents so far: uids from 600 (ctx-accounts' free_id); new ones get the next free uid.
if [ ! -f "$R/machine.toml" ]; then
    if [ -f "$R/machine.toml.removed" ]; then
        mv "$R/machine.toml.removed" "$R/machine.toml"
    else
        cat >"$R/machine.toml" <<TOML
owner = "$owner"
uid_range = [600, 899]
home_root = "/Users"
spaces_root = "/Users/Shared/Spaces"
TOML
    fi
fi
# The owner, a person in the record (its account and groups otherwise left as they are).
o="$R/agents.d/$owner.toml"
[ -f "$o" ] || printf 'name = "%s"\nkind = "human"\nuid = %s\n' "$owner" "$(id -u "$owner")" >"$o"
# Every member of ctx-agents gets a file, as it is now (its uid and full name). Grants it already
# has stay on the files; the record starts knowing them once they're given through ctx-fence.
members=$(dscl . -read /Groups/ctx-agents GroupMembership 2>/dev/null | sed 's/^GroupMembership://') || members=
for n in $members; do
    f="$R/agents.d/$n.toml"
    [ -f "$f" ] && continue
    uid=$(dscl . -read "/Users/$n" UniqueID 2>/dev/null | awk '{print $2}')
    [ -n "$uid" ] || continue
    full=$(dscl . -read "/Users/$n" RealName 2>/dev/null | sed -n 's/^RealName: *//p; /^RealName:$/{n;s/^ *//p;}' | head -1)
    full=$(printf '%s' "${full:-$n}" | sed 's/["\\]//g')
    printf 'name = "%s"\nkind = "agent"\nuid = %s\nfull_name = "%s"\n' "$n" "$uid" "$full" >"$f"
done
chmod 0644 "$R"/machine.toml "$R"/agents.d/*.toml 2>/dev/null || true
git -C "$R" add -A
git -C "$R" -c user.name=ctx-fence -c user.email=ctx-fence@localhost commit -q -m "install on $(hostname -s)" 2>/dev/null || true

# The helper: launchd listens and starts one root process per connection, as systemd does on
# Linux (Accept=yes); the process asks the kernel who connected.
cat >"$SERVICE" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>com.ctx-fence.helper</string>
    <key>ProgramArguments</key><array><string>$HELPER</string><string>helper</string></array>
    <key>inetdCompatibility</key><dict><key>Wait</key><false/></dict>
    <key>Sockets</key>
    <dict>
        <key>Listener</key>
        <dict>
            <key>SockPathName</key><string>/var/run/ctx-fence-helper.sock</string>
            <key>SockPathMode</key><integer>438</integer>
        </dict>
    </dict>
</dict>
</plist>
PLIST
chmod 0644 "$SERVICE"; chown root:wheel "$SERVICE"
launchctl bootout system "$SERVICE" 2>/dev/null || true
launchctl bootstrap system "$SERVICE"
echo "ctx-fence installed. Next: ctx-fence apply   (then ctx-fence show agent <name>)"
