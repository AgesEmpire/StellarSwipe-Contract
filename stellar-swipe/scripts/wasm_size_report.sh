#!/usr/bin/env bash
# Build release WASM and print each contract's size in bytes. Pass a previous
# report to see the change against it.
#   ./scripts/wasm_size_report.sh > baseline.txt
#   ./scripts/wasm_size_report.sh baseline.txt
set -euo pipefail
baseline="${1:-}"
[[ -n "$baseline" ]] && baseline="$(cd "$(dirname "$baseline")" && pwd)/$(basename "$baseline")"
cd "$(dirname "${BASH_SOURCE[0]}")/.."

cargo build --workspace --target wasm32-unknown-unknown --release >&2
for wasm in target/wasm32-unknown-unknown/release/*.wasm; do
  name="$(basename "$wasm")"
  size="$(wc -c <"$wasm" | tr -d ' ')"
  old=""
  [[ -n "$baseline" ]] && old="$(awk -v n="$name" '$1 == n { print $2 }' "$baseline")"
  if [[ -n "$old" ]]; then
    echo "$name $size $(( (size - old) * 100 / old ))%"
  else
    echo "$name $size"
  fi
done
