#!/usr/bin/env bash
# Shell test for upload-to-draft.sh using a fake `gh`.
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
mkdir "$T/bin" "$T/assets"
cat > "$T/bin/gh" <<'FAKE'
#!/usr/bin/env bash
echo "$*" >> "$FAKE_GH_LOG"
case "$1 $2" in
  "release view") [[ "${FAKE_DRAFT:-}" == "none" ]] && exit 1; echo "${FAKE_DRAFT:-true}" ;;
  "release upload") ;;
esac
FAKE
chmod +x "$T/bin/gh"
export PATH="$T/bin:$PATH" FAKE_GH_LOG="$T/log"
V=1.2.3
while IFS= read -r l; do : > "$T/assets/${l//\{v\}/$V}"; done < "$HERE/expected-assets.txt"
status=0
expect() { # description expected-rc actual-rc
    if [[ "$2" == "$3" ]]; then echo "ok   $1"; else echo "FAIL $1 (rc $3, want $2)"; status=1; fi
}
uploads() { grep -c "^release upload" "$T/log" 2>/dev/null || true; }

: > "$T/log"; FAKE_DRAFT=false bash "$HERE/upload-to-draft.sh" v1.2.3-4 $V "$T/assets" "$HERE/expected-assets.txt" >/dev/null 2>&1
expect "published release fails" 1 $?; expect "published release uploads nothing" 0 "$(uploads)"

: > "$T/log"; FAKE_DRAFT=none bash "$HERE/upload-to-draft.sh" v1.2.3-4 $V "$T/assets" "$HERE/expected-assets.txt" >/dev/null 2>&1
expect "absent release fails" 1 $?; expect "absent release uploads nothing" 0 "$(uploads)"

: > "$T/log"; bash "$HERE/upload-to-draft.sh" v1.2.3-4 $V "$T/assets" "$HERE/expected-assets.txt" >/dev/null 2>&1
expect "draft succeeds" 0 $?; expect "draft gets one upload" 1 "$(uploads)"
n=$(grep "^release upload" "$T/log" | tr ' ' '\n' | grep -c "ReelVault-$V")
expect "draft gets all 8 files" 8 "$n"
grep -q -- "--clobber" "$T/log"; expect "upload uses --clobber" 0 $?

rm "$T/assets/ReelVault-$V-Linux.deb"; : > "$T/log"
bash "$HERE/upload-to-draft.sh" v1.2.3-4 $V "$T/assets" "$HERE/expected-assets.txt" >/dev/null 2>&1
expect "missing file fails" 1 $?; expect "missing file uploads nothing" 0 "$(uploads)"
exit $status
