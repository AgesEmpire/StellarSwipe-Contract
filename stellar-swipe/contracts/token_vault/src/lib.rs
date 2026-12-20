#![no_std]
//! Token vault: deposit, swap and withdraw SEP-41 tokens.
//!
//! - Issue #1524: an admin-managed allowlist of supported token contracts,
//!   kept in persistent storage. `deposit` and `swap` reject tokens that are
//!   not allowlisted; `withdraw` stays open so users can always exit.
//! - Issue #1525: a storage-based reentrancy lock guards `deposit`, `swap`
//!   and `withdraw`; a reentrant call fails with
//!   [`VaultError::ReentrancyGuard`].
//!
//! Swaps are priced with a constant-product curve against admin-funded
//! reserves, and settle against users' internal vault balances.

use soroban_sdk::{contract, contractclient, contracterror, contractimpl, contracttype, token, Address, Env, Vec};

/// Storage keys.
#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    /// Administrator address.
    Admin,
    /// Reentrancy lock flag.
    Locked,
    /// Whether a token is allowlisted.
    AllowedToken(Address),
    /// A user's vault balance, keyed by `(user, token)`.
    Balance(Address, Address),
    /// Swap reserve of a token.
    Reserve(Address),
    /// Sum of all users' vault balances of a token.
    TotalDeposits(Address),
    MaxPriceImpactBps,
    Oracle,
    MaxOracleDeviationBps,
    /// Swap fee charged on the input amount, in basis points (default: 0).
    SwapFeeBps,
    /// Share of the swap fee credited to a referrer, in basis points (default: 0).
    ReferralFeeBps,
    /// Fees owed to `referrer`, denominated in `token`.
    ReferralFees(Address, Address),
    /// Governance token accepted for staking (issue #1545).
    GovernanceToken,
    /// Staked governance-token balance of `user`.
    StakedBalance(Address),
    /// Ledger sequence of the user's most recent stake.
    LastStakeLedger(Address),
    /// Ledger sequence of the user's most recent unstake request.
    UnstakeRequestedLedger(Address),
    /// Amount queued for unstaking by `user`.
    PendingUnstake(Address),
    /// Mandatory cooldown, in ledgers, before staked tokens can be withdrawn.
    StakeCooldownLedgers,
    /// Next unique LP position NFT id (issue #1547).
    NextPositionId,
    /// NFT-style record of an LP deposit, keyed by position id.
    LpPosition(u64),
    /// Position ids owned by an address.
    PositionIds(Address),
    /// Emergency pause flag (issue #1665).
    Paused,
}

/// Reasons a vault call can fail.
#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum VaultError {
    /// `initialize` was already called.
    AlreadyInitialized = 1,
    /// The vault has no admin yet.
    NotInitialized = 2,
    /// An amount is zero or negative.
    InvalidAmount = 3,
    /// The token is not allowlisted.
    TokenNotAllowed = 4,
    /// The user's vault balance is too small.
    InsufficientBalance = 5,
    /// The reserves cannot fill the swap.
    InsufficientLiquidity = 6,
    /// The output is below `min_out`.
    SlippageExceeded = 7,
    /// Both sides of a swap are the same token.
    IdenticalTokens = 8,
    /// A guarded function was re-entered.
    ReentrancyGuard = 9,
    /// Arithmetic overflowed.
    Overflow = 10,
    /// The staking cooldown has not elapsed yet.
    CooldownActive = 15,
    /// No unstake request is pending.
    NoPendingUnstake = 16,
    /// No LP position exists with the given id.
    PositionNotFound = 17,
    PriceImpactTooHigh = 11,
    OracleDeviation = 12,
    InvalidConfig = 13,
    BatchTooLarge = 14,
    /// The vault is paused (issue #1665).
    ContractPaused = 18,
}

const BPS: i128 = 10_000;
/// Most swaps accepted by one `batch_swap` call.
pub const MAX_BATCH: u32 = 10;

/// External price feed used to sanity-check swap prices.
#[contractclient(name = "OracleClient")]
pub trait PriceOracle {
    /// Price of one unit of `token` in a quote asset common to all tokens.
    fn get_reference_price(env: Env, token: Address) -> i128;
}

