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
        env.storage().persistent().set(&key, &pool);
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
        let (lo, hi) = sorted(token_a, token_b)?;
        let key = DataKey::Pool(lo.clone(), hi.clone());
        if env.storage().persistent().has(&key) {
            return Err(Error::PoolExists);
        }
        pool.require_auth();
        env.storage().persistent().set(&key, &pool);
        env.events()
            .publish((symbol_short!("pool_reg"),), (lo, hi, pool));
        Ok(())
    }

    pub fn get_pool(env: Env, token_a: Address, token_b: Address) -> Result<Address, Error> {
        let (lo, hi) = sorted(token_a, token_b)?;
        env.storage()
            .persistent()
            .get(&DataKey::Pool(lo, hi))
            .ok_or(Error::PoolNotFound)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use soroban_sdk::testutils::Address as _;
    use soroban_sdk::Env;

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
