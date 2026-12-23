#!/usr/bin/env bash
# Pack the three crates and build each from its package, as `cargo publish`
# does (needs libpandoc: LIBPANDOC_PREFIX).
#
# panir and pandadown are commits here and versions in a published crate. Once
# crates.io has those versions, the packages are built against them. Until
# then, `--require-registry` (a release) fails, and without it (a rehearsal)
# the packages are built against the commits instead.
set -euo pipefail
cd "$(dirname "$0")/.."

metadata=$(cargo metadata --no-deps --format-version 1)
patches=()
for name in panir pandadown; do
  # "^0.2.0" and "git+https://…?rev=…"
  read -r version source < <(jq -er --arg name "$name" '
    first(.packages[] | select(.name == "libpandoc") | .dependencies[]
          | select(.name == $name and .kind == null))
    | "\(.req | ltrimstr("^")) \(.source)"' <<< "$metadata")
  # crates.io's sparse index: one line of JSON a version
  index=$(curl -sSL -w '\n%{http_code}' "https://index.crates.io/${name:0:2}/${name:2:2}/$name")
  status=${index##*$'\n'}
  if [ "$status" != 200 ] && [ "$status" != 404 ]; then
    echo "crates.io's index answered $status for $name" >&2
    exit 1
  fi
  if grep -qF "\"vers\":\"$version\"" <<< "$index"; then continue; fi
  if [ "${1-}" = --require-registry ]; then
    echo "$name $version is not on crates.io: it is released first" >&2
    exit 1
  fi
  echo "::warning::$name $version is not on crates.io: built against its commit instead"
  url=${source#git+}
  patches+=(--config "patch.crates-io.$name.git='${url%%\?*}'"
            --config "patch.crates-io.$name.rev='${url##*rev=}'")
done

cargo package --workspace ${patches[@]+"${patches[@]}"}
