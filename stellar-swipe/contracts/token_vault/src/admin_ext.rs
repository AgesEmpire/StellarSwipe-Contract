//! Whitelist entrypoints under their issue names, and contract upgrades.

use soroban_sdk::{contractimpl, symbol_short, Address, BytesN, Env};

use crate::{admin, TokenVault, TokenVaultArgs, TokenVaultClient, VaultError};

#[contractimpl]
impl TokenVault {
    /// Admin: whitelist `token` for swaps and liquidity.
    pub fn add_token(env: Env, token: Address) -> Result<(), VaultError> {
        Self::add_allowed_token(env, token)
    }

    /// Admin: remove `token` from the whitelist.
    pub fn remove_token(env: Env, token: Address) -> Result<(), VaultError> {
        Self::remove_allowed_token(env, token)
    }

    pub fn is_whitelisted(env: Env, token: Address) -> bool {
        Self::is_token_allowed(env, token)
    }

    /// Admin: replace the contract code with an already uploaded WASM. The
    /// host rejects a hash that was never uploaded.
    pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        if new_wasm_hash == BytesN::from_array(&env, &[0; 32]) {
            return Err(VaultError::InvalidWasmHash);
        }
        env.events()
            .publish((symbol_short!("upgraded"),), new_wasm_hash.clone());
        env.deployer().update_current_contract_wasm(new_wasm_hash);
        Ok(())
    }
}
