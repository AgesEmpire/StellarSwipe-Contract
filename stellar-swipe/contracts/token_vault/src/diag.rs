//! Diagnostic events. All use the topics `("diag", kind)`, so indexers can
//! separate them from business events. Off until the admin enables them.

use soroban_sdk::{contractimpl, contracttype, symbol_short, Address, Env, IntoVal, Symbol, Val};

use crate::{admin, TokenVault, TokenVaultArgs, TokenVaultClient, VaultError};

#[contracttype]
#[derive(Clone)]
pub enum DiagKey {
    Enabled,
}

fn emit<D: IntoVal<Env, Val>>(env: &Env, kind: Symbol, data: D) {
    let enabled: bool = env
        .storage()
        .instance()
        .get(&DiagKey::Enabled)
        .unwrap_or(false);
    if enabled {
        env.events().publish((symbol_short!("diag"), kind), data);
    }
}

pub(crate) fn auth(env: &Env, who: &Address) {
    emit(env, symbol_short!("auth"), who.clone());
}

/// `(amount_in, amount_out)` of a priced swap.
pub(crate) fn pricing(env: &Env, amount_in: i128, amount_out: i128) {
    emit(env, symbol_short!("price"), (amount_in, amount_out));
}

pub(crate) fn reserve(env: &Env, token: &Address, value: i128) {
    emit(env, symbol_short!("reserve"), (token.clone(), value));
}

#[contractimpl]
impl TokenVault {
    /// Admin: turn diagnostic events on or off.
    pub fn set_diagnostics(env: Env, enabled: bool) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        env.storage().instance().set(&DiagKey::Enabled, &enabled);
        Ok(())
    }
}
