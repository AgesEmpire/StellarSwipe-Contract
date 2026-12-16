//! Contract name, description and version for discoverability.

use soroban_sdk::{contractimpl, contracttype, symbol_short, BytesN, Env, String};

use crate::{admin, TokenVault, TokenVaultArgs, TokenVaultClient, VaultError};

#[contracttype]
#[derive(Clone)]
pub enum MetaKey {
    Meta,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContractMeta {
    pub version: u32,
    pub name: String,
    pub description: String,
}

pub(crate) fn init(env: &Env) {
    env.storage().instance().set(
        &MetaKey::Meta,
        &ContractMeta {
            version: 1,
            name: String::from_str(env, "token_vault"),
            description: String::from_str(env, "Deposit, swap and withdraw SEP-41 tokens"),
        },
    );
}

#[contractimpl]
impl TokenVault {
    /// Read-only metadata.
    pub fn contract_info(env: Env) -> Result<ContractMeta, VaultError> {
        env.storage()
            .instance()
            .get(&MetaKey::Meta)
            .ok_or(VaultError::NotInitialized)
    }

    /// Admin: upgrade the code and bump the stored version.
    pub fn upgrade_versioned(env: Env, new_wasm_hash: BytesN<32>) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        let mut meta = Self::contract_info(env.clone())?;
        meta.version += 1;
        env.storage().instance().set(&MetaKey::Meta, &meta);
        env.events()
            .publish((symbol_short!("upgraded"),), meta.version);
        env.deployer().update_current_contract_wasm(new_wasm_hash);
        Ok(())
    }
}
