#!/bin/sh
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
field() {
  sed -n "s/^ *\"$1\": *\"\(.*\)\",\{0,1\}$/\1/p" "$here/SOURCE.json"
}
commit=$(field commit)
path=$(field path)
expected=$(field sha256)
out=${1:-${TMPDIR:-/tmp}/litellm-$commit.json}

curl --fail --silent --show-error --location \
  --output "$out" \
  "https://raw.githubusercontent.com/BerriAI/litellm/$commit/$path"

if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "$out" | cut -d' ' -f1)
else
  actual=$(shasum -a 256 "$out" | cut -d' ' -f1)
fi
if [ "$actual" != "$expected" ]; then
  echo "sha256 of $out is $actual, pricing/SOURCE.json says $expected" >&2
  exit 1
fi

echo "$out"
echo "next: cargo run --locked -p xtask -- pricing reduce $out && cargo run --locked -p xtask -- pricing generate" >&2
