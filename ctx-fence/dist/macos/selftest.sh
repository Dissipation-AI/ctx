#!/bin/sh
# ctx-fence on a real Mac (CI's runner): install, make an agent through the helper as the owner,
# apply, open a tab as it from ctx, lock (the tab ends, new ones are refused), unlock, remove,
# uninstall. Makes and deletes a throwaway account. Run as the owner, who may sudo:
#   cargo build --release && ctx-fence/dist/macos/selftest.sh
set -eu
here=$(cd "$(dirname "$0")/../../.." && pwd)
A=cf-selftest
fail() { echo "FAIL: $*" >&2; exit 1; }
step() { echo "== $*"; }
export PATH="/usr/local/bin:$PATH"

# ctx run as the agent's account: the way into its tabs from a command line.
as_agent() { sudo -Hu "$A" /usr/local/bin/ctx "$@"; }

step install
sudo "$here/scripts/install.sh" "$USER"
for i in 1 2 3 4 5 6 7 8 9 10; do [ -S /var/run/ctx-fence-helper.sock ] && break; sleep 1; done
[ -S /var/run/ctx-fence-helper.sock ] || fail "no helper socket"
sudo ctx-fence apply

step "make, as the owner, through the helper"
ctx-fence make agent named "$A" called "CTX fence self-test"
uid=$(dscl . -read "/Users/$A" UniqueID | awk '{print $2}')
[ -n "$uid" ] || fail "no account"
[ "$(dscl . -read "/Users/$A" PrimaryGroupID | awk '{print $2}')" = "$uid" ] || fail "not its own group"
dscl . -read "/Users/$A" IsHidden | grep -q 1 || fail "not hidden"
id -Gn "$A" | tr ' ' '\n' | grep -qx ctx-agents || fail "not in ctx-agents"
[ "$(stat -f '%u %Lp' "/Users/$A")" = "$uid 700" ] || fail "home: $(stat -f '%u %Lp' "/Users/$A")"
git -C "/Library/Application Support/ctx-fence" log --oneline | grep -q "$A" || fail "not committed"
sudo ctx-fence check || { sudo ctx-fence apply dry run; fail "the Mac doesn't match the record after make"; }

step "its home starts as a template, read by whoever asks and written as the agent"
T=$(mktemp -d); B=$A-t
mkdir -p "$T/.local/bin"; echo KEY=1 >"$T/.env"; chmod 600 "$T/.env"; ln -s /etc/master.passwd "$T/link"
printf '#!/bin/sh\necho made\n' >"$T/.local/bin/tool"; chmod 4755 "$T/.local/bin/tool"
ctx-fence make agent "$B" from "$T" limited to 200 processes
[ "$(sudo stat -f '%Su %Lp' "/Users/$B/.env")" = "$B 600" ] || fail ".env: $(sudo stat -f '%Su %Lp' "/Users/$B/.env")"
[ "$(sudo stat -f '%Su %p' "/Users/$B/.local/bin/tool")" = "$B 100755" ] || fail "tool isn't the agent's, without setuid"
[ "$(sudo readlink "/Users/$B/link")" = /etc/master.passwd ] || fail "the link was followed"
sudo ctx-fence remove agent "$B"
echo secret >"$T/unread"; chmod 0 "$T/unread"
if ctx-fence make agent "$B-x" from "$T"; then fail "made from a template that couldn't be read"; fi
dscl . -read "/Users/$B-x" UniqueID >/dev/null 2>&1 && fail "a half-made agent is left"
[ -e "/Users/$B-x" ] && fail "a half-made home is left"
rm -rf "$T"

step "an agent asks for accounts only in the group hire, and gives only its own groups"
if sudo -Hu "$A" ctx-fence make agent "$B-y"; then fail "the helper answered an agent outside hire"; fi
ctx-fence allow agent "$A" to join group hire
if sudo -Hu "$A" ctx-fence make agent "$B-y" in group admin; then fail "an agent gave a group it isn't in"; fi
sudo -Hu "$A" ctx-fence make agent "$B-y"
sudo ctx-fence show agent "$B-y" | grep -q "hired by: $A" || fail "the record doesn't say who hired it"
sudo -Hu "$A" ctx-fence remove agent "$B-y"
ctx-fence forbid agent "$A" to join group hire
if sudo -Hu "$A" ctx-fence make agent "$B-z"; then fail "the helper answered after hire was taken away"; fi

