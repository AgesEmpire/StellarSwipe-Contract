#![no_std]
//! Linear vesting for team-allocated LP tokens.
//!
//! Tokens are locked in this contract and released linearly by ledger progress.

use soroban_sdk::{contract, contracterror, contractimpl, contracttype, token, Address, Env};

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    NotInitialized = 1,
    AlreadyInitialized = 2,
    InvalidAmount = 3,
    InvalidDuration = 4,
    ScheduleExists = 5,
    ScheduleNotFound = 6,
    NothingToClaim = 7,
    Overflow = 8,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Admin,
    Token,
    Schedule(Address),
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VestingSchedule {
    pub beneficiary: Address,
    pub total: i128,
    pub claimed: i128,
    pub start_ledger: u32,
    pub duration_ledgers: u32,
}

fn vested_amount(schedule: &VestingSchedule, current_ledger: u32) -> Result<i128, Error> {
    if current_ledger <= schedule.start_ledger {
        return Ok(0);
    }
    let elapsed = current_ledger.saturating_sub(schedule.start_ledger);
    if elapsed >= schedule.duration_ledgers {
        return Ok(schedule.total);
    }
    schedule
        .total
        .checked_mul(i128::from(elapsed))
        .ok_or(Error::Overflow)?
        .checked_div(i128::from(schedule.duration_ledgers))
        .ok_or(Error::Overflow)
}

#[contract]
pub struct Vesting;

#[contractimpl]
impl Vesting {
    pub fn __constructor(env: Env, admin: Address, token: Address) {
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Token, &token);
    }

    /// Lock `amount` tokens for `beneficiary`, released linearly over `duration_ledgers`.
    pub fn create_vest(
        env: Env,
        beneficiary: Address,
        amount: i128,
        start_ledger: u32,
        duration_ledgers: u32,
    ) -> Result<(), Error> {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(Error::NotInitialized)?;
        admin.require_auth();
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        if duration_ledgers == 0 {
            return Err(Error::InvalidDuration);
        }
        let key = DataKey::Schedule(beneficiary.clone());
        if env.storage().persistent().has(&key) {
            return Err(Error::ScheduleExists);
        }

        let token: Address = env
            .storage()
            .instance()
            .get(&DataKey::Token)
            .ok_or(Error::NotInitialized)?;
        token::Client::new(&env, &token).transfer(&admin, &env.current_contract_address(), &amount);

        let schedule = VestingSchedule {
            beneficiary: beneficiary.clone(),
            total: amount,
            claimed: 0,
            start_ledger,
            duration_ledgers,
        };
        env.storage().persistent().set(&key, &schedule);
        Ok(())
    }

    /// Claim vested tokens for `beneficiary`. Releases only the linearly vested portion.
    pub fn claim_vested(env: Env, beneficiary: Address) -> Result<i128, Error> {
        beneficiary.require_auth();
        let key = DataKey::Schedule(beneficiary.clone());
        let mut schedule: VestingSchedule = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::ScheduleNotFound)?;

        let vested = vested_amount(&schedule, env.ledger().sequence())?;
        let claimable = vested
            .checked_sub(schedule.claimed)
            .ok_or(Error::Overflow)?;
        if claimable <= 0 {
            return Err(Error::NothingToClaim);
        }

        schedule.claimed = schedule
            .claimed
            .checked_add(claimable)
            .ok_or(Error::Overflow)?;
        env.storage().persistent().set(&key, &schedule);

        let token: Address = env
            .storage()
            .instance()
            .get(&DataKey::Token)
            .ok_or(Error::NotInitialized)?;
        token::Client::new(&env, &token).transfer(
            &env.current_contract_address(),
            &beneficiary,
            &claimable,
        );
        Ok(claimable)
    }

    pub fn get_vest(env: Env, beneficiary: Address) -> Result<VestingSchedule, Error> {
        env.storage()
            .persistent()
            .get(&DataKey::Schedule(beneficiary))
            .ok_or(Error::ScheduleNotFound)
    }
}