/// NFT-style record minted for each LP deposit (issue #1547).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LpPosition {
    pub id: u64,
    pub owner: Address,
    pub tokens: Vec<Address>,
    pub amounts: Vec<i128>,
    /// Unix timestamp (seconds) at which the position was minted.
    pub created_at: u64,
}

/// One leg of a `batch_swap`.
#[contracttype]
#[derive(Clone)]
pub struct SwapParams {
    pub from_token: Address,
    pub to_token: Address,
    pub amount_in: i128,
    pub min_out: i128,
}

mod diag;
mod metadata;
mod permit;
pub mod staking;

#[contract]
pub struct TokenVault;

fn admin(env: &Env) -> Result<Address, VaultError> {
    env.storage()
        .instance()
        .get(&DataKey::Admin)
        .ok_or(VaultError::NotInitialized)
}

/// Whether the vault is currently paused (issue #1665).
fn is_paused(env: &Env) -> bool {
    env.storage()
        .persistent()
        .get(&DataKey::Paused)
        .unwrap_or(false)
}

/// Reject state-changing calls while the vault is paused (issue #1665).
fn require_not_paused(env: &Env) -> Result<(), VaultError> {
    if is_paused(env) {
        Err(VaultError::ContractPaused)
    } else {
        Ok(())
    }
}

fn require_allowed(env: &Env, token: &Address) -> Result<(), VaultError> {
    if TokenVault::is_token_allowed(env.clone(), token.clone()) {
        Ok(())
    } else {
        Err(VaultError::TokenNotAllowed)
    }
}

fn add_deposits(env: &Env, token: &Address, delta: i128) -> Result<(), VaultError> {
    let key = DataKey::TotalDeposits(token.clone());
    let total = get_i128(env, &key)
        .checked_add(delta)
        .ok_or(VaultError::Overflow)?;
    set_i128(env, &key, total);
    Ok(())
}

/// `None` when no oracle is set, the call fails, or the price is unusable, so
/// swaps fall back to the pool price.
fn reference_price(env: &Env, token: &Address) -> Option<i128> {
    let oracle: Address = env.storage().instance().get(&DataKey::Oracle)?;
    match OracleClient::new(env, &oracle).try_get_reference_price(token) {
        Ok(Ok(price)) if price > 0 => Some(price),
        _ => None,
    }
}

/// Rejects a swap paying out too little compared with the oracle price.
fn check_oracle(
    env: &Env,
    from_token: &Address,
    to_token: &Address,
    amount_in: i128,
    amount_out: i128,
) -> Result<(), VaultError> {
    let (Some(price_in), Some(price_out)) = (
        reference_price(env, from_token),
        reference_price(env, to_token),
    ) else {
        return Ok(());
    };
    let max: u32 = env
        .storage()
        .instance()
        .get(&DataKey::MaxOracleDeviationBps)
        .unwrap_or(10_000);
    let expected = amount_in
        .checked_mul(price_in)
        .ok_or(VaultError::Overflow)?
        / price_out;
    let floor = expected
        .checked_mul(BPS - i128::from(max))
        .ok_or(VaultError::Overflow)?
        / BPS;
    if amount_out < floor {
        return Err(VaultError::OracleDeviation);
    }
    Ok(())
}

/// Runs `f` while holding the reentrancy lock: the flag is set before `f`
/// and cleared after it, whatever `f` returns.
fn guarded<T>(env: &Env, f: impl FnOnce() -> Result<T, VaultError>) -> Result<T, VaultError> {
    let storage = env.storage().instance();
    if storage.get(&DataKey::Locked).unwrap_or(false) {
        return Err(VaultError::ReentrancyGuard);
    }
    storage.set(&DataKey::Locked, &true);
    let result = f();
    storage.remove(&DataKey::Locked);
    result
}

fn get_i128(env: &Env, key: &DataKey) -> i128 {
    env.storage().persistent().get(key).unwrap_or(0)
}

fn set_i128(env: &Env, key: &DataKey, value: i128) {
    env.storage().persistent().set(key, &value);
}

