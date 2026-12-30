#!/bin/bash
# `sudo ctx update` for real: installs an older build, updates it, and checks the versions of ctx,
# CTX.app (when ../ctx-app is built), ctx-tui (when ../ctx-tui is there), the server, and fence with
# its root helper (when ../ctx-fence is built; ctx-fence's own CI runs this so), and
# ctx-chat-sessions (when ../ctx-chat-sessions is built, as in its own CI); then a commit that
# doesn't build, a fence whose helper doesn't work, and one that has to restart the server, typed in
# a tab that the restart ends. For CI's Macs, where sudo needs no password: it replaces the installed
# ctx, so it refuses to run anywhere else. Build first: cargo build --release (and, for the app,
# cargo xtask bundle in ../ctx-app).
set -euo pipefail
[ "${CI:-}" = true ] || { echo "this replaces the installed ctx; it's for CI" >&2; exit 2; }
here=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d /tmp/ctx-e2e.XXXXXX); chmod 755 "$work"
cache=$HOME/Library/Caches/ctx/update
state="/Library/Application Support/ctx"
step() { printf '\n==> %s\n' "$*"; }
die() {
    echo "FAIL: $*" >&2
    ctx status >&2 || true
    cat "$state/update.log" >&2 || true
    tail -30 "$cache/build.log" >&2 || true
    exit 1
}
git config --global user.email > /dev/null || git config --global user.email ci@localhost
git config --global user.name > /dev/null || git config --global user.name ci

app=""
repos="ctx"
if [ -d "$here/../ctx-app/target/CTX.app" ]; then app=1; repos="ctx ctx-app"; fi
tui=""
if [ -d "$here/../ctx-tui" ]; then tui=1; repos="$repos ctx-tui"; fi
fence=""
if [ -x "$here/../ctx-fence/target/release/fence" ]; then fence=1; repos="$repos ctx-fence"; fi
chats=""
if [ -x "$here/../ctx-chat-sessions/target/release/ctx-chat-sessions" ]; then chats=1; repos="$repos ctx-chat-sessions"; fi
for r in $repos; do
    git clone -q "$here/../$r" "$work/$r"
    # The updater's builds start from this checkout's, so each takes less time.
    mkdir -p "$cache/src/$r/target"
    git -C "$cache/src/$r" init -q
    if [ -d "$here/../$r/target/release" ]; then
        cp -Rcp "$here/../$r/target/release" "$cache/src/$r/target/release"
    fi
done
commit() { git -C "$work/$1" commit -qam "$2"; git -C "$work/$1" rev-parse --short=12 HEAD; }
update() { sudo "CTX_UPDATE_FROM=$work" /usr/local/bin/ctx update "$@"; }
server() { ctx status as json | python3 -c 'import json,sys; print(json.load(sys.stdin)["version"])'; }
matches() {
    ctx status as json |
        python3 -c 'import json,sys; sys.exit(not json.load(sys.stdin)["installed"]["match_each_other"])'
}
app_version() { /Applications/CTX.app/Contents/MacOS/CTX --version; }
sums() { shasum /usr/local/bin/ctx* /usr/local/bin/fence /Library/PrivilegedHelperTools/ctx-fence 2> /dev/null || true; }
shell_pid() { ctx run in Kept 'echo $$'; }

step "Installing the older build"
mkdir -p ~/.config/ctx
echo 'shell = "/bin/zsh"' > ~/.config/ctx/config.toml
sudo "$here/scripts/install.sh" "$USER"
if [ $fence ]; then
    sudo "$here/../ctx-fence/scripts/install.sh" "$USER"
    signature=$(codesign -d -r- /Library/PrivilegedHelperTools/ctx-fence 2>&1 | grep designated)
fi
if [ $chats ]; then sudo "$here/../ctx-chat-sessions/scripts/install.sh"; fi
if [ $app ]; then
    ditto "$here/../ctx-app/target/CTX.app" /Applications/CTX.app
    open /Applications/CTX.app
    sleep 5
fi
ctx open tab named Kept at /tmp
ctx status
matches || die "a fresh install doesn't match itself"
pid=$(shell_pid)

step "An update: every piece moves, and the tab stays"
echo >> "$work/ctx/README.md"
new=$(commit ctx "A newer ctx")
if [ $app ]; then
    echo >> "$work/ctx-app/README.md"
    newapp=$(commit ctx-app "A newer app")
    oldapp=$(pgrep -x CTX)
fi
if [ $tui ]; then
    echo >> "$work/ctx-tui/README.md"
    newtui=$(commit ctx-tui "A newer ctx-tui")
fi
if [ $fence ]; then
    echo >> "$work/ctx-fence/README.md"
    newfence=$(commit ctx-fence "A newer fence")
fi
if [ $chats ]; then
    echo >> "$work/ctx-chat-sessions/README.md"
    newchats=$(commit ctx-chat-sessions "A newer ctx-chat-sessions")
fi
update || die "the update failed"
if [ $chats ]; then
    [[ $(ctx-chat-sessions --version) == *"+$newchats" ]] ||
        die "ctx-chat-sessions isn't $newchats: $(ctx-chat-sessions --version)"
