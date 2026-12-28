#!/bin/sh
# Sign a root helper with this Mac's own certificate (made the first time), so macOS knows it by
# that certificate rather than by the binary's hash, and Full Disk Access survives each update.
# Usage, as root: sign-helper.sh <program> <identifier>
set -eu
SIGNING="/Library/Application Support/ctx/signing"
kc="$SIGNING/ctx.keychain-db"
if [ ! -f "$kc" ]; then
    mkdir -p "$SIGNING"; chmod 700 "$SIGNING"
    /usr/bin/openssl rand -hex 24 > "$SIGNING/password"; chmod 600 "$SIGNING/password"
    cat > "$SIGNING/cert.cnf" <<'CNF'
[req]
distinguished_name=dn
x509_extensions=ext
prompt=no
[dn]
CN=ctx helper
[ext]
basicConstraints=critical,CA:false
keyUsage=critical,digitalSignature
extendedKeyUsage=critical,codeSigning
CNF
    /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 36500 -config "$SIGNING/cert.cnf" \
        -keyout "$SIGNING/key.pem" -out "$SIGNING/cert.pem" 2>/dev/null
    /usr/bin/openssl pkcs12 -export -inkey "$SIGNING/key.pem" -in "$SIGNING/cert.pem" \
        -out "$SIGNING/id.p12" -passout "file:$SIGNING/password"
    security create-keychain -p "$(cat "$SIGNING/password")" "$kc"
    security unlock-keychain -p "$(cat "$SIGNING/password")" "$kc"
    security import "$SIGNING/id.p12" -k "$kc" -P "$(cat "$SIGNING/password")" -T /usr/bin/codesign >/dev/null
    security set-key-partition-list -S apple-tool:,apple: -s -k "$(cat "$SIGNING/password")" "$kc" >/dev/null
    rm -f "$SIGNING/key.pem" "$SIGNING/id.p12" "$SIGNING/cert.cnf"
fi
security unlock-keychain -p "$(cat "$SIGNING/password")" "$kc"
sha=$(/usr/bin/openssl x509 -noout -fingerprint -sha1 -in "$SIGNING/cert.pem" | sed 's/.*=//; s/://g')
# Older macOS (15) finds the identity only in a keychain on the search list: root's, while signing.
lists=$(HOME=/var/root security list-keychains -d user)
program=$1; id=$2
set --
while IFS= read -r l; do l=${l#*\"}; set -- "$@" "${l%\"*}"; done <<LIST
$lists
LIST
HOME=/var/root security list-keychains -d user -s "$@" "$kc"
signed=0; HOME=/var/root codesign -f -s "$sha" --keychain "$kc" -i "$id" "$program" && signed=1
HOME=/var/root security list-keychains -d user -s "$@"
[ $signed = 1 ]
