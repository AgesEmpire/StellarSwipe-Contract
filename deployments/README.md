# Deployments

This directory holds deployment tooling and release artifacts for the Soroban
contracts in this repository.

## Contract release artifact manifest

Every deployable Soroban WASM artifact must ship with a matching entry in the
release manifest (`deployments/release-manifest.json`). Each entry records the
contract name, interface version, checksum, and source revision so that CI can
reject incomplete or mismatched manifests before a release is published.

### Manifest entry shape

```json
{
  "contract": "token",
  "interfaceVersion": "1.0.0",
  "checksum": "sha256:<hex>",
  "sourceRevision": "<git-commit-sha>",
  "artifact": "target/wasm32-unknown-unknown/release/token.wasm"
}
```

### Verification command

Run the manifest validation before publishing a release. It checks that every
built WASM artifact has a manifest entry with a matching contract name,
interface version, checksum, and source revision, and fails if any entry is
missing, mismatched, or if a WASM file has been tampered with (checksum
mismatch):

```sh
./scripts/verify-release-manifest.sh
```

The command exits non-zero when:

- a deployable WASM artifact has no manifest entry,
- a manifest entry references a missing artifact,
- the contract name or interface version does not match the artifact,
- the recorded checksum does not match the built WASM (tampered artifact),
- the source revision does not match the current release revision.

CI runs this command as part of the release workflow, so an incomplete or
mismatched manifest blocks the release.

## Deploying with the Stellar CLI (`stellar-swipe/scripts/deploy.sh`)

The script builds, uploads, deploys and initializes `stellar_swipe`
(`StellarSwipeContract`, the swap entry point) and `lp_airdrop` (Merkle LP
reward airdrop), and logs every address to `deployments/deployments.json`
(keyed by network, then contract: `wasm_hash`, `contract_id`, `admin`, ...).

### Prerequisites

- Rust with the `wasm32v1-none` target: `rustup target add wasm32v1-none`
- Stellar CLI (`cargo install --locked stellar-cli`) and `jq`
- A funded identity: `stellar keys generate deployer --network testnet --fund`

### Testnet

```sh
export NETWORK=testnet
export SOURCE_ACCOUNT=deployer
export ADMIN_ADDRESS=$(stellar keys address deployer)
export REWARD_TOKEN=C...            # optional: deploys lp_airdrop
export MERKLE_ROOT=<64 hex chars>   # optional: publishes the airdrop root
./stellar-swipe/scripts/deploy.sh
```

Verify the deployment:

```sh
stellar contract invoke --id $(jq -r .testnet.stellar_swipe.contract_id deployments/deployments.json) \
  --network testnet --source-account deployer -- ping     # => "pong"
```

Optionally seed the first swap pool during deploy with `POOL_TOKEN_A`,
`POOL_TOKEN_B`, `POOL_AMOUNT_A`, `POOL_AMOUNT_B` (transferred from the admin).

### Mainnet

1. Create/import a dedicated key: `stellar keys add mainnet-deployer --secret-key`
   (never commit it) and fund it with XLM.
2. Pick a Soroban RPC provider and export `RPC_URL` (required on mainnet).
3. Run:

```sh
NETWORK=mainnet RPC_URL=https://<provider> SOURCE_ACCOUNT=mainnet-deployer \
ADMIN_ADDRESS=$(stellar keys address mainnet-deployer) REWARD_TOKEN=C... \
./stellar-swipe/scripts/deploy.sh
```

The script asks for confirmation on mainnet (set `CONFIRM_MAINNET=yes` in CI).
Other knobs: `FEE_BPS` (default 30), `CONTRACTS` (subset to deploy),
`SKIP_BUILD=1`, `DEPLOYMENTS_FILE`.
