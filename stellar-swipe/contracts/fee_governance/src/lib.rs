#![no_std]
//! Fee-change proposals voted on by liquidity-provider share balances.

use soroban_sdk::{
    contract, contractclient, contracterror, contractimpl, contracttype, symbol_short, Address,
    Env,
};

#[contractclient(name = "ShareClient")]
pub trait ShareToken {
    fn balance(env: Env, id: Address) -> i128;
    fn total_supply(env: Env) -> i128;
}

/// The pool being governed; it must accept this contract as its fee admin.
#[contractclient(name = "FeeTargetClient")]
pub trait FeeTarget {
    fn set_fee_bps(env: Env, fee_bps: u32);
}

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    InvalidConfig = 1,
    NoShares = 2,
    NotFound = 3,
    VotingClosed = 4,
    AlreadyVoted = 5,
    VotingOpen = 6,
    QuorumNotMet = 7,
    Rejected = 8,
    AlreadyExecuted = 9,
}

#[contracttype]
#[derive(Clone)]
pub struct Config {
    pub shares: Address,
    pub target: Address,
    pub voting_seconds: u64,
    pub quorum_bps: u32,
}

#[contracttype]
#[derive(Clone)]
pub struct Proposal {
    pub new_fee_bps: u32,
    pub expiry: u64,
    pub yes: i128,
    pub no: i128,
    pub executed: bool,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Config,
    NextId,
    Proposal(u32),
    Voted(u32, Address),
}

fn config(env: &Env) -> Result<Config, Error> {
    env.storage()
        .instance()
        .get(&DataKey::Config)
        .ok_or(Error::InvalidConfig)
}

fn proposal(env: &Env, id: u32) -> Result<Proposal, Error> {
    env.storage()
        .persistent()
        .get(&DataKey::Proposal(id))
        .ok_or(Error::NotFound)
}

#[contract]
pub struct FeeGovernance;

#[contractimpl]
impl FeeGovernance {
    pub fn __constructor(
        env: Env,
        shares: Address,
        target: Address,
        voting_seconds: u64,
        quorum_bps: u32,
    ) -> Result<(), Error> {
        if voting_seconds == 0 || quorum_bps == 0 || quorum_bps > 10_000 {
            return Err(Error::InvalidConfig);
        }
        env.storage().instance().set(
            &DataKey::Config,
            &Config {
                shares,
                target,
                voting_seconds,
                quorum_bps,
            },
        );
        Ok(())
    }

    /// Open a proposal. Only share holders may propose.
    pub fn propose_fee_change(env: Env, proposer: Address, new_fee_bps: u32) -> Result<u32, Error> {
        proposer.require_auth();
        let config = config(&env)?;
        if new_fee_bps > 1_000 {
            return Err(Error::InvalidConfig);
        }
        if ShareClient::new(&env, &config.shares).balance(&proposer) <= 0 {
            return Err(Error::NoShares);
        }
        let id: u32 = env.storage().instance().get(&DataKey::NextId).unwrap_or(0);
        env.storage().instance().set(&DataKey::NextId, &(id + 1));
        env.storage().persistent().set(
            &DataKey::Proposal(id),
            &Proposal {
                new_fee_bps,
                expiry: env.ledger().timestamp() + config.voting_seconds,
                yes: 0,
                no: 0,
                executed: false,
            },
        );
        Ok(id)
    }

    pub fn vote(env: Env, voter: Address, proposal_id: u32, support: bool) -> Result<(), Error> {
        voter.require_auth();
        let config = config(&env)?;
        let mut p = proposal(&env, proposal_id)?;
        if env.ledger().timestamp() >= p.expiry {
            return Err(Error::VotingClosed);
        }
        let voted = DataKey::Voted(proposal_id, voter.clone());
        if env.storage().persistent().has(&voted) {
            return Err(Error::AlreadyVoted);
        }
        let weight = ShareClient::new(&env, &config.shares).balance(&voter);
        if weight <= 0 {
            return Err(Error::NoShares);
        }
        if support {
            p.yes = p.yes.saturating_add(weight);
        } else {
            p.no = p.no.saturating_add(weight);
        }
        env.storage().persistent().set(&voted, &true);
        env.storage()
            .persistent()
            .set(&DataKey::Proposal(proposal_id), &p);
        Ok(())
    }

    /// Apply a passed proposal once voting has closed.
    pub fn execute_proposal(env: Env, proposal_id: u32) -> Result<(), Error> {
        let config = config(&env)?;
        let mut p = proposal(&env, proposal_id)?;
        if env.ledger().timestamp() < p.expiry {
            return Err(Error::VotingOpen);
        }
        if p.executed {
            return Err(Error::AlreadyExecuted);
        }
        let supply = ShareClient::new(&env, &config.shares).total_supply();
        let quorum = supply.saturating_mul(i128::from(config.quorum_bps)) / 10_000;
        if p.yes.saturating_add(p.no) < quorum {
            return Err(Error::QuorumNotMet);
        }
        if p.yes <= p.no {
            return Err(Error::Rejected);
        }
        p.executed = true;
        env.storage()
            .persistent()
            .set(&DataKey::Proposal(proposal_id), &p);
        FeeTargetClient::new(&env, &config.target).set_fee_bps(&p.new_fee_bps);
        env.events()
            .publish((symbol_short!("fee_set"),), p.new_fee_bps);
        Ok(())
    }
}
