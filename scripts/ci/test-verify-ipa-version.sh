#!/usr/bin/env bash
# Shell test for verify-ipa-version.sh on synthetic .ipa files (no signing, no network).
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
status=0

make_ipa() { # name build version
    local d="$T/$1"
    mkdir -p "$d/Payload/ReelVault.app/Nested.app"
    cat > "$d/Payload/ReelVault.app/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleVersion</key><string>$2</string>
<key>CFBundleShortVersionString</key><string>$3</string>
</dict></plist>
PLIST
    # A nested app must not be read in place of the real one.
    sed 's|<string>.*</string>|<string>0</string>|' "$d/Payload/ReelVault.app/Info.plist" \
        > "$d/Payload/ReelVault.app/Nested.app/Info.plist"
    # Built apps carry binary plists.
    plutil -convert binary1 "$d/Payload/ReelVault.app/Info.plist"
    (cd "$d" && zip -qr "$T/$1.ipa" Payload)
}
check() { # description want-rc want-text ipa build version
    local out rc
    out=$(bash "$HERE/verify-ipa-version.sh" "$4" "$5" "$6" 2>&1); rc=$?
    if [[ "$rc" == "$2" && "$out" == *"$3"* ]]; then echo "ok   $1"
    else echo "FAIL $1 (rc $rc, want $2): $out"; status=1; fi
}

make_ipa good 319 0.3.14
make_ipa stale 1 0.3.14
make_ipa oldver 319 0.3.13
mkdir -p "$T/empty/Payload" && echo x > "$T/empty/Payload/x" && (cd "$T/empty" && zip -qr "$T/empty.ipa" Payload)

check "right numbers pass" 0 "IPA version OK: 0.3.14 (319)" "$T/good.ipa" 319 0.3.14
check "wrong build fails" 1 "::error::CFBundleVersion is '1', expected build number '319'" "$T/stale.ipa" 319 0.3.14
check "wrong version fails" 1 "::error::CFBundleShortVersionString is '0.3.13'" "$T/oldver.ipa" 319 0.3.14
check "empty expected build fails" 1 "must not be empty" "$T/good.ipa" "" 0.3.14
check "no app fails" 1 "::error::no Payload/*.app/Info.plist" "$T/empty.ipa" 319 0.3.14
check "absent ipa fails" 1 "::error::no .ipa" "$T/none.ipa" 319 0.3.14
exit $status
