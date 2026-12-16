#![no_std]
//! Pool factory that charges a creation fee, paid to a treasury and waived for
//! the admin. The pool WASM must take `(token_a, token_b)` as constructor
//! arguments.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, token, xdr::ToXdr,
    Address, BytesN, Env,
};

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    NotInitialized = 1,
    InvalidAmount = 2,
    IdenticalTokens = 3,
    PoolExists = 4,
}

#[contracttype]
#[derive(Clone)]
pub struct Config {
    pub admin: Address,
    pub pool_wasm: BytesN<32>,
    pub fee_token: Address,
    pub fee_amount: i128,
    pub treasury: Address,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Config,
    Pool(Address, Address),
}

fn load(env: &Env) -> Result<Config, Error> {
    env.storage()
        .instance()
        .get(&DataKey::Config)
        .ok_or(Error::NotInitialized)
}

/// Collect the creation fee from `creator` unless they are the admin.
fn charge(env: &Env, config: &Config, creator: &Address) {
    if *creator != config.admin && config.fee_amount > 0 {
        token::Client::new(env, &config.fee_token).transfer(
            creator,
            &config.treasury,
            &config.fee_amount,
        );
    }
}

#[contract]
pub struct PaidPoolFactory;

#[contractimpl]
impl PaidPoolFactory {
    pub fn __constructor(
        env: Env,
        admin: Address,
        pool_wasm: BytesN<32>,
        fee_token: Address,
        fee_amount: i128,
        treasury: Address,
    ) -> Result<(), Error> {
        if fee_amount < 0 {
            return Err(Error::InvalidAmount);
        }
        env.storage().instance().set(
            &DataKey::Config,
            &Config {
                admin,
                pool_wasm,
                fee_token,
                fee_amount,
                treasury,
            },
        );
        Ok(())
    }

    /// Admin: change the creation fee.
    pub fn set_fee(env: Env, fee_amount: i128) -> Result<(), Error> {
        let mut config = load(&env)?;
        config.admin.require_auth();
        if fee_amount < 0 {
            return Err(Error::InvalidAmount);
        }
        config.fee_amount = fee_amount;
        env.storage().instance().set(&DataKey::Config, &config);
        Ok(())
    }

    pub fn create_pool(
        env: Env,
        creator: Address,
        token_a: Address,
        token_b: Address,
    ) -> Result<Address, Error> {
        creator.require_auth();
        if token_a == token_b {
            return Err(Error::IdenticalTokens);
        }
        let (lo, hi) = if token_a < token_b {
            (token_a, token_b)
        } else {
            (token_b, token_a)
        };
        let key = DataKey::Pool(lo.clone(), hi.clone());
        if env.storage().persistent().has(&key) {
            return Err(Error::PoolExists);
        }
        let config = load(&env)?;
        charge(&env, &config, &creator);
        let salt = env
            .crypto()
            .sha256(&(lo.clone(), hi.clone()).to_xdr(&env));
        let pool = env
            .deployer()
            .with_current_contract(salt)
            .deploy_v2(config.pool_wasm, (lo, hi));
        env.storage().persistent().set(&key, &pool);
        env.events()
            .publish((symbol_short!("pool_new"),), pool.clone());
        Ok(pool)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::testutils::Address as _;
    use soroban_sdk::token::{StellarAssetClient, TokenClient};

    #[test]
    fn the_fee_is_charged_and_waived_for_the_admin() {
        let env = Env::default();
        // The transfer is authorised outside a contract entrypoint here.
        env.mock_all_auths_allowing_non_root_auth();
        let admin = Address::generate(&env);
        let creator = Address::generate(&env);
        let treasury = Address::generate(&env);
        let token = env
            .register_stellar_asset_contract_v2(admin.clone())
            .address();
        StellarAssetClient::new(&env, &token).mint(&creator, &100);
        let wasm = BytesN::from_array(&env, &[1; 32]);
        let id = env.register(
            PaidPoolFactory,
            (admin.clone(), wasm, token.clone(), 40i128, treasury.clone()),
        );
        env.as_contract(&id, || {
            let config = load(&env).unwrap();
            charge(&env, &config, &creator);
            charge(&env, &config, &admin);
        });
        assert_eq!(TokenClient::new(&env, &token).balance(&treasury), 40);
    }
}