/// Constant-product swap of `user`'s vault balance. Callers handle auth and
/// the reentrancy lock.
fn do_swap(
    env: &Env,
    user: &Address,
    from_token: &Address,
    to_token: &Address,
    amount_in: i128,
    min_out: i128,
    referral: Option<&Address>,
) -> Result<i128, VaultError> {
    if amount_in <= 0 || min_out < 0 {
        return Err(VaultError::InvalidAmount);
    }
    if from_token == to_token {
        return Err(VaultError::IdenticalTokens);
    }
    require_allowed(env, from_token)?;
    require_allowed(env, to_token)?;

    // The swap fee is taken from the input amount; its configured share is
    // accrued to the referrer in storage, while the remainder stays in the
    // pool reserve as LP fee.
    let fee_bps = env
        .storage()
        .instance()
        .get::<_, u32>(&DataKey::SwapFeeBps)
        .unwrap_or(0);
    // Staking discounts are applied to the fee, never to the principal.
    let discount = staking::fee_discount_bps(get_i128(env, &DataKey::StakedBalance(user.clone())));
    let fee_bps = fee_bps * (10_000 - discount) / 10_000;
    let fee = amount_in
        .checked_mul(i128::from(fee_bps))
        .ok_or(VaultError::Overflow)?
        / BPS;
    let swap_amount = amount_in - fee;

    let from_key = DataKey::Balance(user.clone(), from_token.clone());
    let from_balance = get_i128(env, &from_key);
    if from_balance < amount_in {
        return Err(VaultError::InsufficientBalance);
    }

    let reserve_in_key = DataKey::Reserve(from_token.clone());
    let reserve_out_key = DataKey::Reserve(to_token.clone());
    let reserve_in = get_i128(env, &reserve_in_key);
    let reserve_out = get_i128(env, &reserve_out_key);
    if reserve_in <= 0 || reserve_out <= 0 {
        return Err(VaultError::InsufficientLiquidity);
    }

    let new_reserve_in = reserve_in
        .checked_add(swap_amount)
        .ok_or(VaultError::Overflow)?;
    let amount_out = reserve_out
        .checked_mul(swap_amount)
        .ok_or(VaultError::Overflow)?
        / new_reserve_in;
    if amount_out <= 0 {
        return Err(VaultError::InsufficientLiquidity);
    }
    if amount_out < min_out {
        return Err(VaultError::SlippageExceeded);
    }
    // Constant-product price impact is amount_in / (reserve_in + amount_in).
    if let Some(max) = env
        .storage()
        .instance()
        .get::<_, u32>(&DataKey::MaxPriceImpactBps)
    {
        let impact = swap_amount.checked_mul(BPS).ok_or(VaultError::Overflow)? / new_reserve_in;
        if impact > i128::from(max) {
            return Err(VaultError::PriceImpactTooHigh);
        }
    }
    check_oracle(env, from_token, to_token, swap_amount, amount_out)?;

    if let (Some(referrer), true) = (referral, fee > 0) {
        let referral_bps = env
            .storage()
            .instance()
            .get::<_, u32>(&DataKey::ReferralFeeBps)
            .unwrap_or(0);
        let share = fee
            .checked_mul(i128::from(referral_bps))
            .ok_or(VaultError::Overflow)?
            / BPS;
        let key = DataKey::ReferralFees(referrer.clone(), from_token.clone());
        set_i128(env, &key, get_i128(env, &key).checked_add(share).ok_or(VaultError::Overflow)?);
    }

    let to_key = DataKey::Balance(user.clone(), to_token.clone());
    let to_balance = get_i128(env, &to_key)
        .checked_add(amount_out)
        .ok_or(VaultError::Overflow)?;
    set_i128(env, &from_key, from_balance - amount_in);
    set_i128(env, &to_key, to_balance);
    set_i128(env, &reserve_in_key, new_reserve_in);
    set_i128(env, &reserve_out_key, reserve_out - amount_out);
    add_deposits(env, from_token, -amount_in)?;
    add_deposits(env, to_token, amount_out)?;
    Ok(amount_out)
}

