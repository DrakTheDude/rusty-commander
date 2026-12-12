#!/bin/sh
# Extract the release notes body for a given version from CHANGELOG.md.
# Usage: packaging/extract-changelog.sh <version-or-v-tag>
# Exits non-zero if CHANGELOG.md has no section for that version.
set -eu

if [ $# -lt 1 ]; then
    echo "usage: $0 <version>" >&2
    exit 2
fi

ver=${1#v}
here=$(cd "$(dirname "$0")/.." && pwd)
changelog="$here/CHANGELOG.md"

if [ ! -f "$changelog" ]; then
    echo "CHANGELOG.md not found at $changelog" >&2
    exit 1
fi

body=$(awk -v ver="$ver" '
    BEGIN { found = 0 }
    /^## \[/ {
        if (found) exit
        if (index($0, "## [" ver "]") == 1) {
            found = 1
            next
        }
    }
    found { print }
' "$changelog" | sed -e '/./,$!d' -e ':a' -e '/^\n*$/{$d;N;ba' -e '}')

if [ -z "$body" ]; then
    echo "No CHANGELOG.md entry found for version $ver" >&2
    exit 1
fi

printf '%s\n' "$body"
