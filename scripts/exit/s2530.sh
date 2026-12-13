#!/usr/bin/env bash
# Exit script for task 2593: resolve-release.sh lets a dry run pass before the VERSION bump.
set -u
S=scripts/ci/resolve-release.sh
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
FV="$(tr -d '[:space:]' < VERSION)"
NV=99.99.99   # never equals VERSION

out="$T/out"; : > "$out"
EVENT_NAME=workflow_dispatch REF_TYPE=branch REF_NAME=develop INPUT_VERSION=$NV INPUT_BUILD=314 INPUT_DRY_RUN=true GITHUB_OUTPUT="$out" bash $S \
  || { echo "FAIL: dry run should pass"; exit 1; }
grep -qx "dry_run=true" "$out" || { echo "FAIL: dry_run=true not written"; exit 1; }

if EVENT_NAME=workflow_dispatch REF_TYPE=branch REF_NAME=develop INPUT_VERSION=$NV INPUT_BUILD=314 INPUT_DRY_RUN=false bash $S; then
  echo "FAIL: real dispatch on a branch should fail"; exit 1; fi

if EVENT_NAME=push REF_TYPE=tag REF_NAME="v$NV-314" bash $S; then
  echo "FAIL: tag push with mismatched VERSION should fail"; exit 1; fi

echo "RESOLVE-RELEASE-DRYRUN-OK (VERSION=$FV)"
