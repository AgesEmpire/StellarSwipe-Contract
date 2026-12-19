#!/usr/bin/env bash
# Build, upload, deploy and initialize StellarSwipe contracts with the Stellar CLI.
#
#   NETWORK=testnet SOURCE_ACCOUNT=alice ADMIN_ADDRESS=G... \
#   REWARD_TOKEN=C... ./stellar-swipe/scripts/deploy.sh
#
# Required env:
#   SOURCE_ACCOUNT   stellar CLI identity name or secret key used to sign/pay.
#   ADMIN_ADDRESS    G... admin passed to initialize (must be SOURCE_ACCOUNT's key,
#                    since initialize calls admin.require_auth()).
# Optional env:
#   NETWORK          testnet (default) | mainnet | futurenet | local
#   RPC_URL / NETWORK_PASSPHRASE   override the network defaults
#   FEE_BPS          swap fee for StellarSwipeContract (default 30 = 0.30%)
#   REWARD_TOKEN     C... LP reward token; when set, lp_airdrop is deployed too
#   MERKLE_ROOT      64-hex root; when set with REWARD_TOKEN, published via set_root
#   POOL_TOKEN_A, POOL_TOKEN_B, POOL_AMOUNT_A, POOL_AMOUNT_B
#                    when all set, seed the first swap pool with add_liquidity
#   CONTRACTS        space-separated subset to deploy (default "stellar_swipe lp_airdrop")
#   SKIP_BUILD=1     reuse already-built WASM
#   DEPLOYMENTS_FILE output file (default <repo>/deployments/deployments.json)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SWIPE="$(cd "$SCRIPT_DIR/.." && pwd)"
ROOT="$(cd "$SWIPE/.." && pwd)"
NETWORK="${NETWORK:-testnet}"
FEE_BPS="${FEE_BPS:-30}"
CONTRACTS="${CONTRACTS:-stellar_swipe lp_airdrop}"
OUT="${DEPLOYMENTS_FILE:-$ROOT/deployments/deployments.json}"
WASM_DIR="$SWIPE/target/wasm32v1-none/release"

die() { echo "error: $*" >&2; exit 1; }
log() { echo "==> $*"; }

command -v stellar >/dev/null || die "stellar CLI not found (https://developers.stellar.org/docs/tools/cli)"
command -v jq >/dev/null || die "jq not found"
[[ -n "${SOURCE_ACCOUNT:-}" ]] || die "SOURCE_ACCOUNT is required"
[[ -n "${ADMIN_ADDRESS:-}" ]] || die "ADMIN_ADDRESS is required"
[[ "$ADMIN_ADDRESS" =~ ^G[A-Z2-7]{55}$ ]] || die "ADMIN_ADDRESS must be a G... strkey"

case "$NETWORK" in
  testnet)
    RPC_URL="${RPC_URL:-https://soroban-testnet.stellar.org}"
    NETWORK_PASSPHRASE="${NETWORK_PASSPHRASE:-Test SDF Network ; September 2015}" ;;
  mainnet)
    RPC_URL="${RPC_URL:?RPC_URL is required for mainnet (choose a Soroban RPC provider)}"
    NETWORK_PASSPHRASE="${NETWORK_PASSPHRASE:-Public Global Stellar Network ; September 2015}" ;;
  futurenet)
    RPC_URL="${RPC_URL:-https://rpc-futurenet.stellar.org}"
    NETWORK_PASSPHRASE="${NETWORK_PASSPHRASE:-Test SDF Future Network ; October 2022}" ;;
  local)
    RPC_URL="${RPC_URL:-http://localhost:8000/soroban/rpc}"
    NETWORK_PASSPHRASE="${NETWORK_PASSPHRASE:-Standalone Network ; February 2017}" ;;
  *) die "unknown NETWORK '$NETWORK'" ;;
esac
NET_ARGS=(--rpc-url "$RPC_URL" --network-passphrase "$NETWORK_PASSPHRASE" --source-account "$SOURCE_ACCOUNT")

