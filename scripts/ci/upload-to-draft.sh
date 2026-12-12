#!/usr/bin/env bash
# Upload release assets into MASON's draft release for a tag.
#   upload-to-draft.sh TAG VERSION DIR EXPECTED_LIST
# EXPECTED_LIST has one file name per line, {v} standing for VERSION. Every
# expected file must exist in DIR; the release for TAG must exist and still be a
# draft. Both are checked before anything is uploaded. Never creates a release
# and never touches its body, draft, latest or prerelease state.
set -euo pipefail

TAG="$1"; VERSION="$2"; DIR="$3"; LIST="$4"
fail() { echo "::error::$*" >&2; exit 1; }

is_draft="$(gh release view "$TAG" --json isDraft --jq .isDraft)" \
    || fail "no release found for $TAG; MASON creates the draft before the tag"
[[ "$is_draft" == "true" ]] || fail "release $TAG is not a draft; uploading nothing"

files=()
missing=()
while IFS= read -r line; do
    [[ -n "$line" ]] || continue
    name="${line//\{v\}/$VERSION}"
    if [[ -f "$DIR/$name" ]]; then files+=("$DIR/$name"); else missing+=("$name"); fi
done < "$LIST"
((${#missing[@]} == 0)) || fail "missing expected assets: ${missing[*]}"

gh release upload "$TAG" "${files[@]}" --clobber
echo "uploaded ${#files[@]} assets to $TAG"
