# Contract ABI (Soroban contract spec)

One JSON file per contract, generated from the `contractspecv0` section of the
built WASM by `scripts/generate_abi.sh` (issue #1571). It lists every exported
function with its argument and return types, plus every `#[contracttype]`,
`#[contracterror]` and event type. SDKs and frontends can consume it directly
or feed it to `stellar contract bindings`.

```bash
cd stellar-swipe
./scripts/generate_abi.sh          # build + regenerate abi/*.json
./scripts/generate_abi.sh --check  # CI: fail if abi/ is out of date
```

Regenerate and commit whenever a public contract function or type changes.
Breaking-change detection on exports and spec hash stays in `abi-baselines/`.