fi
if [ $tui ]; then
    # Not installed before: the update adds it.
    [[ $(ctx-tui --version) == *"+$newtui (ctx $new,"* ]] || die "ctx-tui isn't $newtui: $(ctx-tui --version)"
fi
[[ $(ctx --version) == *"+$new "* ]] || die "ctx isn't $new: $(ctx --version)"
[ "$(shell_pid)" = "$pid" ] || die "the tab's shell is another one"
matches || die "the pieces don't match"
if [ $fence ]; then
    [[ $(fence version) == *"+$newfence "* ]] || die "fence isn't $newfence: $(fence version)"
    now=$(codesign -d -r- /Library/PrivilegedHelperTools/ctx-fence 2>&1 | grep designated)
    [[ $now == *"certificate leaf"* && $now == "$signature" ]] || die "the helper's signature changed: $signature, $now"
fi
if [ $app ]; then
    [[ $(app_version) == *"+$newapp (ctx $new,"* ]] || die "CTX.app isn't $newapp: $(app_version)"
    [ "$(pgrep -x CTX)" != "$oldapp" ] || die "the old CTX.app still runs"
fi
again=$(update)
[[ $again == *"up to date"* ]] || die "a second update did something: $again"
ctx restart server without asking
[[ $(server) == *"+$new" ]] || die "the restarted server isn't $new: $(server)"

step "A commit that doesn't build changes nothing"
before=$(sums)
echo 'this is not rust' >> "$work/ctx/ctx/src/main.rs"
commit ctx "Broken" > /dev/null
if update; then die "a broken build was installed"; fi
[ "$(sums)" = "$before" ] || die "a failed build changed something"
git -C "$work/ctx" revert --no-edit HEAD > /dev/null

if [ $fence ]; then
step "A helper that doesn't work: everything goes back"
perl -0pi -e 's/\nfn main\(\) \{/\nfn main() {\n    if std::env::args().count() < 9 { std::process::exit(1); }/' \
    "$work/ctx-fence/src/main.rs"
commit ctx-fence "A helper that quits" > /dev/null
pid=$(shell_pid)
if update; then die "a helper that quits was installed"; fi
[ "$(sums)" = "$before" ] || die "the old pieces aren't back"
says=$(fence version as json)
[[ $says =~ \"running\":[0-9] ]] || die "the old helper doesn't answer: $says"
[ "$(shell_pid)" = "$pid" ] || die "the tab's shell is another one"
matches || die "the pieces don't match"
if [ $app ]; then pgrep -x CTX > /dev/null || die "CTX.app didn't open again"; fi
git -C "$work/ctx-fence" revert --no-edit HEAD > /dev/null
fi

if [ $chats ]; then
step "A ctx-chat-sessions that can't be had: it stays, and the rest is updated"
mv "$work/ctx-chat-sessions" "$work/away"
says=$(update 2>&1) || die "the update failed: $says"
[[ $says == *"ctx-chat-sessions stays as it is"* ]] || die "it didn't say so: $says"
[[ $(ctx-chat-sessions --version) == *"+$newchats" ]] || die "it's gone: $(ctx-chat-sessions --version)"
mv "$work/away" "$work/ctx-chat-sessions"
before=$(sums)
fi

step "Another protocol: it says the server has to restart, and does so only when told"
lib=$work/ctx/ctx-protocol/src/lib.rs
now=$(sed -n 's/^pub const PROTOCOL_VERSION: u32 = \([0-9]*\);/\1/p' "$lib")
sed -i '' "s/^pub const PROTOCOL_VERSION: u32 = .*/pub const PROTOCOL_VERSION: u32 = $((now + 1));/" "$lib"
new=$(commit ctx "Another protocol")
if update < /dev/null > "$work/out" 2>&1; then die "it restarted the server without asking"; fi
grep -q "has to restart the ctx server" "$work/out" || die "it didn't say why: $(cat "$work/out")"
[ "$(sums)" = "$before" ] || die "it changed something before the answer"
# Typed in a tab, which the restart ends; the update finishes all the same.
ctx run in Kept "sudo CTX_UPDATE_FROM=$work /usr/local/bin/ctx update without asking" without waiting
for _ in $(seq 90); do
    if [[ $(ctx --version) == *"+$new "* ]] && matches 2> /dev/null; then break; fi
    sleep 1
done
[[ $(ctx --version) == *"+$new "* ]] || die "ctx isn't $new: $(ctx --version)"
[[ $(server) == *"+$new" ]] || die "the server isn't $new: $(server)"
matches || die "the pieces don't match"
tabs=$(ctx list tabs)
[[ $tabs == *Kept* ]] || die "the tab didn't come back: $tabs"
if [ $app ]; then
    sleep 5
    [[ $(app_version) == *"(ctx $new,"* ]] || die "CTX.app isn't built with $new: $(app_version)"
    pgrep -x CTX > /dev/null || die "CTX.app isn't open"
fi
if sudo test -e "$state/update-journal.json"; then die "a journal was left"; fi
ctx status
echo
echo "ok"
