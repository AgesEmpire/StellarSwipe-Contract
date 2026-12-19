#![no_std]
//! Merkle-proof airdrop for LP reward tokens.
//!
//! The admin publishes a Merkle root of `(address, amount)` allocations; each
//! eligible address claims its tokens with a proof, so recipients never need
//! to be stored on-chain.
//!
//! * Leaf:   `sha256(xdr((address, amount)))`
//! * Parent: `sha256(min(a, b) || max(a, b))` (sorted pairs, so proofs carry
//!   no left/right flags).
//!
//! Claims are tracked per address and per root round: publishing a new root
//! starts a fresh round so a new reward epoch can be distributed.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, token, xdr::ToXdr,
    Address, Bytes, BytesN, Env, Vec,
};

const DAY_IN_LEDGERS: u32 = 17_280;
const TTL_EXTEND_TO: u32 = 90 * DAY_IN_LEDGERS;
const TTL_THRESHOLD: u32 = TTL_EXTEND_TO - DAY_IN_LEDGERS;

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    RootNotSet = 3,
    AlreadyClaimed = 4,
    InvalidProof = 5,
    InvalidAmount = 6,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Admin,
    Token,
    Root,
    /// Incremented every time the admin publishes a root.
    Round,
    /// `(round, claimant)` -> claimed flag.
    Claimed(u32, Address),
}

/// Leaf hash for one allocation.
pub fn leaf_hash(env: &Env, address: &Address, amount: i128) -> BytesN<32> {
    env.crypto()
        .sha256(&(address.clone(), amount).to_xdr(env))
        .into()
}

/// Parent hash of two nodes (sorted pair).
pub fn node_hash(env: &Env, a: &BytesN<32>, b: &BytesN<32>) -> BytesN<32> {
    let (first, second) = if a <= b { (a, b) } else { (b, a) };
    let mut data = Bytes::from(first.clone());
    data.append(&Bytes::from(second.clone()));
    env.crypto().sha256(&data).into()
}

/// Fold `proof` over `leaf` and compare with `root`.
pub fn verify(env: &Env, proof: &Vec<BytesN<32>>, root: &BytesN<32>, leaf: BytesN<32>) -> bool {
    let mut node = leaf;
    for sibling in proof.iter() {
        node = node_hash(env, &node, &sibling);
    }
    &node == root
}

fn bump_instance(env: &Env) {
    env.storage()
        .instance()
        .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn admin(env: &Env) -> Result<Address, Error> {
    env.storage()
        .instance()
        .get(&DataKey::Admin)
        .ok_or(Error::NotInitialized)
}

fn round(env: &Env) -> u32 {
    env.storage().instance().get(&DataKey::Round).unwrap_or(0)
}

#[contract]
pub struct LpAirdrop;

#[contractimpl]
impl LpAirdrop {
    /// Set the admin and the LP reward token. Fund the contract by
    /// transferring the reward total to its address.
    pub fn initialize(env: Env, admin: Address, token: Address) -> Result<(), Error> {
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(Error::AlreadyInitialized);
        }
        admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Token, &token);
        bump_instance(&env);
        Ok(())
    }

    /// Admin publishes a Merkle root, opening a new claim round.
    pub fn set_root(env: Env, root: BytesN<32>) -> Result<u32, Error> {
        admin(&env)?.require_auth();
        let next = round(&env) + 1;
        env.storage().instance().set(&DataKey::Root, &root);
        env.storage().instance().set(&DataKey::Round, &next);
        bump_instance(&env);
        env.events()
            .publish((symbol_short!("root_set"), next), root);
        Ok(next)
    }

    pub fn get_root(env: Env) -> Option<BytesN<32>> {
        env.storage().instance().get(&DataKey::Root)
    }

    pub fn get_round(env: Env) -> u32 {
        round(&env)
    }

    pub fn get_token(env: Env) -> Result<Address, Error> {
        env.storage()
            .instance()
            .get(&DataKey::Token)
            .ok_or(Error::NotInitialized)
    }

    /// Whether `claimant` has already claimed in the current round.
    pub fn is_claimed(env: Env, claimant: Address) -> bool {
        env.storage()
            .persistent()
            .has(&DataKey::Claimed(round(&env), claimant))
    }

    /// Verify `proof` for `(claimant, amount)` against the stored root and
    /// transfer `amount` reward tokens to `claimant`.
    pub fn claim(
        env: Env,
        claimant: Address,
        proof: Vec<BytesN<32>>,
        amount: i128,
    ) -> Result<(), Error> {
        claimant.require_auth();
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        let root: BytesN<32> = env
            .storage()
            .instance()
            .get(&DataKey::Root)
            .ok_or(Error::RootNotSet)?;
        let key = DataKey::Claimed(round(&env), claimant.clone());
        if env.storage().persistent().has(&key) {
            return Err(Error::AlreadyClaimed);
        }
        if !verify(&env, &proof, &root, leaf_hash(&env, &claimant, amount)) {
            return Err(Error::InvalidProof);
        }
        let token = Self::get_token(env.clone())?;

        env.storage().persistent().set(&key, &true);
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        bump_instance(&env);

        token::Client::new(&env, &token).transfer(
            &env.current_contract_address(),
            &claimant,
            &amount,
        );
        env.events()
            .publish((symbol_short!("claimed"), claimant), amount);
        Ok(())
    }
}
