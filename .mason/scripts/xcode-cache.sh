# Sourced by ios-build.sh and macos-build.sh: shared build directories that survive the task worktree.
# SwiftPM and Xcode record absolute paths in their build state, so the directory is shared at one
# fixed path rather than copied per job. A cache problem is never a red build.

# shared_dir <name> <resolved-file>: print (and create) the cache directory for this toolchain + pins.
shared_dir() {
  local name=$1 resolved=$2 root hash dir
  root="${XDG_CACHE_HOME:-$HOME/.cache}/reelvault-xcode"
  hash=$({ shasum -a 256 "$resolved" | cut -d' ' -f1
           xcodebuild -version 2>/dev/null || true
           uname -m; } | shasum -a 256 | cut -c1-16)
  dir="$root/$name-$hash"
  mkdir -p "$dir"
  touch "$dir"
  # Keep the last four hash directories by modification time.
  # shellcheck disable=SC2012
  ls -1t "$root" | grep -e "^$name-" | grep -v -e '\.lock$' | tail -n +5 |
    while read -r old; do rm -rf "${root:?}/$old"; done
  printf '%s\n' "$dir"
}

XCODE_CACHE_LOCK=""

# acquire_lock <dir>: take "<dir>.lock" (mkdir, pid inside). Waits up to XCODE_CACHE_LOCK_WAIT_S
# (default 600) seconds; breaks a lock whose pid is gone. Returns 1 if the wait ran out.
acquire_lock() {
  local lock="$1.lock" waited=0 max="${XCODE_CACHE_LOCK_WAIT_S:-600}" pid
  while :; do
    if mkdir "$lock" 2>/dev/null; then
      echo $$ >"$lock/pid"
      XCODE_CACHE_LOCK=$lock
      trap release_lock EXIT
      return 0
    fi
    pid=$(cat "$lock/pid" 2>/dev/null || true)
    if [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; then
      rm -rf "$lock"
      continue
    fi
    [ "$waited" -ge "$max" ] && return 1
    sleep 1
    waited=$((waited + 1))
  done
}

release_lock() {
  [ -n "$XCODE_CACHE_LOCK" ] && rm -rf "$XCODE_CACHE_LOCK"
  XCODE_CACHE_LOCK=""
}
