#![no_std]
//! Deploys one pool per token pair and keeps the registry. The pool WASM must
//! take `(admin, token_a, token_b, fee_bps)` as constructor arguments.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, xdr::ToXdr, Address, BytesN,
    Env,
};

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    IdenticalTokens = 1,
    PoolExists = 2,
    PoolNotFound = 3,
    NotInitialized = 4,
    InvalidFee = 5,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    PoolWasm,
    Pool(Address, Address),
}

/// Ledgers per day at about five seconds per ledger.
pub const DAY_IN_LEDGERS: u32 = 17_280;
/// Registry entries live for the lifetime of the pool, so keep ~1 year of rent.
pub const PERSISTENT_TTL_EXTEND_TO: u32 = 365 * DAY_IN_LEDGERS;
pub const PERSISTENT_TTL_THRESHOLD: u32 = PERSISTENT_TTL_EXTEND_TO - 30 * DAY_IN_LEDGERS;
/// Instance storage (the pool WASM hash) is touched on every call.
pub const INSTANCE_TTL_EXTEND_TO: u32 = 30 * DAY_IN_LEDGERS;
pub const INSTANCE_TTL_THRESHOLD: u32 = INSTANCE_TTL_EXTEND_TO - DAY_IN_LEDGERS;

fn bump_instance(env: &Env) {
    env.storage()
        .instance()
        .extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
}

fn save_pool(env: &Env, key: &DataKey, pool: &Address) {
    let storage = env.storage().persistent();
    storage.set(key, pool);
    storage.extend_ttl(key, PERSISTENT_TTL_THRESHOLD, PERSISTENT_TTL_EXTEND_TO);
}

fn sorted(x: Address, y: Address) -> Result<(Address, Address), Error> {
    if x == y {
        return Err(Error::IdenticalTokens);
    }
    Ok(if x < y { (x, y) } else { (y, x) })
}

#[contract]
pub struct PoolFactory;

#[contractimpl]
impl PoolFactory {
    pub fn __constructor(env: Env, pool_wasm: BytesN<32>) {
        env.storage().instance().set(&DataKey::PoolWasm, &pool_wasm);
        bump_instance(&env);
    }

    /// Permissionless pool creation for a token pair + fee tier.
    /// Deploys a new pool contract and stores the pair -> pool mapping.
    pub fn create_pool(
        env: Env,
        token_a: Address,
        token_b: Address,
        fee_bps: u32,
    ) -> Result<Address, Error> {
        if fee_bps == 0 {
            return Err(Error::InvalidFee);
        }
        bump_instance(&env);
        let (lo, hi) = sorted(token_a, token_b)?;
        let key = DataKey::Pool(lo.clone(), hi.clone());
        if env.storage().persistent().has(&key) {
            return Err(Error::PoolExists);
        }
        let wasm: BytesN<32> = env
            .storage()
            .instance()
            .get(&DataKey::PoolWasm)
            .ok_or(Error::NotInitialized)?;
        let salt = env
            .crypto()
            .sha256(&(lo.clone(), hi.clone(), fee_bps).to_xdr(&env));
        let admin = env.current_contract_address();
        let pool = env
            .deployer()
            .with_current_contract(salt)
            .deploy_v2(wasm, (admin, lo.clone(), hi.clone(), fee_bps));
        save_pool(&env, &key, &pool);
        env.events()
            .publish((symbol_short!("pool_new"), lo, hi), pool.clone());
        Ok(pool)
    }

    /// Register an existing pool contract for a token pair.
    /// Rejects duplicate pair registration.
    pub fn register_pool(
        env: Env,
        token_a: Address,
        token_b: Address,
        pool: Address,
    ) -> Result<(), Error> {
        bump_instance(&env);
        let (lo, hi) = sorted(token_a, token_b)?;
        let key = DataKey::Pool(lo.clone(), hi.clone());
        if env.storage().persistent().has(&key) {
            return Err(Error::PoolExists);
        }
        pool.require_auth();
        save_pool(&env, &key, &pool);
        env.events()
            .publish((symbol_short!("pool_reg"),), (lo, hi, pool));
        Ok(())
    }

    pub fn get_pool(env: Env, token_a: Address, token_b: Address) -> Result<Address, Error> {
        bump_instance(&env);
        let (lo, hi) = sorted(token_a, token_b)?;
        let key = DataKey::Pool(lo, hi);
        let storage = env.storage().persistent();
        let pool: Address = storage.get(&key).ok_or(Error::PoolNotFound)?;
        storage.extend_ttl(&key, PERSISTENT_TTL_THRESHOLD, PERSISTENT_TTL_EXTEND_TO);
        Ok(pool)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use soroban_sdk::testutils::Address as _;
    use soroban_sdk::Env;

    #[test]
    fn registry_entry_survives_simulated_ttl_periods() {
        use soroban_sdk::testutils::{storage::Persistent as _, Ledger};
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register(PoolFactory, (BytesN::from_array(&env, &[0u8; 32]),));
        let client = PoolFactoryClient::new(&env, &contract_id);
        let token_a = Address::generate(&env);
        let token_b = Address::generate(&env);
        let pool = Address::generate(&env);
        client.register_pool(&token_a, &token_b, &pool);

        let key = DataKey::Pool(
            if token_a < token_b { token_a.clone() } else { token_b.clone() },
            if token_a < token_b { token_b.clone() } else { token_a.clone() },
        );
        let ttl = env.as_contract(&contract_id, || env.storage().persistent().get_ttl(&key));
        assert!(ttl >= PERSISTENT_TTL_THRESHOLD);

        // Advance ~400 days (beyond the original TTL) in 20-day steps, touching
        // the entry each time; both it and the instance must stay readable.
        for _ in 0..20 {
            env.ledger().with_mut(|l| l.sequence_number += 20 * DAY_IN_LEDGERS);
            assert_eq!(client.get_pool(&token_a, &token_b), pool);
        }
    }

    #[test]
    fn register_and_lookup_pool() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register(PoolFactory, (BytesN::from_array(&env, &[0u8; 32]),));
        let client = PoolFactoryClient::new(&env, &contract_id);

        let token_a = Address::generate(&env);
        let token_b = Address::generate(&env);
        let pool = Address::generate(&env);

        client.register_pool(&token_a, &token_b, &pool);
        let got = client.get_pool(&token_a, &token_b);
        assert_eq!(got, pool);

        // lookup is order-independent
        let got2 = client.get_pool(&token_b, &token_a);
        assert_eq!(got2, pool);
    }

    #[test]
    fn duplicate_registration_rejected() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register(PoolFactory, (BytesN::from_array(&env, &[0u8; 32]),));
        let client = PoolFactoryClient::new(&env, &contract_id);

        let token_a = Address::generate(&env);
        let token_b = Address::generate(&env);
        let pool = Address::generate(&env);
        let other = Address::generate(&env);

        client.register_pool(&token_a, &token_b, &pool);
        let err = client.try_register_pool(&token_b, &token_a, &other);
        assert_eq!(err, Err(Ok(Error::PoolExists)));
    }

    #[test]
    fn missing_pool_returns_error() {
        let env = Env::default();
        let contract_id = env.register(PoolFactory, (BytesN::from_array(&env, &[0u8; 32]),));
        let client = PoolFactoryClient::new(&env, &contract_id);

        let token_a = Address::generate(&env);
        let token_b = Address::generate(&env);
        let err = client.try_get_pool(&token_a, &token_b);
        assert_eq!(err, Err(Ok(Error::PoolNotFound)));
    }
}
