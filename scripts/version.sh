#!/usr/bin/env bash
# The version of the crates: prints it, and fails if they disagree (with each
# other, or with what one requires of another).
set -euo pipefail
cd "$(dirname "$0")/.."

cargo metadata --no-deps --format-version 1 | jq -er '
  (.packages | map(.name)) as $ours
  | ([.packages[].version] | unique) as $versions
  | [.packages[].dependencies[]
     | select(.kind == null and (.name as $n | $ours | index($n)))
     | .req] as $reqs
  | if ($versions | length) != 1 then
      error("the crates disagree: " + ($versions | join(", ")))
    elif ($reqs | all(. == "^" + $versions[0])) | not then
      error("a crate requires another at " + ($reqs | unique | join(", ")) + ", not " + $versions[0])
    else $versions[0] end'
