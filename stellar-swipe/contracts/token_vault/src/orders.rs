//! Limit orders against the vault's swap curve. Funds are taken out of the
//! owner's vault balance when the order is placed.

use soroban_sdk::{contractimpl, contracttype, Address, Env};

use crate::{
    do_swap, get_i128, guarded, require_allowed, set_i128, DataKey, TokenVault, TokenVaultArgs,
    TokenVaultClient, VaultError,
};

/// `target_price` is the minimum output per input unit, scaled by this.
pub const PRICE_SCALE: i128 = 10_000_000;

#[contracttype]
#[derive(Clone)]
pub enum OrderKey {
    Next,
    Order(u64),
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Order {
    pub owner: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub amount: i128,
    pub target_price: i128,
    pub expiry: u64,
}

fn load(env: &Env, id: u64) -> Result<Order, VaultError> {
    env.storage()
        .persistent()
        .get(&OrderKey::Order(id))
        .ok_or(VaultError::OrderNotFound)
}

fn credit(env: &Env, owner: &Address, token: &Address, amount: i128) -> Result<(), VaultError> {
    let key = DataKey::Balance(owner.clone(), token.clone());
    let balance = get_i128(env, &key)
        .checked_add(amount)
        .ok_or(VaultError::Overflow)?;
    set_i128(env, &key, balance);
    Ok(())
}

#[contractimpl]
impl TokenVault {
    pub fn place_order(
        env: Env,
        owner: Address,
        token_in: Address,
        token_out: Address,
        amount: i128,
        target_price: i128,
        expiry: u64,
    ) -> Result<u64, VaultError> {
        owner.require_auth();
        if amount <= 0 || target_price <= 0 {
            return Err(VaultError::InvalidAmount);
        }
        if token_in == token_out {
            return Err(VaultError::IdenticalTokens);
        }
        if expiry <= env.ledger().timestamp() {
            return Err(VaultError::OrderExpired);
        }
        require_allowed(&env, &token_in)?;
        require_allowed(&env, &token_out)?;
        let key = DataKey::Balance(owner.clone(), token_in.clone());
        let balance = get_i128(&env, &key);
        if balance < amount {
            return Err(VaultError::InsufficientBalance);
        }
        set_i128(&env, &key, balance - amount);
        let id: u64 = env.storage().instance().get(&OrderKey::Next).unwrap_or(0);
        env.storage().instance().set(&OrderKey::Next, &(id + 1));
        env.storage().persistent().set(
            &OrderKey::Order(id),
            &Order {
                owner,
                token_in,
                token_out,
                amount,
                target_price,
                expiry,
            },
        );
        Ok(id)
    }

    /// Callable by anyone while the order is live and the price is met.
    pub fn execute_order(env: Env, id: u64) -> Result<i128, VaultError> {
        let order = load(&env, id)?;
        if env.ledger().timestamp() >= order.expiry {
            return Err(VaultError::OrderExpired);
        }
        let product = order
            .amount
            .checked_mul(order.target_price)
            .ok_or(VaultError::Overflow)?;
        // Round up so the owner never receives less than the target.
        let min_out = product / PRICE_SCALE + i128::from(product % PRICE_SCALE != 0);
        guarded(&env, || {
            credit(&env, &order.owner, &order.token_in, order.amount)?;
            let out = do_swap(
                &env,
                &order.owner,
                &order.token_in,
                &order.token_out,
                order.amount,
                min_out,
            )
            .map_err(|e| {
                if e == VaultError::SlippageExceeded {
                    VaultError::PriceNotMet
                } else {
                    e
                }
            })?;
            env.storage().persistent().remove(&OrderKey::Order(id));
            Ok(out)
        })
    }

    /// Owner: cancel an order, live or expired, and get the funds back.
    pub fn cancel_order(env: Env, id: u64) -> Result<(), VaultError> {
        let order = load(&env, id)?;
        order.owner.require_auth();
        credit(&env, &order.owner, &order.token_in, order.amount)?;
        env.storage().persistent().remove(&OrderKey::Order(id));
        Ok(())
    }

    pub fn get_order(env: Env, id: u64) -> Option<Order> {
        env.storage().persistent().get(&OrderKey::Order(id))
    }
}
