//! Off-chain signed approvals over vault balances.
//!
//! An owner registers an Ed25519 key once. Anyone can then submit a signed
//! permit, and the named spender moves funds with `transfer_from`. The signed
//! message is the XDR of
//! `(vault, owner, spender, token, amount, nonce, deadline)`.

use soroban_sdk::{
    contracterror, contractimpl, contracttype, xdr::ToXdr, Address, BytesN, Env,
};

use crate::{get_i128, set_i128, DataKey, TokenVault, TokenVaultArgs, TokenVaultClient};

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum PermitError {
    Expired = 101,
    NoKey = 102,
    AllowanceExceeded = 103,
    InvalidAmount = 104,
    InsufficientBalance = 105,
}

#[contracttype]
#[derive(Clone)]
pub enum PermitKey {
    Key(Address),
    Nonce(Address),
    /// owner, spender, token
    Allowance(Address, Address, Address),
}

#[contractimpl]
impl TokenVault {
    pub fn register_permit_key(env: Env, owner: Address, public_key: BytesN<32>) {
        owner.require_auth();
        env.storage()
            .persistent()
            .set(&PermitKey::Key(owner), &public_key);
    }

    pub fn permit_nonce(env: Env, owner: Address) -> u64 {
        env.storage()
            .persistent()
            .get(&PermitKey::Nonce(owner))
            .unwrap_or(0)
    }

    pub fn permit(
        env: Env,
        owner: Address,
        spender: Address,
        token: Address,
        amount: i128,
        deadline: u64,
        signature: BytesN<64>,
    ) -> Result<(), PermitError> {
        if env.ledger().timestamp() > deadline {
            return Err(PermitError::Expired);
        }
        if amount < 0 {
            return Err(PermitError::InvalidAmount);
        }
        let key: BytesN<32> = env
            .storage()
            .persistent()
            .get(&PermitKey::Key(owner.clone()))
            .ok_or(PermitError::NoKey)?;
        let nonce = Self::permit_nonce(env.clone(), owner.clone());
        let message = (
            env.current_contract_address(),
            owner.clone(),
            spender.clone(),
            token.clone(),
            amount,
            nonce,
            deadline,
        )
            .to_xdr(&env);
        // Traps on a bad signature, including a replay with a used nonce.
        env.crypto().ed25519_verify(&key, &message, &signature);
        env.storage()
            .persistent()
            .set(&PermitKey::Nonce(owner.clone()), &(nonce + 1));
        env.storage().persistent().set(
            &PermitKey::Allowance(owner, spender, token),
            &(amount, deadline),
        );
        Ok(())
    }

    /// Spend a permitted allowance, moving vault balance from `owner` to `to`.
    pub fn transfer_from(
        env: Env,
        spender: Address,
        owner: Address,
        token: Address,
        to: Address,
        amount: i128,
    ) -> Result<(), PermitError> {
        spender.require_auth();
        if amount <= 0 {
            return Err(PermitError::InvalidAmount);
        }
        let key = PermitKey::Allowance(owner.clone(), spender, token.clone());
        let (allowance, deadline): (i128, u64) =
            env.storage().persistent().get(&key).unwrap_or((0, 0));
        if env.ledger().timestamp() > deadline {
            return Err(PermitError::Expired);
        }
        if amount > allowance {
            return Err(PermitError::AllowanceExceeded);
        }
        let from_key = DataKey::Balance(owner, token.clone());
        let balance = get_i128(&env, &from_key);
        if amount > balance {
            return Err(PermitError::InsufficientBalance);
        }
        env.storage()
            .persistent()
            .set(&key, &(allowance - amount, deadline));
        set_i128(&env, &from_key, balance - amount);
        let to_key = DataKey::Balance(to, token);
        set_i128(&env, &to_key, get_i128(&env, &to_key) + amount);
        Ok(())
    }
}
