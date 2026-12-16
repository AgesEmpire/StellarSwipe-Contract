#![no_std]
//! Airdrop distributor: eligible addresses claim by Merkle proof.
//!
//! A leaf is `sha256(xdr((index, address, amount)))`. A parent is the SHA-256
//! of its two children concatenated in ascending byte order, so proofs carry no
//! left/right flags.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, token, xdr::ToXdr,
    Address, Bytes, BytesN, Env, Vec,
};

const DAY_IN_LEDGERS: u32 = 17_280;
const TTL_EXTEND_TO: u32 = 90 * DAY_IN_LEDGERS;
const TTL_THRESHOLD: u32 = TTL_EXTEND_TO - DAY_IN_LEDGERS;

/// Reasons a call can fail.
#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    /// The contract has no root or token.
    NotInitialized = 1,
    /// The index was already claimed.
    AlreadyClaimed = 2,
    /// The proof does not lead to the stored root.
    InvalidProof = 3,
    /// The amount is not positive.
    InvalidAmount = 4,
}

/// Storage keys.
#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    /// Token being distributed.
    Token,
    /// Merkle root of eligible claims.
    Root,
    /// Bitmap word covering 128 claim indices.
    Claimed(u32),
}

/// Leaf hash for one claim.
pub fn leaf_hash(env: &Env, index: u32, address: &Address, amount: i128) -> BytesN<32> {
    env.crypto()
        .sha256(&(index, address.clone(), amount).to_xdr(env))
        .into()
}

/// Parent hash of two nodes.
pub fn node_hash(env: &Env, x: &BytesN<32>, y: &BytesN<32>) -> BytesN<32> {
    let (first, second) = if x <= y { (x, y) } else { (y, x) };
    let mut data = Bytes::from(first.clone());
    data.append(&Bytes::from(second.clone()));
    env.crypto().sha256(&data).into()
}

fn claimed_word(env: &Env, index: u32) -> u128 {
    env.storage()
        .persistent()
        .get(&DataKey::Claimed(index / 128))
        .unwrap_or(0)
}

/// The airdrop distributor contract.
#[contract]
pub struct MerkleDistributor;

#[contractimpl]
impl MerkleDistributor {
    /// Store the token and Merkle root. Fund the contract by transferring the
    /// airdrop total to it.
    pub fn __constructor(env: Env, token: Address, root: BytesN<32>) {
        env.storage().instance().set(&DataKey::Token, &token);
        env.storage().instance().set(&DataKey::Root, &root);
    }

    /// Whether `index` has been claimed.
    pub fn is_claimed(env: Env, index: u32) -> bool {
        claimed_word(&env, index) & (1u128 << (index % 128)) != 0
    }

    /// Pay `amount` to `address` if the proof is valid and unused. Anyone may
    /// submit it; the tokens only ever go to `address`.
    ///
    /// # Errors
    /// `InvalidAmount`, `AlreadyClaimed`, `InvalidProof` or `NotInitialized`.
    pub fn claim(
        env: Env,
        index: u32,
        address: Address,
        amount: i128,
        proof: Vec<BytesN<32>>,
    ) -> Result<(), Error> {
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        if Self::is_claimed(env.clone(), index) {
            return Err(Error::AlreadyClaimed);
        }
        let root: BytesN<32> = env
            .storage()
            .instance()
            .get(&DataKey::Root)
            .ok_or(Error::NotInitialized)?;
        let mut node = leaf_hash(&env, index, &address, amount);
        for sibling in proof.iter() {
            node = node_hash(&env, &node, &sibling);
        }
        if node != root {
            return Err(Error::InvalidProof);
        }
        let token: Address = env
            .storage()
            .instance()
            .get(&DataKey::Token)
            .ok_or(Error::NotInitialized)?;
        let key = DataKey::Claimed(index / 128);
        let word = claimed_word(&env, index) | (1u128 << (index % 128));
        env.storage().persistent().set(&key, &word);
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        env.storage()
            .instance()
            .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        token::Client::new(&env, &token).transfer(
            &env.current_contract_address(),
            &address,
            &amount,
        );
        env.events()
            .publish((symbol_short!("claimed"), index), (address, amount));
        Ok(())
    }
}