if [[ "$NETWORK" == "mainnet" && "${CONFIRM_MAINNET:-}" != "yes" ]]; then
  read -r -p "Deploy to MAINNET as $ADMIN_ADDRESS? type 'yes': " ans
  [[ "$ans" == "yes" ]] || die "aborted"
fi

# --- 1. build ---------------------------------------------------------------
if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
  for c in $CONTRACTS; do
    log "build $c"
    (cd "$SWIPE" && stellar contract build --package "$c")
  done
fi

mkdir -p "$(dirname "$OUT")"
[[ -s "$OUT" ]] || echo '{}' >"$OUT"

record() { # record <contract> <field> <value>
  local tmp; tmp="$(mktemp)"
  jq --arg n "$NETWORK" --arg c "$1" --arg k "$2" --arg v "$3" \
    '.[$n][$c][$k] = $v' "$OUT" >"$tmp" && mv "$tmp" "$OUT"
}

invoke() { # invoke <contract-id> <fn> [args...]
  local id="$1"; shift
  stellar contract invoke --id "$id" "${NET_ARGS[@]}" --send=yes -- "$@"
}

# --- 2. upload + 3. deploy ---------------------------------------------------
declare -A IDS
for c in $CONTRACTS; do
  wasm="$WASM_DIR/$c.wasm"
  [[ -f "$wasm" ]] || die "missing $wasm (run without SKIP_BUILD)"
  if [[ "$c" == "lp_airdrop" && -z "${REWARD_TOKEN:-}" ]]; then
    log "skip lp_airdrop (REWARD_TOKEN not set)"; continue
  fi
  log "upload $c"
  hash="$(stellar contract upload --wasm "$wasm" "${NET_ARGS[@]}" | tail -n1)"
  log "deploy $c (wasm $hash)"
  id="$(stellar contract deploy --wasm-hash "$hash" "${NET_ARGS[@]}" | tail -n1)"
  IDS[$c]="$id"
  record "$c" wasm_hash "$hash"
  record "$c" contract_id "$id"
  record "$c" deployed_at "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "    $c -> $id"
done

# --- 4. initialize -----------------------------------------------------------
if [[ -n "${IDS[stellar_swipe]:-}" ]]; then
  id="${IDS[stellar_swipe]}"
  log "initialize stellar_swipe (fee ${FEE_BPS} bps)"
  invoke "$id" initialize --admin "$ADMIN_ADDRESS" --fee_bps "$FEE_BPS"
  log "smoke test: ping -> $(invoke "$id" ping)"
  record stellar_swipe admin "$ADMIN_ADDRESS"
  if [[ -n "${POOL_TOKEN_A:-}" && -n "${POOL_TOKEN_B:-}" && -n "${POOL_AMOUNT_A:-}" && -n "${POOL_AMOUNT_B:-}" ]]; then
    log "seed pool $POOL_TOKEN_A / $POOL_TOKEN_B"
    invoke "$id" add_liquidity --token_a "$POOL_TOKEN_A" --token_b "$POOL_TOKEN_B" \
      --amount_a "$POOL_AMOUNT_A" --amount_b "$POOL_AMOUNT_B"
  fi
fi

if [[ -n "${IDS[lp_airdrop]:-}" ]]; then
  id="${IDS[lp_airdrop]}"
  log "initialize lp_airdrop (token $REWARD_TOKEN)"
  invoke "$id" initialize --admin "$ADMIN_ADDRESS" --token "$REWARD_TOKEN"
  record lp_airdrop admin "$ADMIN_ADDRESS"
  record lp_airdrop reward_token "$REWARD_TOKEN"
  if [[ -n "${MERKLE_ROOT:-}" ]]; then
    log "set_root $MERKLE_ROOT"
    invoke "$id" set_root --root "$MERKLE_ROOT"
    record lp_airdrop merkle_root "$MERKLE_ROOT"
  fi
fi

log "done; addresses written to $OUT"
jq --arg n "$NETWORK" '.[$n]' "$OUT"
