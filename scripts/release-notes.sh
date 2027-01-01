#!/bin/sh
# Prints the section of one version from CHANGELOG.md, with links that also work
# on the page of the release:
#   sh scripts/release-notes.sh v0.12.0
set -eu

version=${1#v}
notes=$(awk -v heading="## [$version]" '
  index($0, heading) == 1 { found = 1; next }
  found && /^## \[/ { exit }
  found { print }
' "$(dirname "$0")/../CHANGELOG.md")
if [ -z "$notes" ]; then
  echo "CHANGELOG.md has no section for $version" >&2
  exit 1
fi
files=https://github.com/jatin711-debug/LocalGarage/blob/v$version
printf '%s\n' "$notes" | sed "s|](docs/|]($files/docs/|g"
