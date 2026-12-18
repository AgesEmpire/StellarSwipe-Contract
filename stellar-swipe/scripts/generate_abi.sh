#!/usr/bin/env bash
# Generate the Soroban contract spec (ABI) JSON for every contract and write it
# to abi/<contract>.json (issue #1571).
#
# The spec is read from the `contractspecv0` custom section that
# `#[contract]`, `#[contractimpl]`, `#[contracttype]`, `#[contracterror]` and
# `#[contractevent]` embed in the WASM, so the JSON always matches the
# deployed interface and is directly consumable by SDK/binding generators.
#
# Usage (from stellar-swipe/):
#   ./scripts/generate_abi.sh           build, then regenerate abi/*.json
#   ./scripts/generate_abi.sh --check   fail if committed abi/ is stale (CI)
#   SKIP_BUILD=1 ./scripts/generate_abi.sh   reuse existing WASM
#
# Requires the `stellar` CLI (cargo install --locked stellar-cli); falls back
# to the legacy `soroban` CLI if that is all that is installed.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$ROOT"

ABI_DIR="$ROOT/abi"
CHECK=0
[[ "${1:-}" == "--check" ]] && CHECK=1

if command -v stellar >/dev/null 2>&1; then
  CLI=stellar
elif command -v soroban >/dev/null 2>&1; then
  CLI=soroban
else
  echo "error: stellar CLI not found (cargo install --locked stellar-cli)" >&2
  exit 1
fi

spec_json() {
  if [[ "$CLI" == "stellar" ]]; then
    stellar contract info interface --wasm "$1" --output json-formatted
  else
    soroban contract bindings json --wasm "$1"
  fi
}

if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
  "$SCRIPT_DIR/build.sh"
fi

WASM_DIR="${OPT_DIR:-target/wasm-optimized}"
[[ -d "$WASM_DIR" ]] || WASM_DIR="${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release"
shopt -s nullglob
wasms=("$WASM_DIR"/*.wasm)
if [[ ${#wasms[@]} -eq 0 ]]; then
  echo "error: no WASM found in $WASM_DIR" >&2
  exit 1
fi

OUT_DIR="$(mktemp -d)"
trap 'rm -rf "$OUT_DIR"' EXIT

for wasm in "${wasms[@]}"; do
  name="$(basename "$wasm" .wasm)"
  name="${name%.optimized}"
  spec_json "$wasm" > "$OUT_DIR/$name.json"
  echo "  $name -> abi/$name.json"
done

if [[ $CHECK -eq 1 ]]; then
  if ! diff -ru -x README.md "$ABI_DIR" "$OUT_DIR"; then
    echo "error: abi/ is stale; run ./scripts/generate_abi.sh and commit the result" >&2
    exit 1
  fi
  echo "abi/ is up to date"
else
  mkdir -p "$ABI_DIR"
  cp "$OUT_DIR"/*.json "$ABI_DIR"/
  echo "wrote ${#wasms[@]} spec file(s) to abi/"
fi
