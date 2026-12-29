#!/usr/bin/env bash
# Build ctx-fence_<version>_<arch>.deb from this ctx checkout with dpkg-deb. Run on Debian or
# Ubuntu with cargo:  ctx-fence/dist/linux/build-deb.sh [out-dir]   (BUILT=1: target/release has it already)
# The record's machine.toml names the machine's owner; nothing is fenced until it exists:
#   printf 'owner = "you"\nuid_range = [20000, 59999]\n' | sudo tee /etc/ctx-fence/machine.toml
#   sudo git -C /etc/ctx-fence add -A && sudo git -C /etc/ctx-fence commit -m "machine"
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); ctx=$(cd "$here/../../.." && pwd); out=${1:-$ctx/dist}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ctx/Cargo.toml" | head -1)
rev=${CTX_REV:-$(git -C "$ctx" rev-parse --short HEAD 2>/dev/null || echo unknown)}
arch=$(dpkg --print-architecture)
root=$(mktemp -d); trap 'rm -rf "$root"' EXIT

[ -n "${BUILT:-}" ] || (cd "$ctx" && cargo build --release --locked -p ctx-fence)
cp -a "$here/files/." "$root/"
install -D -m755 "$ctx/target/release/ctx-fence" "$root/usr/bin/ctx-fence"
install -d "$root/DEBIAN" "$root/usr/share/ctx-fence/packages.d"
cat >"$root/DEBIAN/control" <<CONTROL
Package: ctx-fence
Version: $version+git$rev
Architecture: $arch
Maintainer: ctx <ctx@localhost>
Section: admin
Priority: optional
Depends: libc6, systemd, git, openssh-server, acl, quota, libpam-modules, libpam-runtime
Description: accounts for agents, services and people, fenced by one door
 ctx-fence keeps a git record of accounts and spaces in /etc/ctx-fence, makes the
 machine match it, and starts every fenced session through one door (Landlock,
 seccomp, no new privileges). Built from github.com/Dissipation-AI/ctx at $rev.
CONTROL
install -m755 "$here/control/postinst" "$here/control/prerm" "$root/DEBIAN/"
(cd "$root" && find etc -type f | sed 's|^|/|' >DEBIAN/conffiles)
find "$root" -path "$root/DEBIAN" -prune -o -type d -exec chmod 755 {} +
mkdir -p "$out"
dpkg-deb --root-owner-group --build "$root" "$out/ctx-fence_${version}+git${rev}_${arch}.deb"
