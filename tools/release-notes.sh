#!/usr/bin/env bash
# Print the CHANGELOG section for one release version.
#   bash tools/release-notes.sh v0.2.7 [CHANGELOG.md]
# The section is matched by version, never by position: an empty
# "## [Unreleased]" section sits above the dated one and must not be
# picked up. Fails loudly when the section is missing or has no body,
# so a release never publishes blank notes.
set -euo pipefail
cd "$(git rev-parse --show-toplevel 2>/dev/null || pwd)"

tag=${1:?usage: release-notes.sh <vX.Y.Z> [changelog]}
version=${tag#v}
changelog=${2:-CHANGELOG.md}

notes=$(awk -v want="## [$version]" '
  index($0, want) == 1 { in_section = 1; print; next }
  in_section && /^## \[/ { exit }
  in_section { print }
' "$changelog")

# A heading with nothing under it is not release notes.
body=$(printf '%s\n' "$notes" | tail -n +2 | grep -v '^[[:space:]]*$' || true)
if [[ -z "$notes" || -z "$body" ]]; then
  echo "::error::no changelog notes for $version in $changelog" >&2
  exit 1
fi

printf '%s\n' "$notes"