/// Mint a unique NFT-style record for a deposit and index it by owner.
fn mint_position(env: &Env, owner: &Address, token: &Address, amount: i128) -> Result<u64, VaultError> {
    let id: u64 = env.storage().persistent().get(&DataKey::NextPositionId).unwrap_or(1);
    let mut tokens = Vec::new(env);
    tokens.push_back(token.clone());
    let mut amounts = Vec::new(env);
    amounts.push_back(amount);
    let position = LpPosition {
        id,
        owner: owner.clone(),
        tokens,
        amounts,
        created_at: env.ledger().timestamp(),
    };
    env.storage().persistent().set(&DataKey::LpPosition(id), &position);
    env.storage().persistent().set(&DataKey::NextPositionId, &(id.checked_add(1).ok_or(VaultError::Overflow)?));
    let index_key = DataKey::PositionIds(owner.clone());
    let mut ids: Vec<u64> = env.storage().persistent().get(&index_key).unwrap_or_else(|| Vec::new(env));
    ids.push_back(id);
    env.storage().persistent().set(&index_key, &ids);
    Ok(id)
}

fn read_position(env: &Env, id: u64) -> Result<LpPosition, VaultError> {
    env.storage()
        .persistent()
        .get(&DataKey::LpPosition(id))
        .ok_or(VaultError::PositionNotFound)
}

