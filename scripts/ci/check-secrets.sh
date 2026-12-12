#!/usr/bin/env bash
# Fail, naming every secret that is empty. Usage: check-secrets.sh NAME...
# The workflow passes each secret in the environment under its own name.
set -uo pipefail
missing=()
for name in "$@"; do
    [[ -n "${!name:-}" ]] || missing+=("$name")
done
if ((${#missing[@]})); then
    echo "::error::missing secrets: ${missing[*]}" >&2
    exit 1
fi
echo "all ${#} secrets present"
