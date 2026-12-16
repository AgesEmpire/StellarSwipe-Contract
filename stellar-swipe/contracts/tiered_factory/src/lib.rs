#![no_std]
//! Deploys and registers pools keyed by token pair and fee tier. The pool WASM
//! must take `(admin, token_a, token_b, fee_bps)` as constructor arguments.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, xdr::ToXdr, Address,
    BytesN, Env,
};

pub const FEE_TIERS: [u32; 3] = [5, 30, 100];
const DAY_IN_LEDGERS: u32 = 17_280;
const TTL_EXTEND_TO: u32 = 30 * DAY_IN_LEDGERS;
const TTL_THRESHOLD: u32 = TTL_EXTEND_TO - DAY_IN_LEDGERS;

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    InvalidFeeTier = 1,
    IdenticalTokens = 2,
    PoolExists = 3,
    PoolNotFound = 4,
    NotInitialized = 5,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Admin,
    PoolWasm,
    Pool(Address, Address, u32),
}

fn key(x: Address, y: Address, fee_bps: u32) -> Result<DataKey, Error> {
    if !FEE_TIERS.contains(&fee_bps) {
        return Err(Error::InvalidFeeTier);
    }
    if x == y {
        return Err(Error::IdenticalTokens);
    }
    Ok(if x < y {
        DataKey::Pool(x, y, fee_bps)
    } else {
        DataKey::Pool(y, x, fee_bps)
    })
}

#[contract]
pub struct TieredFactory;

#[contractimpl]
impl TieredFactory {
    pub fn __constructor(env: Env, admin: Address, pool_wasm: BytesN<32>) {
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::PoolWasm, &pool_wasm);
    }

    pub fn create_pool(
        env: Env,
        token_a: Address,
        token_b: Address,
        fee_bps: u32,
    ) -> Result<Address, Error> {
        env.storage()
            .instance()
            .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        let key = key(token_a, token_b, fee_bps)?;
        if env.storage().persistent().has(&key) {
            return Err(Error::PoolExists);
        }
        let DataKey::Pool(lo, hi, _) = key.clone() else {
            return Err(Error::PoolNotFound);
        };
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(Error::NotInitialized)?;
        let wasm: BytesN<32> = env
            .storage()
            .instance()
            .get(&DataKey::PoolWasm)
            .ok_or(Error::NotInitialized)?;
        let salt = env
            .crypto()
            .sha256(&(lo.clone(), hi.clone(), fee_bps).to_xdr(&env));
        let pool = env
            .deployer()
            .with_current_contract(salt)
            .deploy_v2(wasm, (admin, lo, hi, fee_bps));
        env.storage().persistent().set(&key, &pool);
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        env.events()
            .publish((symbol_short!("pool_new"), fee_bps), pool.clone());
        Ok(pool)
    }

    pub fn get_pool(
        env: Env,
        token_a: Address,
        token_b: Address,
        fee_bps: u32,
    ) -> Result<Address, Error> {
        env.storage()
            .instance()
            .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        let key = key(token_a, token_b, fee_bps)?;
        let pool = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::PoolNotFound)?;
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        Ok(pool)
    }
}
