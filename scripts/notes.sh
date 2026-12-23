#!/usr/bin/env bash
# A version's entry in CHANGELOG.md, without its heading; fails if it has none.
set -euo pipefail
cd "$(dirname "$0")/.."

awk -v version="$1" '
  /^## / { if (on) exit; on = ($2 == version); next }
  on { print; if (NF) found = 1 }
  END { if (!found) { print "CHANGELOG.md has no entry for " version > "/dev/stderr"; exit 1 } }
' CHANGELOG.md