step "a tab as the agent, from ctx"
ctx restart server >/dev/null 2>&1 || true
out=$(ctx switch to agent "$A") || fail "switch: $out"
echo "$out"
tab=$(echo "$out" | sed -n 's/^Opened tab \([0-9]*\).*/\1/p')
[ -n "$tab" ] || fail "no tab number"
got=$(as_agent run in tab "$tab" "id -un; echo T=\$TMPDIR" within 20 seconds)
echo "$got" | grep -qx "$A" || fail "tab isn't $A: $got"
echo "$got" | grep -q "T=/var/folders/" || fail "TMPDIR isn't the account's own: $got"

step "memory limit: the largest command over it stops, and the tab says so"
sudo ctx-fence limit agent "$A" to 300M of memory
sleep 11   # the watcher reads the record every 10 seconds
as_agent run in tab "$tab" "python3 -c 'import time; a = b\"x\" * (600 << 20); time.sleep(60)'; echo rc=\$?" within 40 seconds >/dev/null 2>&1 || true
got=$(as_agent read last 30 lines in tab "$tab" 2>&1 || true)
echo "$got" | grep -q "over its limit of 300 MB: stopped" || fail "memory over the limit not stopped: $got"
echo "$got" | grep -q "rc=137" || fail "the command didn't end by SIGKILL: $got"
got=$(as_agent run in tab "$tab" "echo still-here" within 20 seconds)
echo "$got" | grep -qx still-here || fail "the tab's shell went with the command: $got"
sudo ctx-fence limit agent "$A" to nothing

if [ "${CI:-}" = true ]; then   # it edits macOS's privacy database, which only CI's Macs allow
    step "Full Disk Access given to the helper stays with it"
    # A folder of yours macOS protects: first the helper can't open it, then (given Full Disk
    # Access) it can, and shares it. The agent's server, started by that helper, has the file
    # permission and still can't read it.
    csrutil status || true
    p=""
    for d in Safari Mail Messages Suggestions HomeKit; do
        q="$HOME/Library/$d"
        mkdir -p "$q" 2>/dev/null && echo private > "$q/ctx-selftest" || continue
        if ctx-fence allow agent "$A" to read "$q"; then
            ctx-fence forbid agent "$A" to read "$q"
        else
            p="$q"; break
        fi
    done
    if [ -z "$p" ]; then
        # Nothing here tells a program with Full Disk Access from one without it.
        echo "NOT CHECKED: this Mac let the helper open every protected folder without Full Disk Access"
    else
        sudo sqlite3 "/Library/Application Support/com.apple.TCC/TCC.db" "INSERT OR REPLACE INTO access
            (service, client, client_type, auth_value, auth_reason, auth_version,
             indirect_object_identifier_type, indirect_object_identifier, flags)
            VALUES ('kTCCServiceSystemPolicyAllFiles', '/Library/PrivilegedHelperTools/ctx-fence', 1, 2, 4, 1,
                    0, 'UNUSED', 0)"
        sudo pkill -x tccd || true
        sleep 2
        ctx-fence allow agent "$A" to read "$p" || fail "the helper can't open $p with Full Disk Access"
        # A new server, started now that the helper has it.
        sudo ctx-fence lock agent "$A" because "a new server"; sudo ctx-fence unlock agent "$A"
        tab=$(ctx switch to agent "$A" | sed -n 's/^Opened tab \([0-9]*\).*/\1/p')
        got=$(as_agent run in tab "$tab" "cat '$p/ctx-selftest' '/Library/Application Support/com.apple.TCC/TCC.db'" within 20 seconds 2>&1 || true)
        echo "$got"
        [ "$(echo "$got" | grep -c "Operation not permitted")" = 2 ] || fail "the agent's server has the helper's access: $got"
        ctx-fence forbid agent "$A" to read "$p"
    fi
fi

step lock
sudo ctx-fence lock agent "$A" because "self-test"
sleep 1
[ -z "$(ps -U "$uid" -o pid=)" ] || fail "$A still runs something after lock: $(ps -U "$uid")"
sudo dscl . -read "/Users/$A" AuthenticationAuthority 2>/dev/null | grep -q DisabledUser || fail "not disabled"
ctx switch to agent "$A" 2>&1 | grep -q "locked" || fail "a locked agent's tab opened"
sudo ctx-fence unlock agent "$A"
sudo dscl . -read "/Users/$A" AuthenticationAuthority 2>/dev/null | grep -q DisabledUser && fail "still disabled"

step remove
sudo ctx-fence remove agent "$A"
dscl . -read "/Users/$A" UniqueID >/dev/null 2>&1 && fail "account still there"
[ -e "/Users/$A" ] && fail "home still there"

step uninstall
sudo "$here/scripts/install.sh" --remove >/dev/null
echo "ctx-fence macOS self-test passed"
