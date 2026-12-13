#!/usr/bin/env bash
# Resolve version / build / tag / dry_run for a release workflow and write them
# to $GITHUB_OUTPUT. Shared by release.yml, android-release.yml, ios-testflight.yml.
#
# Inputs (environment):
#   EVENT_NAME   github.event_name        (push | workflow_dispatch | ...)
#   REF_TYPE     github.ref_type          (tag | branch)
#   REF_NAME     github.ref_name
#   INPUT_VERSION, INPUT_BUILD, INPUT_DRY_RUN   workflow_dispatch inputs
#
# Tag push: v{version}-{build}; legacy v{X.Y.Z} (no build) is accepted and gets
# build 1. Dispatch: inputs; a real (dry_run=false) dispatch must run on the tag
# v{version}-{build}. The version must equal VERSION, except on a dry run
# (no bump commit exists yet, so the tree still holds the previous version).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FILE_VERSION="$(tr -d '[:space:]' < "$ROOT/VERSION")"
fail() { echo "::error::$*" >&2; exit 1; }

if [[ "${EVENT_NAME:-}" == "push" ]]; then
    [[ "${REF_TYPE:-}" == "tag" ]] || fail "push event on a non-tag ref: ${REF_NAME:-?}"
    DRY_RUN=false
    if [[ "$REF_NAME" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)-([0-9]+)$ ]]; then
        VERSION="${BASH_REMATCH[1]}"; BUILD="${BASH_REMATCH[2]}"
    elif [[ "$REF_NAME" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
        VERSION="${BASH_REMATCH[1]}"; BUILD=1   # legacy tag without a build number
    else
        fail "tag '$REF_NAME' is not v{version}-{build} (or legacy vX.Y.Z)"
    fi
    TAG="$REF_NAME"
else
    VERSION="${INPUT_VERSION:-$FILE_VERSION}"
    BUILD="${INPUT_BUILD:-}"
    DRY_RUN="${INPUT_DRY_RUN:-true}"
    [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "version '$VERSION' is not X.Y.Z"
    [[ "$BUILD" =~ ^[0-9]+$ ]] || fail "build '$BUILD' is not a number"
    [[ "$DRY_RUN" == "true" || "$DRY_RUN" == "false" ]] || fail "dry_run must be true or false"
    TAG="v${VERSION}-${BUILD}"
    if [[ "$DRY_RUN" == "false" ]]; then
        [[ "${REF_TYPE:-}" == "tag" && "${REF_NAME:-}" == "$TAG" ]] \
            || fail "a real dispatch must run on the tag $TAG (ref is ${REF_TYPE:-?} ${REF_NAME:-?})"
    fi
fi

if [[ "$VERSION" != "$FILE_VERSION" ]]; then
    if [[ "$DRY_RUN" == "true" ]]; then
        echo "::notice::dry run: building $VERSION from a tree at $FILE_VERSION; the bump commit only exists for a real build"
    else
        fail "version $VERSION does not equal VERSION ($FILE_VERSION)"
    fi
fi

echo "version=$VERSION  build=$BUILD  tag=$TAG  dry_run=$DRY_RUN"
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    {
        echo "version=$VERSION"
        echo "build=$BUILD"
        echo "tag=$TAG"
        echo "dry_run=$DRY_RUN"
    } >> "$GITHUB_OUTPUT"
fi