#[contractimpl]
impl TokenVault {
    /// Set the administrator. Can only be called once.
    ///
    /// # Errors
    /// [`VaultError::AlreadyInitialized`] on a second call.
    pub fn initialize(env: Env, admin: Address) -> Result<(), VaultError> {
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(VaultError::AlreadyInitialized);
        }
        admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &admin);
        metadata::init(&env);
        Ok(())
    }

    /// Admin: pause the vault (issue #1665). State-changing user entrypoints
    /// fail with [`VaultError::ContractPaused`] until `unpause` is called.
    pub fn pause(env: Env) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        env.storage().persistent().set(&DataKey::Paused, &true);
        Ok(())
    }

    /// Admin: resume the vault after a pause (issue #1665).
    pub fn unpause(env: Env) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        env.storage().persistent().set(&DataKey::Paused, &false);
        Ok(())
    }

    /// Whether the vault is paused (issue #1665).
    pub fn paused(env: Env) -> bool {
        is_paused(&env)
    }

    /// Admin: add `token` to the allowlist.
    pub fn add_allowed_token(env: Env, token: Address) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        env.storage()
            .persistent()
            .set(&DataKey::AllowedToken(token), &true);
        Ok(())
    }

    /// Admin: remove `token` from the allowlist.
    pub fn remove_allowed_token(env: Env, token: Address) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        env.storage()
            .persistent()
            .remove(&DataKey::AllowedToken(token));
        Ok(())
    }

    /// Whether `token` is allowlisted.
    pub fn is_token_allowed(env: Env, token: Address) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::AllowedToken(token))
            .unwrap_or(false)
    }

    /// Admin: seed swap liquidity for an allowlisted `token`.
    pub fn fund_reserve(env: Env, token: Address, amount: i128) -> Result<(), VaultError> {
        let admin = admin(&env)?;
        admin.require_auth();
        if amount <= 0 {
            return Err(VaultError::InvalidAmount);
        }
        require_allowed(&env, &token)?;
        token::Client::new(&env, &token).transfer(&admin, &env.current_contract_address(), &amount);
        let key = DataKey::Reserve(token.clone());
        let reserve = get_i128(&env, &key)
            .checked_add(amount)
            .ok_or(VaultError::Overflow)?;
        set_i128(&env, &key, reserve);
        diag::reserve(&env, &token, reserve);
        Ok(())
    }

    /// Move `amount` of `token` from `user` into their vault balance.
    ///
    /// # Errors
    /// [`VaultError::InvalidAmount`], [`VaultError::TokenNotAllowed`],
    /// [`VaultError::ReentrancyGuard`] or [`VaultError::Overflow`].
    ///
    /// # Example
    /// ```ignore
    /// vault.deposit(&user, &token, &1_000);
    /// ```
    pub fn deposit(
        env: Env,
        user: Address,
        token: Address,
        amount: i128,
    ) -> Result<(), VaultError> {
        user.require_auth();
        diag::auth(&env, &user);
        guarded(&env, || {
            if amount <= 0 {
                return Err(VaultError::InvalidAmount);
            }
            require_allowed(&env, &token)?;
            token::Client::new(&env, &token).transfer(
                &user,
                &env.current_contract_address(),
                &amount,
            );
            let key = DataKey::Balance(user.clone(), token.clone());
            let balance = get_i128(&env, &key)
                .checked_add(amount)
                .ok_or(VaultError::Overflow)?;
            set_i128(&env, &key, balance);
            add_deposits(&env, &token, amount)?;
            mint_position(&env, &user, &token, amount)?;
            Ok(())
        })
    }

    /// Full details of the LP position identified by `id`.
    pub fn get_position(env: Env, id: u64) -> Result<LpPosition, VaultError> {
        read_position(&env, id)
    }

    /// Position ids currently owned by `owner`.
    pub fn positions_of(env: Env, owner: Address) -> Vec<u64> {
        env.storage()
            .persistent()
            .get(&DataKey::PositionIds(owner))
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Transfer an LP position NFT to `new_owner`, moving its vault balances.
    pub fn transfer_position(
        env: Env,
        id: u64,
        new_owner: Address,
    ) -> Result<(), VaultError> {
        guarded(&env, || {
            let mut position = read_position(&env, id)?;
            position.owner.require_auth();
            let old_owner = position.owner.clone();
            if old_owner == new_owner {
                return Ok(());
            }
            for (token, amount) in position.tokens.iter().zip(position.amounts.iter()) {
                let from_key = DataKey::Balance(old_owner.clone(), token.clone());
                let from_balance = get_i128(&env, &from_key);
                if from_balance < amount {
                    return Err(VaultError::InsufficientBalance);
                }
                set_i128(&env, &from_key, from_balance - amount);
                let to_key = DataKey::Balance(new_owner.clone(), token.clone());
                set_i128(
                    &env,
                    &to_key,
                    get_i128(&env, &to_key)
                        .checked_add(amount)
                        .ok_or(VaultError::Overflow)?,
                );
            }
            let old_index_key = DataKey::PositionIds(old_owner);
            let mut old_ids: Vec<u64> = env
                .storage()
                .persistent()
                .get(&old_index_key)
                .unwrap_or_else(|| Vec::new(&env));
            if let Some(pos) = old_ids.iter().position(|v| v == id) {
                old_ids.remove(pos as u32);
                env.storage().persistent().set(&old_index_key, &old_ids);
            }
            let new_index_key = DataKey::PositionIds(new_owner.clone());
            let mut new_ids: Vec<u64> = env
                .storage()
                .persistent()
                .get(&new_index_key)
                .unwrap_or_else(|| Vec::new(&env));
            new_ids.push_back(id);
            env.storage().persistent().set(&new_index_key, &new_ids);
            position.owner = new_owner;
            env.storage()
                .persistent()
                .set(&DataKey::LpPosition(id), &position);
            Ok(())
        })
    }

    /// Swap `amount_in` of the caller's vault balance of `from_token` into
    /// `to_token`, returning the amount credited.
    pub fn swap(
        env: Env,
        user: Address,
        from_token: Address,
        to_token: Address,
        amount_in: i128,
        min_out: i128,
    ) -> Result<i128, VaultError> {
        user.require_auth();
        guarded(&env, || {
            do_swap(&env, &user, &from_token, &to_token, amount_in, min_out, None)
        })
    }

    /// Swap with an optional referral address (issue #1544). The referrer
    /// accrues its configured share of the swap fee in persistent storage and
    /// can withdraw it with `claim_referral_fees`.
    pub fn swap_with_referral(
        env: Env,
        user: Address,
        from_token: Address,
        to_token: Address,
        amount_in: i128,
        min_out: i128,
        referral: Option<Address>,
    ) -> Result<i128, VaultError> {
        user.require_auth();
        guarded(&env, || {
            do_swap(
                &env,
                &user,
                &from_token,
                &to_token,
                amount_in,
                min_out,
                referral.as_ref(),
            )
        })
    }

    /// Admin: set the total swap fee in basis points charged on swap inputs.
    pub fn set_swap_fee_bps(env: Env, bps: u32) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        if bps > 10_000 {
            return Err(VaultError::InvalidConfig);
        }
        env.storage().instance().set(&DataKey::SwapFeeBps, &bps);
        Ok(())
    }

    /// Admin: set the share of the swap fee (bps) credited to referrers.
    pub fn set_referral_fee_bps(env: Env, bps: u32) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        if bps > 10_000 {
            return Err(VaultError::InvalidConfig);
        }
        env.storage()
            .instance()
            .set(&DataKey::ReferralFeeBps, &bps);
        Ok(())
    }

    /// Accrued, unclaimed referral fees for `referrer` in `token`.
    pub fn referral_fees(env: Env, referrer: Address, token: Address) -> i128 {
        get_i128(&env, &DataKey::ReferralFees(referrer, token))
    }

    /// Pay all accrued fees in `token` to `referrer` and clear the balance.
    pub fn claim_referral_fees(
        env: Env,
        referrer: Address,
        token: Address,
    ) -> Result<i128, VaultError> {
        referrer.require_auth();
        guarded(&env, || {
            let key = DataKey::ReferralFees(referrer.clone(), token.clone());
            let amount = get_i128(&env, &key);
            if amount <= 0 {
                return Err(VaultError::InvalidAmount);
            }
            set_i128(&env, &key, 0);
            token::Client::new(&env, &token).transfer(
                &env.current_contract_address(),
                &referrer,
                &amount,
            );
            Ok(amount)
        })
    }

    // ── Governance-token staking (issue #1545) ──────────────────────────────

    /// Admin: configure the governance token used for staking.
    pub fn set_governance_token(env: Env, token: Address) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        env.storage().instance().set(&DataKey::GovernanceToken, &token);
        Ok(())
    }

    /// Admin: configure the unstaking cooldown in ledger sequences.
    pub fn set_stake_cooldown(env: Env, ledgers: u32) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        env.storage()
            .instance()
            .set(&DataKey::StakeCooldownLedgers, &ledgers);
        Ok(())
    }

    /// Stake governance tokens to unlock a swap fee discount tier.
    pub fn stake(env: Env, user: Address, amount: i128) -> Result<(), VaultError> {
        user.require_auth();
        if amount <= 0 {
            return Err(VaultError::InvalidAmount);
        }
        let token: Address = env
            .storage()
            .instance()
            .get(&DataKey::GovernanceToken)
            .ok_or(VaultError::NotInitialized)?;
        token::Client::new(&env, &token).transfer(&user, &env.current_contract_address(), &amount);
        let key = DataKey::StakedBalance(user.clone());
        let balance = get_i128(&env, &key)
            .checked_add(amount)
            .ok_or(VaultError::Overflow)?;
        set_i128(&env, &key, balance);
        env.storage().persistent().set(
            &DataKey::LastStakeLedger(user),
            &env.ledger().sequence(),
        );
        Ok(())
    }

    /// Queue `amount` of staked governance tokens for withdrawal.
    pub fn request_unstake(env: Env, user: Address, amount: i128) -> Result<(), VaultError> {
        user.require_auth();
        if amount <= 0 {
            return Err(VaultError::InvalidAmount);
        }
        let key = DataKey::StakedBalance(user.clone());
        let staked = get_i128(&env, &key);
        if staked < amount {
            return Err(VaultError::InsufficientBalance);
        }
        env.storage()
            .persistent()
            .set(&DataKey::PendingUnstake(user.clone()), &amount);
        env.storage().persistent().set(
            &DataKey::UnstakeRequestedLedger(user),
            &env.ledger().sequence(),
        );
        Ok(())
    }

    /// Complete a pending unstake once the configured cooldown has elapsed.
    pub fn unstake(env: Env, user: Address) -> Result<i128, VaultError> {
        user.require_auth();
        let pending_key = DataKey::PendingUnstake(user.clone());
        let amount: i128 = env
            .storage()
            .persistent()
            .get(&pending_key)
            .ok_or(VaultError::NoPendingUnstake)?;
        let requested: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::UnstakeRequestedLedger(user.clone()))
            .ok_or(VaultError::NoPendingUnstake)?;
        let cooldown: u32 = env
            .storage()
            .instance()
            .get(&DataKey::StakeCooldownLedgers)
            .unwrap_or(0);
        let now = env.ledger().sequence();
        if now < requested.saturating_add(cooldown) {
            return Err(VaultError::CooldownActive);
        }
        let token: Address = env
            .storage()
            .instance()
            .get(&DataKey::GovernanceToken)
            .ok_or(VaultError::NotInitialized)?;
        let balance_key = DataKey::StakedBalance(user.clone());
        set_i128(&env, &balance_key, get_i128(&env, &balance_key) - amount);
        env.storage().persistent().remove(&pending_key);
        env.storage()
            .persistent()
            .remove(&DataKey::UnstakeRequestedLedger(user.clone()));
        token::Client::new(&env, &token).transfer(
            &env.current_contract_address(),
            &user,
            &amount,
        );
        Ok(amount)
    }

    /// Staked governance-token balance of `user`.
    pub fn staked_balance(env: Env, user: Address) -> i128 {
        get_i128(&env, &DataKey::StakedBalance(user))
    }

    /// Fee discount in basis points currently earned by `user`.
    pub fn fee_discount_bps(env: Env, user: Address) -> u32 {
        staking::fee_discount_bps(get_i128(&env, &DataKey::StakedBalance(user)))
    }

    /// Withdraw `amount` of `token` from the caller's vault balance. Not
    /// gated by the allowlist, so delisted tokens can still be withdrawn.
    pub fn withdraw(
        env: Env,
        user: Address,
        token: Address,
        amount: i128,
    ) -> Result<(), VaultError> {
        user.require_auth();
        diag::auth(&env, &user);
        guarded(&env, || {
            if amount <= 0 {
                return Err(VaultError::InvalidAmount);
            }
            let key = DataKey::Balance(user.clone(), token.clone());
            let balance = get_i128(&env, &key);
            if balance < amount {
                return Err(VaultError::InsufficientBalance);
            }
            set_i128(&env, &key, balance - amount);
            add_deposits(&env, &token, -amount)?;
            token::Client::new(&env, &token).transfer(
                &env.current_contract_address(),
                &user,
                &amount,
            );
            Ok(())
        })
    }

    /// Admin: cap the price impact of a single swap, in basis points.
    pub fn set_max_price_impact(env: Env, max_bps: u32) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        if max_bps == 0 || max_bps > 10_000 {
            return Err(VaultError::InvalidConfig);
        }
        env.storage()
            .instance()
            .set(&DataKey::MaxPriceImpactBps, &max_bps);
        Ok(())
    }

    /// Admin: set the reference oracle and the allowed shortfall against it.
    pub fn set_oracle(env: Env, oracle: Address, max_deviation_bps: u32) -> Result<(), VaultError> {
        admin(&env)?.require_auth();
        if max_deviation_bps > 10_000 {
            return Err(VaultError::InvalidConfig);
        }
        env.storage().instance().set(&DataKey::Oracle, &oracle);
        env.storage()
            .instance()
            .set(&DataKey::MaxOracleDeviationBps, &max_deviation_bps);
        Ok(())
    }

    /// Run several swaps atomically: any failure reverts all of them.
    pub fn batch_swap(
        env: Env,
        user: Address,
        swaps: Vec<SwapParams>,
    ) -> Result<Vec<i128>, VaultError> {
        user.require_auth();
        if swaps.len() > MAX_BATCH {
            return Err(VaultError::BatchTooLarge);
        }
        guarded(&env, || {
            let mut outputs = Vec::new(&env);
            for s in swaps.iter() {
                outputs.push_back(do_swap(
                    &env,
                    &user,
                    &s.from_token,
                    &s.to_token,
                    s.amount_in,
                    s.min_out,
                    None,
                )?);
            }
            Ok(outputs)
        })
    }

    /// Set the stored reserve to the tokens held beyond users' balances, which
    /// absorbs direct transfers. Swaps only ever read the stored reserve.
    pub fn sync(env: Env, token: Address) -> Result<i128, VaultError> {
        require_allowed(&env, &token)?;
        guarded(&env, || {
            let held = token::Client::new(&env, &token).balance(&env.current_contract_address());
            let reserve = held
                .checked_sub(get_i128(&env, &DataKey::TotalDeposits(token.clone())))
                .ok_or(VaultError::Overflow)?;
            set_i128(&env, &DataKey::Reserve(token.clone()), reserve);
            Ok(reserve)
        })
    }

    pub fn balance(env: Env, user: Address, token: Address) -> i128 {
        get_i128(&env, &DataKey::Balance(user, token))
    }

    /// Swap reserve held for `token`.
    pub fn reserve(env: Env, token: Address) -> i128 {
        get_i128(&env, &DataKey::Reserve(token))
    }

    /// Whether the reentrancy lock is held.
    pub fn is_locked(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::Locked)
            .unwrap_or(false)
    }
}
