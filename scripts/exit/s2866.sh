#!/usr/bin/env bash
# Exit test for the shared Xcode/SwiftPM build caches (ios-build.sh, macos-build.sh) with stub tools.
set -euo pipefail
SRC=$(cd "$(dirname "$0")/../.." && pwd)
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
export XDG_CACHE_HOME="$T/cache"
BIN="$T/bin"; mkdir -p "$BIN" "$XDG_CACHE_HOME"
for t in xcodegen cargo protoc; do printf '#!/bin/sh\nexit 0\n' >"$BIN/$t"; done
printf '#!/bin/sh\necho "rustc 1.0.0 (stub)"\n' >"$BIN/rustc"
cat >"$BIN/xcodebuild" <<'S'
#!/bin/sh
[ "$1" = "-version" ] && { echo "Xcode 99.0"; exit 0; }
echo "$@" >>"$STUB_LOG"
S
cat >"$BIN/swift" <<'S'
#!/bin/sh
echo "swift $@" >>"$STUB_LOG"
S
chmod +x "$BIN"/*
export STUB_LOG="$T/log"
export PATH="$BIN:$PATH"

W="$T/w"; mkdir -p "$W/core" "$W/kit" "$W/macos" "$W/ios" "$W/.mason/scripts"
cp "$SRC"/.mason/scripts/{ios-build,macos-build,xcode-cache}.sh "$W/.mason/scripts/"
echo core >"$W/core/a"; echo pins >"$W/kit/Package.resolved"; echo mpins >"$W/macos/Package.resolved"
printf 'xcframework:\n\tmkdir -p Frameworks/ReelVaultCore.xcframework\n' >"$W/ios/Makefile"
git -C "$W" init -q; git -C "$W" add -A
git -C "$W" -c user.name=t -c user.email=t@t commit -qm init

fail() { echo "FAIL: $*"; exit 1; }
last_dd() { tail -1 "$STUB_LOG" | sed -E 's/.*-derivedDataPath ([^ ]+).*/\1/'; }
run_ios() { (cd "$W" && bash .mason/scripts/ios-build.sh 2>&1); }

out=$(run_ios); echo "$out" | grep -q '^IOS-BUILD-OK$' || fail "ios no OK"
grep -q 'ARCHS=arm64' "$STUB_LOG" || fail "ARCHS"
grep -q 'ONLY_ACTIVE_ARCH=YES' "$STUB_LOG" || fail "ONLY_ACTIVE_ARCH"
dd1=$(last_dd)
case "$dd1" in "$XDG_CACHE_HOME"/reelvault-xcode/*) ;; *) fail "dd not under cache: $dd1";; esac
[ -e "$dd1.lock" ] && fail "lock left behind"
run_ios >/dev/null; [ "$(last_dd)" = "$dd1" ] || fail "path not stable"
echo changed >>"$W/kit/Package.resolved"
run_ios >/dev/null; dd2=$(last_dd); [ "$dd2" != "$dd1" ] || fail "path unchanged after pin change"

# Live lock -> private DerivedData
export XCODE_CACHE_LOCK_WAIT_S=1
mkdir "$dd2.lock"; echo $$ >"$dd2.lock/pid"
out=$(run_ios); echo "$out" | grep -q 'private DerivedData' || fail "no fallback message"
[ "$(last_dd)" = "DerivedData" ] || fail "no fallback path: $(last_dd)"
echo "$out" | grep -q '^IOS-BUILD-OK$' || fail "fallback not green"
# Dead lock -> taken
(exit 0) & dead=$!; wait $dead
echo "$dead" >"$dd2.lock/pid"
run_ios >/dev/null; [ "$(last_dd)" = "$dd2" ] || fail "dead lock not broken"

# macOS
out=$(cd "$W" && bash .mason/scripts/macos-build.sh 2>&1)
echo "$out" | grep -q '^MACOS-BUILD-OK$' || fail "macos no OK"
tail -2 "$STUB_LOG" | grep -q -- "--scratch-path $XDG_CACHE_HOME/reelvault-xcode/macos-spm-" || fail "macos scratch"
echo "s2866 OK"
