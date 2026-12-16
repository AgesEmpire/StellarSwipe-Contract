#!/usr/bin/env bash
# Deploy token_vault to Soroban testnet and run fund, deposit, swap and
# withdraw with real transactions. Needs the Stellar CLI and the
# wasm32-unknown-unknown target.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

net=testnet
run="e2e-$(date +%s)"
log() { echo "[$(date -u +%H:%M:%SZ)] $*"; }
assert_eq() {
  if [[ "$1" != "$2" ]]; then
    echo "FAIL: $3: expected $2, got $1" >&2
    exit 1
  fi
  log "ok: $3 = $1"
}

for who in admin user; do
  stellar keys generate "$run-$who" --network "$net" --fund
done
admin="$(stellar keys address "$run-admin")"
user="$(stellar keys address "$run-user")"

cargo build -p token_vault --target wasm32-unknown-unknown --release
vault="$(stellar contract deploy --network "$net" --source "$run-admin" \
  --wasm target/wasm32-unknown-unknown/release/token_vault.wasm)"
log "vault: $vault"

# call <key> <contract> <function> [args...]
call() {
  local key="$1" id="$2"
  shift 2
  stellar contract invoke --network "$net" --source "$run-$key" --id "$id" -- "$@" | tr -d '"'
}

call admin "$vault" initialize --admin "$admin"

tokens=()
for code in E2EA E2EB; do
  asset="$code:$admin"
  stellar tx new change-trust --network "$net" --source "$run-user" --line "$asset"
  id="$(stellar contract asset deploy --network "$net" --source "$run-admin" --asset "$asset")"
  tokens+=("$id")
  call admin "$id" mint --to "$user" --amount 100000
  call admin "$vault" add_allowed_token --token "$id"
  # The issuer mints by transferring, so the admin needs no trustline.
  call admin "$vault" fund_reserve --token "$id" --amount 1000000
done
a="${tokens[0]}"
b="${tokens[1]}"

call user "$vault" deposit --user "$user" --token "$a" --amount 10000
assert_eq "$(call user "$vault" balance --user "$user" --token "$a")" 10000 "deposit balance"

expected=$((1000000 * 10000 / 1010000))
out="$(call user "$vault" swap --user "$user" --from_token "$a" --to_token "$b" \
  --amount_in 10000 --min_out "$expected")"
assert_eq "$out" "$expected" "swap output"

call user "$vault" withdraw --user "$user" --token "$b" --amount "$out"
assert_eq "$(call user "$vault" balance --user "$user" --token "$b")" 0 "balance after withdraw"
log "all checks passed"
