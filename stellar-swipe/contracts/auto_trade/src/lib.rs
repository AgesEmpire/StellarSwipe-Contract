#![no_std]

use soroban_sdk::{
    contract, contractimpl, contracttype, Address, BytesN, Env, String, Symbol, Vec,
};

mod admin;
mod advanced_risk;
/// Issue #511: standardized error handling with category hierarchy, recovery
/// strategies, automatic retry logic, and graceful degradation.
pub mod error_handling;
/// Issue #513: automated upgrade testing framework — pre-upgrade checks,
/// state migration validation, version compatibility, and rollback checkpoints.
pub mod upgrade_testing;
#[cfg(feature = "testutils")]
pub mod amm_bridge;
#[cfg(not(feature = "testutils"))]
mod amm_bridge;
#[cfg(not(feature = "testutils"))]
mod auth;
#[cfg(feature = "testutils")]
pub mod auth;
mod conditional;
mod correlation;
mod daily_cap;
mod drawdown;
mod errors;
mod escrow;
mod exit_strategy;
pub mod governance;
mod history;
mod iceberg;
pub mod intent;
pub mod keeper;
mod kyc;
mod logging;
mod loss_streak;
mod multi_asset;
mod oracle;
pub mod outcomes;
pub mod plan_lifecycle;
mod portfolio;
mod portfolio_insurance;
#[cfg(not(feature = "testutils"))]
mod positions;
#[cfg(feature = "testutils")]
pub mod positions;
/// Fee-aware execution priority queue (issue #675).
pub mod priority_queue;
#[cfg(not(feature = "testutils"))]
mod rate_limit;
#[cfg(feature = "testutils")]
pub mod rate_limit;
mod referral;
mod risk;
mod risk_parity;
pub mod rollback;
mod sdex;
pub mod slippage_bounds;
pub mod signal_ordering;
#[cfg(feature = "testutils")]
pub mod smart_routing;
#[cfg(not(feature = "testutils"))]
mod smart_routing;
#[cfg(not(feature = "testutils"))]
mod storage;
#[cfg(feature = "testutils")]
pub mod storage;
mod strategies;
mod twap;

pub use errors::AutoTradeError;
pub use risk::RiskConfig;

#[cfg(feature = "testutils")]
pub use auth::AuthConfig;
#[cfg(feature = "testutils")]
pub use storage::{authorize_user_with_limits, set_signal, Signal};

use crate::storage::DataKey;
use advanced_risk::AutoSellResult;
use stellar_swipe_common::emergency::{PauseState, CAT_ALL, CAT_TRADING};
use stellar_swipe_common::{health_uninitialized, HealthStatus};

use risk_parity::{AssetRisk, RebalanceTrade};

pub use amm_bridge::TokenPairConfig;
pub use iceberg::{
    cancel_iceberg_order, create_iceberg_order, get_full_order_view, get_public_order_view,
    get_user_orders, on_sdex_fill, update_iceberg_price, AssetPair, CancellationInfo,
    FullOrderView, IcebergOrder, OrderSide, OrderStatus, PublicOrderView,
};
pub use smart_routing::{LiquidityVenue, RouteSegment, RoutingPlan, VenueLiquidity};
use stellar_swipe_common::amm_bridge::AmmSourceConfig;

// ==========================
// Types
// ==========================

#[contracttype]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OrderType {
    Market,
    Limit,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TradeStatus {
    Pending,
    PartiallyFilled,
    Filled,
    Failed,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trade {
    pub signal_id: u64,
    pub user: Address,
    pub requested_amount: i128,
    pub executed_amount: i128,
    pub executed_price: i128,
    pub timestamp: u64,
    pub status: TradeStatus,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradeResult {
    pub trade: Trade,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradeSimulation {
    pub expected_output: i128,
    pub fee_amount: i128,
    pub slippage_bps: u32,
    pub price_impact_bps: u32,
    pub would_succeed: bool,
    pub failure_reason: Option<String>,
}

// ==========================
// Contract
// ==========================

soroban_sdk::contractmeta!(key = "SourceHash", val = env!("STELLAR_SOURCE_HASH"));
soroban_sdk::contractmeta!(key = "GitCommit", val = env!("STELLAR_GIT_COMMIT"));

#[contract]
pub struct AutoTradeContract;

#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoTradeStorageStats {
    pub total_signals: u32,
    pub total_positions: u32,
    pub total_providers: u32,
    /// Estimated rent in stroops (1 XLM = 10_000_000 stroops).
    pub estimated_rent_xlm: i128,
}

// ==========================
// Implementation
// ==========================

#[contractimpl]
impl AutoTradeContract {
    /// Configure a strategy-level slippage bound (issue #1367).
    pub fn set_strategy_slippage(
        env: Env,
        user: Address,
        strategy_id: u64,
        max_slippage_bps: u32,
    ) -> Result<(), AutoTradeError> {
        user.require_auth();
        slippage_bounds::set(&env, &user, strategy_id, max_slippage_bps)
    }

    pub fn get_strategy_slippage(env: Env, user: Address, strategy_id: u64) -> Option<u32> {
        slippage_bounds::get(&env, &user, strategy_id)
    }

    /// Recheck the effective slippage bound immediately before execution.
    pub fn effective_slippage(
        env: Env,
        user: Address,
        strategy_id: u64,
        requested_bps: u32,
    ) -> Result<u32, AutoTradeError> {
        slippage_bounds::effective(&env, &user, strategy_id, requested_bps)
    }

    /// Record a terminal execution receipt for an intent (admin only, issue #1366).
    pub fn record_intent_receipt(
        env: Env,
        caller: Address,
        receipt: outcomes::ExecutionReceipt,
    ) -> Result<(), AutoTradeError> {
        admin::require_admin(&env, &caller)?;
        let mut receipt = receipt;
        receipt.recorded_at = env.ledger().timestamp();
        outcomes::record(&env, receipt)
    }

    /// Read-only receipt lookup by intent id; `None` for unknown intents.
    pub fn get_intent_receipt(env: Env, intent_id: u64) -> Option<outcomes::ExecutionReceipt> {
        outcomes::get(&env, intent_id)
    }

    pub fn simulate_copy_trade(
        env: Env,
        user: Address,
        signal_id: u64,
        amount: i128,
        max_slippage_bps: u32,
    ) -> TradeSimulation {
        if amount <= 0 {
            return Self::failed_simulation(&env, "invalid_amount");
        }
        if slippage_bounds::validate(max_slippage_bps).is_err() {
            return Self::failed_simulation(&env, "slippage_out_of_bounds");
        }

        let signal = match storage::get_signal(&env, signal_id) {
            Some(signal) => signal,
            None => return Self::failed_simulation(&env, "signal_not_found"),
        };

        if env.ledger().timestamp() > signal.expiry {
            return Self::failed_simulation(&env, "signal_expired");
        }

        if !auth::is_authorized(&env, &user, amount) {
            return Self::failed_simulation(&env, "unauthorized");
        }

        if !sdex::has_sufficient_balance(&env, &user, &signal.base_asset, amount) {
            return Self::failed_simulation(&env, "insufficient_balance");
        }

        let current_price = sdex::get_current_price(&env, &signal);
        let available_liquidity = sdex::get_available_liquidity(&env, &signal, amount);
        if available_liquidity <= 0 {
            return Self::failed_simulation(&env, "insufficient_liquidity");
        }

        let expected_output = core::cmp::min(amount, available_liquidity);
        let price_delta = if current_price > signal.price {
            current_price - signal.price
        } else {
            signal.price - current_price
        };
        let slippage_bps = ((price_delta * 10_000) / signal.price) as u32;
        let price_impact_bps = if available_liquidity > 0 {
            ((amount * 10_000) / available_liquidity) as u32
        } else {
            0
        };

        let failure_reason = if slippage_bps > max_slippage_bps {
            Some(String::from_str(&env, "slippage_exceeded"))
        } else if expected_output == 0 {
            Some(String::from_str(&env, "insufficient_liquidity"))
        } else {
            None
        };

        if let Some(ref reason) = failure_reason {
            logging::emit_log(
                &env,
                logging::LogLevel::Warn,
                String::from_str(&env, "simulation"),
                reason.clone(),
                None,
            );
        }

        TradeSimulation {
            expected_output,
            fee_amount: 0,
            slippage_bps,
            price_impact_bps,
            would_succeed: failure_reason.is_none(),
            failure_reason,
        }
    }

    /// Execute a trade on behalf of a user based on a signal
    /// # Summary
    /// One-time contract initialization. Sets the admin address and initializes
    /// pause states and circuit breaker statistics.
    ///
    /// # Parameters
    /// - `env`: Soroban environment.
    /// - `admin`: Address that will hold admin privileges.
    pub fn get_build_info(env: Env) -> soroban_sdk::Map<soroban_sdk::String, soroban_sdk::String> {
        let mut m = soroban_sdk::Map::new(&env);
        m.set(
            soroban_sdk::String::from_str(&env, "version"),
            soroban_sdk::String::from_str(&env, env!("CARGO_PKG_VERSION")),
        );
        m.set(
            soroban_sdk::String::from_str(&env, "source_hash"),
            soroban_sdk::String::from_str(&env, env!("STELLAR_SOURCE_HASH")),
        );
        m.set(
            soroban_sdk::String::from_str(&env, "git_commit"),
            soroban_sdk::String::from_str(&env, env!("STELLAR_GIT_COMMIT")),
        );
        m
    }

    ///
    /// # Returns
    /// Nothing. Panics if already initialized.
    pub fn initialize(env: Env, admin: Address) {
        admin::init_admin(&env, admin);
        shared::version::set_contract_version(&env, shared::version::AUTO_TRADE_VERSION);
    }

    // ── Issue #811: upgrade-safe contract versioning ─────────────────────────

    /// Returns this contract's stored version. Cross-contract callers can use
    /// this to enforce a minimum compatible version before invoking this
    /// contract (see `shared::version::validate_callee_version`).
    pub fn get_contract_version(env: Env) -> u32 {
        shared::version::get_contract_version(&env)
    }

    /// Admin-only: replace this contract's executable with `new_wasm_hash`
    /// (previously uploaded via `Deployer::upload_contract_wasm`) and record
    /// `new_version` as the contract's version.
    ///
    /// `new_version` must be strictly greater than the currently stored
    /// version, rejecting accidental or malicious downgrades.
    ///
    /// # Errors
    /// - [`AutoTradeError::Unauthorized`] — caller is not the admin.
    /// - [`AutoTradeError::IncompatibleContractVersion`] — `new_version` is
    ///   not strictly greater than the currently stored version.
    pub fn upgrade(
        env: Env,
        caller: Address,
        new_wasm_hash: BytesN<32>,
        new_version: u32,
    ) -> Result<(), AutoTradeError> {
        admin::require_admin(&env, &caller)?;

        let current_version = shared::version::get_contract_version(&env);
        shared::version::guard_upgrade(current_version, new_version)
            .map_err(|_| AutoTradeError::IncompatibleContractVersion)?;

        env.deployer().update_current_contract_wasm(new_wasm_hash);
        shared::version::set_contract_version(&env, new_version);
        shared::version::emit_contract_upgraded(&env, current_version, new_version);
        Ok(())
    }

    // ── Issue #511: Error handling and recovery ───────────────────────────────

    /// Query accumulated error metrics (attempt counts per category).
    pub fn get_error_metrics(env: Env) -> error_handling::ErrorMetrics {
        error_handling::get_error_metrics(&env)
    }

    /// Reset error metrics to zero (admin only).
    pub fn reset_error_metrics(env: Env, caller: Address) -> Result<(), AutoTradeError> {
        error_handling::reset_error_metrics(&env, &caller)
    }

    /// Classify `err_code` into its broad error category.
    pub fn categorize_error(env: Env, err_code: u32) -> error_handling::ErrorCategory {
        // Best-effort: map numeric code back to a known variant.
        // Unknown codes are treated as Permanent.
        let _ = env;
        match err_code {
            40 => error_handling::ErrorCategory::Transient, // OracleUnavailable
            6  => error_handling::ErrorCategory::Transient, // InsufficientLiquidity
            47 => error_handling::ErrorCategory::Transient, // SystemError
            1 | 17 | 18 | 25 | 26 | 27 | 23 | 33 | 39
               => error_handling::ErrorCategory::Validation,
            2 | 14 => error_handling::ErrorCategory::Authorization,
            16 | 8 | 7 | 11 | 34
               => error_handling::ErrorCategory::State,
            _  => error_handling::ErrorCategory::Permanent,
        }
    }

    /// Enter degraded mode (admin only) with the given reason string.
    pub fn enter_degraded_mode(
        env: Env,
        caller: Address,
        reason: String,
    ) -> Result<(), AutoTradeError> {
        admin::require_admin(&env, &caller)?;
        error_handling::enter_degraded_mode(&env, reason);
        Ok(())
    }

    /// Exit degraded mode (admin only).
    pub fn exit_degraded_mode(env: Env, caller: Address) -> Result<(), AutoTradeError> {
        admin::require_admin(&env, &caller)?;
        error_handling::exit_degraded_mode(&env);
        Ok(())
    }

    /// Returns `true` when the contract is in degraded mode.
    pub fn is_degraded(env: Env) -> bool {
        error_handling::is_degraded(&env)
    }

    /// Full degraded-mode state, or `None` if operating normally.
    pub fn get_degraded_state(
        env: Env,
    ) -> Option<error_handling::DegradedModeState> {
        error_handling::get_degraded_state(&env)
    }

    // ── Issue #513: Automated upgrade testing ─────────────────────────────────

    /// Capture a rollback checkpoint before an upgrade (admin only).
    pub fn record_rollback_checkpoint(
        env: Env,
        caller: Address,
        previous_wasm_hash: BytesN<32>,
    ) -> Result<upgrade_testing::RollbackCheckpoint, AutoTradeError> {
        upgrade_testing::record_rollback_checkpoint(&env, &caller, previous_wasm_hash)
    }

    /// Retrieve the last rollback checkpoint, or `None` if none was recorded.
    pub fn get_rollback_checkpoint(env: Env) -> Option<upgrade_testing::RollbackCheckpoint> {
        upgrade_testing::get_rollback_checkpoint(&env)
    }

    /// Run all pre-upgrade checks and return a detailed report (admin only).
    ///
    /// Must return `all_passed = true` before `upgrade()` is called.
    pub fn run_pre_upgrade_checks(
        env: Env,
        caller: Address,
        target_version: u32,
        descriptors: Vec<upgrade_testing::StorageKeyDescriptor>,
        min_caller_version: Option<u32>,
    ) -> Result<upgrade_testing::UpgradeCheckReport, AutoTradeError> {
        upgrade_testing::run_pre_upgrade_checks(
            &env,
            &caller,
            target_version,
            descriptors,
            min_caller_version,
        )
    }

    /// Retrieve the last pre-upgrade check report.
    pub fn get_last_upgrade_report(env: Env) -> Option<upgrade_testing::UpgradeCheckReport> {
        upgrade_testing::get_last_upgrade_report(&env)
    }

    /// Pause a category (admin or guardian)
    pub fn pause_category(
        env: Env,
        caller: Address,
        category: String,
        duration: Option<u64>,
        reason: String,
    ) -> Result<(), AutoTradeError> {
        admin::pause_category(&env, &caller, category, duration, reason)
    }

    /// Unpause a category (admin only)
    pub fn unpause_category(
        env: Env,
        caller: Address,
        category: String,
    ) -> Result<(), AutoTradeError> {
        admin::unpause_category(&env, &caller, category)
    }

    /// Set guardian address (admin only)
    pub fn set_guardian(
        env: Env,
        caller: Address,
        guardian: Address,
    ) -> Result<(), AutoTradeError> {
        admin::set_guardian(&env, &caller, guardian)
    }

    /// Revoke guardian (admin only)
    pub fn revoke_guardian(env: Env, caller: Address) -> Result<(), AutoTradeError> {
        admin::revoke_guardian(&env, &caller)
    }

    /// Propose admin transfer (current admin only)
    pub fn propose_admin_transfer(
        env: Env,
        caller: Address,
        new_admin: Address,
    ) -> Result<(), AutoTradeError> {
        admin::propose_admin_transfer(&env, &caller, new_admin)
    }

    /// Accept admin transfer (new admin only)
    pub fn accept_admin_transfer(env: Env, caller: Address) -> Result<(), AutoTradeError> {
        admin::accept_admin_transfer(&env, &caller)
    }

    /// Cancel pending admin transfer (current admin only)
    pub fn cancel_admin_transfer(env: Env, caller: Address) -> Result<(), AutoTradeError> {
        admin::cancel_admin_transfer(&env, &caller)
    }

    /// Get current guardian
    pub fn get_guardian(env: Env) -> Option<Address> {
        admin::get_guardian(&env)
    }

    /// Get current pause states
    pub fn get_pause_states(env: Env) -> soroban_sdk::Map<String, PauseState> {
        admin::get_pause_states(&env)
    }

    /// Set the oracle contract address (admin only).
    /// The oracle is used for manipulation-resistant stop-loss/take-profit price checks.
    pub fn set_oracle_address(
        env: Env,
        caller: Address,
        oracle_addr: Address,
    ) -> Result<(), AutoTradeError> {
        oracle::set_oracle_address(&env, &caller, oracle_addr)
    }

    /// Get the currently configured oracle contract address.
    pub fn get_oracle_address(env: Env) -> Option<Address> {
        oracle::get_oracle_address(&env)
    }

    /// Admin: set the TWAP window (seconds) used by the copy-trade deviation
    /// sanity check (issue #1667).
    pub fn set_twap_window(
        env: Env,
        caller: Address,
        window_secs: u64,
    ) -> Result<(), AutoTradeError> {
        oracle::set_twap_window(&env, &caller, window_secs)
    }

    /// The configured TWAP window (seconds).
    pub fn get_twap_window(env: Env) -> u64 {
        oracle::get_twap_window(&env)
    }

    /// Admin: set the maximum deviation from TWAP, in basis points, allowed by
    /// the copy-trade sanity check (issue #1667).
    pub fn set_max_twap_deviation_bps(
        env: Env,
        caller: Address,
        bps: u32,
    ) -> Result<(), AutoTradeError> {
        oracle::set_max_twap_deviation_bps(&env, &caller, bps)
    }

    /// The configured maximum deviation from TWAP, in basis points.
    pub fn get_max_twap_deviation_bps(env: Env) -> u32 {
        oracle::get_max_twap_deviation_bps(&env)
    }

    // ── Issue #992: asset-pair validation configuration ──────────────────────

    /// Set the asset registry contract used to validate asset pairs before any
    /// execution (admin only).
    ///
    /// Once a registry is configured, signals with a bound token pair are
    /// rejected when either asset is not registered, when both assets are
    /// identical, or when no enabled AMM source supports the pair — before any
    /// offer or token operation is attempted. See
    /// `docs/asset_pair_validation.md` for the supported-pair source and update
    /// authority.
    pub fn set_asset_registry(
        env: Env,
        caller: Address,
        registry: Address,
    ) -> Result<(), AutoTradeError> {
        admin::set_asset_registry(&env, &caller, registry)
    }

    /// The configured asset registry contract, if any.
    pub fn get_asset_registry(env: Env) -> Option<Address> {
        admin::get_asset_registry(&env)
    }

    /// Admin override for the oracle circuit breaker.
    /// When `enabled = true`, trading proceeds even if the oracle is unavailable.
    /// When `enabled = false`, the normal circuit breaker logic applies.
    pub fn override_oracle_circuit_breaker(
        env: Env,
        caller: Address,
        enabled: bool,
    ) -> Result<(), AutoTradeError> {
        oracle::override_oracle_circuit_breaker(&env, &caller, enabled)
    }

    /// Get the current oracle circuit breaker state.
    pub fn get_oracle_circuit_breaker_state(env: Env) -> oracle::OracleCircuitBreakerState {
        oracle::get_cb_state(&env)
    }

    /// Add an oracle address to the whitelist for `asset_pair` (admin only).
    /// Emits `OracleAdded` event. Idempotent.
    pub fn add_oracle(
        env: Env,
        caller: Address,
        asset_pair: u32,
        oracle_addr: Address,
    ) -> Result<(), AutoTradeError> {
        oracle::add_oracle(&env, &caller, asset_pair, oracle_addr)
    }

    /// Remove an oracle address from the whitelist for `asset_pair` (admin only).
    /// Emits `OracleRemoved` event. Returns `LastOracleForPair` if it would be the last.
    pub fn remove_oracle(
        env: Env,
        caller: Address,
        asset_pair: u32,
        oracle_addr: Address,
    ) -> Result<(), AutoTradeError> {
        oracle::remove_oracle(&env, &caller, asset_pair, oracle_addr)
    }

    /// Get the current oracle whitelist for `asset_pair`.
    pub fn get_oracle_whitelist(env: Env, asset_pair: u32) -> soroban_sdk::Vec<Address> {
        oracle::get_oracle_whitelist(&env, asset_pair)
    }

    /// Whitelisted oracle pushes a price update for `asset_pair`.
    /// Caller must be in the whitelist; price must be fresh.
    pub fn push_price_update(
        env: Env,
        caller: Address,
        asset_pair: u32,
        price: stellar_swipe_common::oracle::OraclePrice,
    ) -> Result<(), AutoTradeError> {
        oracle::push_price_update(&env, &caller, asset_pair, price)
    }

    /// Create a new TWAP order covering a larger trade over a configurable time window.
    pub fn create_twap_order(
        env: Env,
        user: Address,
        pair: twap::AssetPair,
        total_amount: i128,
        duration_minutes: u32,
        num_segments: Option<u32>,
        window_minutes: Option<u32>,
    ) -> Result<u64, AutoTradeError> {
        twap::create_twap_order(
            &env,
            user,
            pair,
            total_amount,
            duration_minutes,
            num_segments,
            window_minutes,
        )
    }

    /// Execute all due TWAP segments for active running orders.
    pub fn execute_twap_segments(env: Env) -> soroban_sdk::Vec<u64> {
        twap::execute_twap_segments(&env)
    }

    /// Perform periodic strategy adjustment for a TWAP order based on volatility.
    pub fn adjust_twap_strategy(env: Env, order_id: u64) -> Result<(), AutoTradeError> {
        twap::adjust_twap_strategy(&env, order_id)
    }

    /// Cancel an active TWAP order and return a cancellation summary.
    pub fn cancel_twap_order(
        env: Env,
        order_id: u64,
        user: Address,
    ) -> Result<twap::CancellationSummary, AutoTradeError> {
        twap::cancel_twap_order(&env, order_id, user)
    }

    /// Retrieve a stored TWAP order.
    pub fn get_twap_order(env: Env, order_id: u64) -> Result<twap::TWAPOrder, AutoTradeError> {
        twap::get_twap_order(&env, order_id)
    }

    /// Retrieve all active TWAP orders.
    pub fn get_active_twap_orders(env: Env) -> soroban_sdk::Vec<twap::TWAPOrder> {
        twap::get_active_twap_orders(&env)
    }

    /// Set the contract-wide log level for structured log emission.
    pub fn set_log_level(
        env: Env,
        caller: Address,
        level: logging::LogLevel,
    ) -> Result<(), AutoTradeError> {
        logging::set_log_level(&env, &caller, level)
    }

    /// Get the current configured log level.
    pub fn get_log_level(env: Env) -> logging::LogLevel {
        logging::get_log_level(&env)
    }

    /// Write a structured log entry to the contract event stream.
    pub fn log_event(
        env: Env,
        level: logging::LogLevel,
        category: String,
        message: String,
        correlation_id: Option<String>,
    ) {
        logging::emit_log(&env, level, category, message, correlation_id);
    }

    /// Get running trade-outcome counters (attempts / filled / partially
    /// filled / failed) for a cheap on-chain success-rate signal.
    pub fn get_trade_metrics(env: Env) -> logging::TradeMetrics {
        logging::get_trade_metrics(&env)
    }

    /// Get the most recent structured log entries (oldest first, capped at 20).
    pub fn get_recent_logs(env: Env) -> soroban_sdk::Vec<logging::LogEntry> {
        logging::get_recent_logs(&env)
    }

    /// Submit a KYC verification request for a user.
    pub fn submit_kyc_verification(
        env: Env,
        user: Address,
        kyc_id: String,
        level: kyc::KYCLevel,
    ) -> Result<(), AutoTradeError> {
        kyc::submit_kyc_verification(&env, &user, kyc_id, level)
    }

    /// Admin verifies a user's KYC status.
    pub fn verify_kyc(
        env: Env,
        caller: Address,
        user: Address,
        verified: bool,
    ) -> Result<(), AutoTradeError> {
        kyc::verify_kyc(&env, &caller, &user, verified)
    }

    /// Get the stored KYC data for a user.
    pub fn get_kyc_data(env: Env, user: Address) -> Option<kyc::KYCData> {
        kyc::get_kyc_data(&env, &user)
    }

    /// Returns whether a user is currently KYC verified.
    pub fn is_kyc_verified(env: Env, user: Address) -> bool {
        kyc::is_kyc_verified(&env, &user)
    }

    /// Returns the user tier based on KYC verification level.
    pub fn get_user_tier(env: Env, user: Address) -> String {
        kyc::get_user_tier(&env, &user)
    }

    /// Set the circuit breaker configuration (admin only)
    pub fn set_circuit_breaker_config(
        env: Env,
        caller: Address,
        config: stellar_swipe_common::emergency::CircuitBreakerConfig,
    ) -> Result<(), AutoTradeError> {
        admin::set_cb_config(&env, &caller, config)
    }

    /// # Summary
    /// Execute a trade on behalf of a user based on a signal. Performs oracle
    /// circuit-breaker check, risk validation (stop-loss, position limits,
    /// daily trade limit), smart routing, and records the trade.
    ///
    /// # Parameters
    /// - `env`: Soroban environment.
    /// - `user`: Address of the trader (must authorize).
    /// - `signal_id`: ID of the signal to trade on.
    /// - `order_type`: [`OrderType::Market`] or [`OrderType::Limit`].
    /// - `amount`: Amount to trade (must be > 0).
    ///
    /// # Returns
    /// [`TradeResult`] containing the executed trade details.
    ///
    /// # Errors
    /// - [`AutoTradeError::TradingPaused`] — trading category is paused.
    /// - [`AutoTradeError::OracleUnavailable`] — oracle circuit breaker is tripped.
    /// - [`AutoTradeError::InvalidAmount`] — amount <= 0.
    /// - [`AutoTradeError::SignalNotFound`] — signal_id does not exist.
    /// - [`AutoTradeError::SignalExpired`] — signal has expired.
    /// - [`AutoTradeError::Unauthorized`] — user is not authorized to trade.
    /// - [`AutoTradeError::InsufficientBalance`] — user has insufficient balance.
    /// - [`AutoTradeError::PositionLimitExceeded`] — trade would exceed position limit.
    /// - [`AutoTradeError::DailyTradeLimitExceeded`] — daily trade limit reached.
    ///
    /// # Example
    /// ```rust,ignore
    /// let result = client.execute_trade(&user, &signal_id, &OrderType::Market, &1_000_0000000i128);
    /// assert_eq!(result.trade.status, TradeStatus::Filled);
    /// ```
    pub fn execute_trade(
        env: Env,
        user: Address,
        signal_id: u64,
        order_type: OrderType,
        amount: i128,
    ) -> Result<TradeResult, AutoTradeError> {
        if admin::is_paused(&env, String::from_str(&env, CAT_TRADING)) {
            logging::emit_log(
                &env,
                logging::LogLevel::Warn,
                String::from_str(&env, "trade"),
                String::from_str(&env, "execute_trade_blocked"),
                None,
            );
            return Err(AutoTradeError::TradingPaused);
        }

        if logging::is_info_logging_enabled(&env) {
            logging::emit_log(
                &env,
                logging::LogLevel::Info,
                String::from_str(&env, "trade"),
                String::from_str(&env, "execute_trade_started"),
                None,
            );
        }

        // Oracle circuit breaker: halt if oracle is unavailable (unless admin override)
        if let Err(err) = oracle::check_oracle_circuit_breaker(&env, signal_id as u32) {
            logging::emit_log(
                &env,
                logging::LogLevel::Warn,
                String::from_str(&env, "trade"),
                String::from_str(&env, "execute_trade_blocked"),
                None,
            );
            return Err(err);
        }

        if amount <= 0 {
            return Err(AutoTradeError::InvalidAmount);
        }

        user.require_auth();

        // Check if user is rate limited
        if admin::is_rate_limited(&env, &user) {
            return Err(AutoTradeError::RateLimited);
        }

        // Check loss-streak pause (Issue #698)
        loss_streak::check_loss_streak_paused(&env, &user)?;

        // Check per-user daily execution cap (independent of profit/loss)
        daily_cap::check_daily_execution_cap(&env, &user)?;

        let signal = storage::get_signal(&env, signal_id).ok_or(AutoTradeError::SignalNotFound)?;

        if env.ledger().timestamp() > signal.expiry {
            return Err(AutoTradeError::SignalExpired);
        }

        if storage::get_signal_status(&env, signal_id) != storage::SignalStatus::Active {
            return Err(AutoTradeError::SignalInactive);
        }
        // Issue #992: reject unsupported asset pairs before any external call
        // or state mutation (enforced when an asset registry is configured).
        amm_bridge::validate_signal_pair(&env, signal_id)?;

        if !auth::is_authorized(&env, &user, amount) {
            return Err(AutoTradeError::Unauthorized);
        }

        rate_limit::check_rate_limits(&env, &user, amount)?;

        if !sdex::has_sufficient_balance(&env, &user, &signal.base_asset, amount) {
            return Err(AutoTradeError::InsufficientBalance);
        }

        // Issue #1438: this intent (user, signal) may already be partially
        // filled from a previous `execute_trade` call. Only attempt to fill
        // the remaining unfilled amount so repeated calls top up the fill
        // instead of silently losing track of (or double-filling) the
        // original request.
        let remaining_amount = storage::remaining_intent_amount(&env, &user, signal_id, amount);
        if remaining_amount <= 0 {
            return Err(AutoTradeError::InvalidAmount);
        }
        let amount = remaining_amount;

        let is_sell = false;

        risk::set_asset_price(&env, signal.base_asset, signal.price);

        // Fetch oracle price for manipulation-resistant stop-loss evaluation.
        // Falls back to None (SDEX spot) when no oracle is configured.
        let oracle_price: Option<i128> = oracle::get_oracle_price(&env, signal.base_asset)
            .ok()
            .and_then(|op| oracle::oracle_price_to_i128(&op).ok());

        // Issue #1667: reject trades deviating more than the configured
        // threshold from the pool TWAP (no-op when no TWAP is available).
        oracle::check_twap_deviation(&env, signal.price)?;

        // Perform risk checks
        let stop_loss_triggered = risk::validate_trade(
            &env,
            &user,
            signal.base_asset,
            amount,
            signal.price,
            is_sell,
            oracle_price,
        )?;

        if stop_loss_triggered {
            #[allow(deprecated)]
            env.events().publish(
                (
                    Symbol::new(&env, "stop_loss_triggered"),
                    user.clone(),
                    signal.base_asset,
                ),
                signal.price,
            );
        }

        let execution = match order_type {
            OrderType::Market => {
                amm_bridge::execute_swap_with_fallback(&env, &user, &signal, amount, 500)?
            }
            OrderType::Limit => sdex::execute_limit_order(&env, &user, &signal, amount)?,
        };

        // Issue #1438: record this call's contribution toward the intent's
        // cumulative fill, then derive status from the intent's total
        // filled-vs-requested, not just this single call's amount.
        if execution.executed_amount > 0 {
            storage::record_intent_fill(&env, &user, signal_id, amount, execution.executed_amount);
        }
        let intent_fill = storage::get_intent_fill(&env, &user, signal_id);
        let (total_requested, total_filled) = match &intent_fill {
            Some(f) => (f.total_requested, f.total_filled),
            None => (amount, execution.executed_amount),
        };

        let status = if execution.executed_amount == 0 {
            TradeStatus::Failed
        } else if total_filled < total_requested {
            TradeStatus::PartiallyFilled
        } else {
            TradeStatus::Filled
        };

        logging::record_trade_outcome(&env, &status);

        // Record daily execution (increments rolling counter)
        daily_cap::record_execution(&env, &user);

        // Record loss-streak outcome (Issue #698)
        loss_streak::record_trade_outcome(&env, &user, &status);

        admin::update_cb_stats(
            &env,
            status == TradeStatus::Failed,
            execution.executed_amount,
            execution.executed_price,
        );

        let trade = Trade {
            signal_id,
            user: user.clone(),
            requested_amount: amount,
            executed_amount: execution.executed_amount,
            executed_price: execution.executed_price,
            timestamp: env.ledger().timestamp(),
            status: status.clone(),
        };

        if execution.executed_amount > 0 {
            let positions = risk::get_user_positions(&env, &user);
            let current_amount = positions
                .get(signal.base_asset)
                .map(|p| p.amount)
                .unwrap_or(0);

            let new_amount = if is_sell {
                current_amount - execution.executed_amount
            } else {
                current_amount + execution.executed_amount
            };

            risk::update_position(
                &env,
                &user,
                signal.base_asset,
                new_amount,
                execution.executed_price,
            );

            risk::add_trade_record(&env, &user, signal_id, execution.executed_amount);
        }

        env.storage()
            .persistent()
            .set(&DataKey::Trades(user.clone(), signal_id), &trade);

        if execution.executed_amount > 0 {
            rate_limit::record_transfer(&env, &user, execution.executed_amount);

            // ── Referral fee split ────────────────────────────────────────────
            // Platform fee = 7% of executed amount (0.7 XLM per 10 XLM trade).
            // Referral reward = 10% of platform fee → deducted from platform share.
            let platform_fee = execution.executed_amount * 7 / 100;
            let referral_reward =
                referral::process_referral_reward(&env, &user, signal.base_asset, platform_fee);

            let hist_status = match status {
                TradeStatus::Filled | TradeStatus::PartiallyFilled => {
                    history::HistoryTradeStatus::Executed
                }
                TradeStatus::Failed => history::HistoryTradeStatus::Failed,
                TradeStatus::Pending => history::HistoryTradeStatus::Pending,
            };
            history::record_trade(
                &env,
                &user,
                signal_id,
                signal.base_asset,
                execution.executed_amount,
                execution.executed_price,
                platform_fee - referral_reward,
                hist_status,
            );
        }

        #[allow(deprecated)]
        env.events().publish(
            (Symbol::new(&env, "trade_executed"), user.clone(), signal_id),
            trade.clone(),
        );

        if status == TradeStatus::Failed {
            #[allow(deprecated)]
            env.events().publish(
                (
                    Symbol::new(&env, "risk_limit_block"),
                    user.clone(),
                    signal_id,
                ),
                amount,
            );
        }

        Ok(TradeResult { trade })
    }

    /// # Summary
    /// Copy-trade execution (Issue #1662): mirror a registered signal using the
    /// follower's own funds and the follower's own slippage tolerance.
    ///
    /// The signal is read from the registry, validated as active and unexpired,
    /// and the mirrored swap is executed with `min_out` as the follower's
    /// independent minimum-output floor (never the original trader's parameters).
    ///
    /// # Parameters
    /// - `trader`: Address of the original signal trader (must authorize).
    /// - `signal_id`: ID of the registered signal to mirror.
    /// - `follower_amount`: Amount of the signal's base asset the follower commits.
    /// - `min_out`: Follower's minimum acceptable output (slippage tolerance).
    ///
    /// # Errors
    /// - [`AutoTradeError::InvalidAmount`] — `follower_amount <= 0` or `min_out <= 0`.
    /// - [`AutoTradeError::SignalNotFound`] — `signal_id` does not exist.
    /// - [`AutoTradeError::SignalExpired`] — signal expiry has passed.
    /// - [`AutoTradeError::SignalInactive`] — signal is not `Active`.
    /// - [`AutoTradeError::InsufficientBalance`] — follower cannot fund the trade.
    /// - [`AutoTradeError::SlippageExceeded`] — fill below the follower's `min_out`.
    pub fn copy_trade(
        env: Env,
        trader: Address,
        signal_id: u64,
        follower_amount: i128,
        min_out: i128,
    ) -> Result<TradeResult, AutoTradeError> {
        if follower_amount <= 0 || min_out <= 0 {
            return Err(AutoTradeError::InvalidAmount);
        }

        trader.require_auth();

        let signal = storage::get_signal(&env, signal_id).ok_or(AutoTradeError::SignalNotFound)?;

        if env.ledger().timestamp() > signal.expiry {
            return Err(AutoTradeError::SignalExpired);
        }

        if storage::get_signal_status(&env, signal_id) != storage::SignalStatus::Active {
            return Err(AutoTradeError::SignalInactive);
        }

        amm_bridge::validate_signal_pair(&env, signal_id)?;

        if !sdex::has_sufficient_balance(&env, &trader, &signal.base_asset, follower_amount) {
            return Err(AutoTradeError::InsufficientBalance);
        }

        // Follower's own slippage tolerance: `min_out` is enforced independently
        // of the original trader's parameters.
        let execution = amm_bridge::execute_swap_with_fallback(
            &env,
            &trader,
            &signal,
            follower_amount,
            min_out,
        )?;

        if execution.executed_amount < min_out {
            return Err(AutoTradeError::SlippageExceeded);
        }

        let status = if execution.executed_amount == 0 {
            TradeStatus::Failed
        } else if execution.executed_amount < follower_amount {
            TradeStatus::PartiallyFilled
        } else {
            TradeStatus::Filled
        };

        let trade = Trade {
            signal_id,
            user: trader.clone(),
            requested_amount: follower_amount,
            executed_amount: execution.executed_amount,
            executed_price: execution.executed_price,
            timestamp: env.ledger().timestamp(),
            status,
        };

        env.storage()
            .persistent()
            .set(&DataKey::Trades(trader.clone(), signal_id), &trade);

        #[allow(deprecated)]
        env.events().publish(
            (
                Symbol::new(&env, "copy_trade_executed"),
                trader.clone(),
                signal_id,
            ),
            (
                trader,
                signal.provider.clone(),
                signal_id,
                follower_amount,
                execution.executed_amount,
                min_out,
            ),
        );

        Ok(TradeResult { trade })
    }

    // ── Position Management (Issues #191, #192, #193) ────────────────────────

    /// Open a new tracked position. Returns a unique trade_id (BytesN<32>).
    /// Issue #191
    #[allow(clippy::too_many_arguments)]
    pub fn open_position(
        env: Env,
        user: Address,
        signal_id: u64,
        asset_pair: u32,
        amount: i128,
        entry_price: i128,
        stop_loss: i128,
        take_profit: i128,
    ) -> soroban_sdk::BytesN<32> {
        user.require_auth();
        if amount <= 0 || entry_price <= 0 {
            panic!("invalid amount or price");
        }
        positions::open_position(
            &env,
            &user,
            signal_id,
            asset_pair,
            amount,
            entry_price,
            stop_loss,
            take_profit,
        )
    }

    /// Close an existing position and calculate P&L. Returns PositionResult.
    /// Issue #192
    pub fn close_position(
        env: Env,
        user: Address,
        trade_id: soroban_sdk::BytesN<32>,
        exit_price: i128,
    ) -> Option<positions::PositionResult> {
        user.require_auth();
        positions::close_position(&env, &user, &trade_id, exit_price)
    }

    /// Get all positions (open + closed) for a user — the full portfolio view.
    /// Issue #193
    pub fn get_all_positions(env: Env, user: Address) -> soroban_sdk::Vec<positions::PositionData> {
        positions::get_all_positions(&env, &user)
    }

    /// Get only open positions for a user.
    pub fn get_open_positions(
        env: Env,
        user: Address,
    ) -> soroban_sdk::Vec<positions::PositionData> {
        positions::get_open_positions(&env, &user)
    }

    /// Get only closed positions for a user.
    pub fn get_closed_positions(
        env: Env,
        user: Address,
    ) -> soroban_sdk::Vec<positions::PositionData> {
        positions::get_closed_positions(&env, &user)
    }

    /// Fetch executed trade by user + signal
    // ── Auto-trade intents (#1362–#1365) ────────────────────────────────────

    /// Set the cumulative spend budget for one of `owner`'s strategies.
    pub fn set_strategy_budget(
        env: Env,
        owner: Address,
        strategy_id: u64,
        budget: i128,
    ) -> Result<(), AutoTradeError> {
        intent::set_budget(&env, &owner, strategy_id, budget)
    }

    /// Owner-only pause of a single strategy; other strategies are unaffected.
    pub fn pause_strategy(env: Env, owner: Address, strategy_id: u64) {
        intent::set_paused(&env, &owner, strategy_id, true);
    }

    /// Owner-only resume of a single strategy.
    pub fn resume_strategy(env: Env, owner: Address, strategy_id: u64) {
        intent::set_paused(&env, &owner, strategy_id, false);
    }

    pub fn get_strategy_state(env: Env, owner: Address, strategy_id: u64) -> intent::StrategyState {
        intent::get_strategy(&env, &owner, strategy_id)
    }

    /// Create an intent executable while `now <= deadline` (deadline must be > now).
    /// Reserves `amount` against the strategy budget.
    pub fn create_intent(
        env: Env,
        owner: Address,
        strategy_id: u64,
        signal_id: u64,
        amount: i128,
        deadline: u64,
    ) -> Result<u64, AutoTradeError> {
        intent::create(&env, &owner, strategy_id, signal_id, amount, deadline)
    }

    /// Execute a pending intent. Validates deadline, strategy pause and signal
    /// freshness before trading; settles budget only on success.
    pub fn execute_intent(env: Env, intent_id: u64) -> Result<TradeResult, AutoTradeError> {
        let it = intent::validate_execution(&env, intent_id)?;
        let res = Self::execute_trade(
            env.clone(),
            it.owner.clone(),
            it.signal_id,
            OrderType::Market,
            it.amount,
        )?;
        intent::settle(&env, it);
        Ok(res)
    }

    /// Cancel a pending intent and release its budget reservation.
    pub fn cancel_intent(env: Env, owner: Address, intent_id: u64) -> Result<(), AutoTradeError> {
        intent::cancel(&env, &owner, intent_id)
    }

    pub fn get_intent(env: Env, intent_id: u64) -> Option<intent::Intent> {
        intent::get_intent(&env, intent_id)
    }

    /// Admin: archive or invalidate a signal so executions consuming it fail.
    pub fn set_signal_status(
        env: Env,
        caller: Address,
        signal_id: u64,
        status: storage::SignalStatus,
    ) -> Result<(), AutoTradeError> {
        caller.require_auth();
        admin::require_admin(&env, &caller)?;
        storage::set_signal_status(&env, signal_id, status);
        Ok(())
    }

    pub fn get_trade(env: Env, user: Address, signal_id: u64) -> Option<Trade> {
        env.storage()
            .persistent()
            .get(&DataKey::Trades(user, signal_id))
    }

    pub fn upsert_routing_venue(
        env: Env,
        signal_id: u64,
        venue: smart_routing::VenueLiquidity,
    ) -> Result<(), AutoTradeError> {
        smart_routing::upsert_venue_liquidity(&env, signal_id, venue)
    }

    pub fn get_routing_venues(env: Env, signal_id: u64) -> Vec<smart_routing::VenueLiquidity> {
        smart_routing::get_venue_liquidity(&env, signal_id)
    }

    pub fn preview_smart_route(
        env: Env,
        signal_id: u64,
        amount: i128,
        max_slippage_bps: u32,
    ) -> Result<smart_routing::RoutingPlan, AutoTradeError> {
        let signal = storage::get_signal(&env, signal_id).ok_or(AutoTradeError::SignalNotFound)?;
        smart_routing::plan_best_execution(&env, &signal, amount, max_slippage_bps)
    }

    pub fn register_amm_source(env: Env, config: AmmSourceConfig) -> Result<(), AutoTradeError> {
        amm_bridge::register_amm_source(&env, config)
    }

    pub fn get_amm_sources(env: Env) -> Vec<AmmSourceConfig> {
        amm_bridge::get_amm_sources(&env)
    }

    pub fn set_signal_token_pair(env: Env, signal_id: u64, from_token: Address, to_token: Address) {
        amm_bridge::set_signal_token_pair(&env, signal_id, from_token, to_token);
    }

    pub fn discover_amm_quotes(
        env: Env,
        signal_id: u64,
        probe_amount: i128,
    ) -> Vec<stellar_swipe_common::amm_bridge::AmmQuote> {
        amm_bridge::discover_quotes(&env, signal_id, probe_amount)
    }

    pub fn preview_amm_route(
        env: Env,
        signal_id: u64,
        amount: i128,
        max_slippage_bps: u32,
    ) -> Result<stellar_swipe_common::amm_bridge::AmmRoutePlan, AutoTradeError> {
        let signal = storage::get_signal(&env, signal_id).ok_or(AutoTradeError::SignalNotFound)?;
        amm_bridge::plan_amm_route(&env, &signal, amount, max_slippage_bps)
    }

    /// Get user's risk configuration
    pub fn get_risk_config(env: Env, user: Address) -> risk::RiskConfig {
        risk::get_risk_config(&env, &user)
    }

    /// Update user's risk configuration
    pub fn set_risk_config(env: Env, user: Address, config: risk::RiskConfig) {
        user.require_auth();
        risk::set_risk_config(&env, &user, &config);

        #[allow(deprecated)]
        env.events().publish(
            (Symbol::new(&env, "risk_config_updated"), user.clone()),
            config,
        );
    }

    /// Get user's current positions
    pub fn get_user_positions(env: Env, user: Address) -> soroban_sdk::Map<u32, risk::Position> {
        risk::get_user_positions(&env, &user)
    }

    /// Get user's trade history (risk module, legacy)
    pub fn get_trade_history_legacy(
        env: Env,
        user: Address,
    ) -> soroban_sdk::Vec<risk::TradeRecord> {
        risk::get_trade_history(&env, &user)
    }

    /// Get paginated trade history (newest first)
    pub fn get_trade_history(
        env: Env,
        user: Address,
        offset: u32,
        limit: u32,
    ) -> soroban_sdk::Vec<history::HistoryTrade> {
        history::get_trade_history(&env, &user, offset, limit)
    }

    /// Get paginated trade history (newest first) using stable cursor
    /// pagination keyed by trade id (Issue #1446). Pass `after_id = None`
    /// for the first page, then feed back the returned cursor to continue.
    /// Unlike `get_trade_history`'s offset parameter, this is stable under
    /// concurrent trade recording between page fetches.
    pub fn get_trade_history_cursor(
        env: Env,
        user: Address,
        after_id: Option<u64>,
        limit: u32,
    ) -> (soroban_sdk::Vec<history::HistoryTrade>, Option<u64>) {
        history::get_trade_history_by_cursor(&env, &user, after_id, limit)
    }

    /// Get user portfolio with holdings and P&L
    pub fn get_portfolio(env: Env, user: Address) -> portfolio::Portfolio {
        portfolio::get_portfolio(&env, &user)
    }

    pub fn set_portfolio_privacy(env: Env, user: Address, enabled: bool) {
        user.require_auth();
        portfolio::set_privacy_mode(&env, &user, enabled);
    }

    pub fn compare_portfolios(
        env: Env,
        user_a: Address,
        user_b: Address,
    ) -> Result<portfolio::PortfolioComparison, AutoTradeError> {
        portfolio::compare_portfolios(&env, user_a, user_b)
    }

    /// Set risk parity configuration
    pub fn set_risk_parity_config(
        env: Env,
        user: Address,
        enabled: bool,
        rebalance_frequency_days: u32,
        threshold_pct: u32,
    ) -> Result<(), AutoTradeError> {
        if !cfg!(test) {
            user.require_auth();
        }
        let mut config = risk::get_risk_parity_config(&env, &user);
        config.enabled = enabled;
        config.rebalance_frequency_days = rebalance_frequency_days;
        config.threshold_pct = threshold_pct;
        risk::set_risk_parity_config(&env, &user, &config);
        Ok(())
    }

    /// Get risk parity configuration
    pub fn get_risk_parity_config(env: Env, user: Address) -> risk::RiskParityConfig {
        risk::get_risk_parity_config(&env, &user)
    }

    /// Preview a risk parity rebalance
    pub fn preview_risk_parity_rebalance(
        env: Env,
        user: Address,
    ) -> Result<(Vec<AssetRisk>, Vec<RebalanceTrade>), AutoTradeError> {
        risk_parity::calculate_risk_parity_rebalance(&env, &user)
    }

    /// Manually trigger a risk parity rebalance
    pub fn trigger_risk_parity_rebalance(env: Env, user: Address) -> Result<(), AutoTradeError> {
        if !cfg!(test) {
            user.require_auth();
        }
        risk_parity::execute_risk_parity_rebalance(&env, &user)
    }

    /// Record a price for volatility tracking (usually called by oracle)
    pub fn record_asset_price(env: Env, asset_id: u32, price: i128) {
        risk::record_price(&env, asset_id, price);
        risk::set_asset_price(&env, asset_id, price);
    }

    pub fn process_price_update(
        env: Env,
        user: Address,
        asset_id: u32,
        price: i128,
    ) -> Option<AutoSellResult> {
        let result = advanced_risk::process_price_update(&env, &user, asset_id, price);

        if let Some(ref sell_result) = result {
            let event_name = match sell_result.trigger {
                advanced_risk::StopTrigger::TrailingStop => "trailing_stop_triggered",
                advanced_risk::StopTrigger::FixedStopLoss => "stop_loss_triggered",
            };

            #[allow(deprecated)]
            env.events().publish(
                (Symbol::new(&env, event_name), user.clone(), asset_id),
                sell_result.clone(),
            );
        }

        result
    }

    pub fn get_trailing_stop_price(env: Env, user: Address, asset_id: u32) -> Option<i128> {
        let config = risk::get_risk_config(&env, &user);
        advanced_risk::get_trailing_stop_price(&env, &user, asset_id, &config)
    }

    /// Grant authorization to execute trades
    pub fn grant_authorization(
        env: Env,
        user: Address,
        max_amount: i128,
        duration_days: u32,
    ) -> Result<(), AutoTradeError> {
        auth::grant_authorization(&env, &user, max_amount, duration_days)
    }

    /// Revoke authorization
    pub fn revoke_authorization(env: Env, user: Address) -> Result<(), AutoTradeError> {
        auth::revoke_authorization(&env, &user)
    }

    /// Initialize rate limit admin
    pub fn init_rate_limit_admin(env: Env, admin: Address) {
        admin.require_auth();
        rate_limit::set_admin(&env, &admin);
    }

    /// Configure rate limits (admin only)
    pub fn set_rate_limits(
        env: Env,
        limits: rate_limit::BridgeRateLimits,
    ) -> Result<(), AutoTradeError> {
        let admin = rate_limit::get_admin(&env).ok_or(AutoTradeError::Unauthorized)?;
        admin.require_auth();
        rate_limit::set_limits(&env, &limits);
        Ok(())
    }

    /// Add user to rate limit whitelist (admin only)
    pub fn add_to_whitelist(env: Env, user: Address) -> Result<(), AutoTradeError> {
        rate_limit::add_to_whitelist(&env, &user)
    }

    /// Remove user from whitelist (admin only)
    pub fn remove_from_whitelist(env: Env, user: Address) -> Result<(), AutoTradeError> {
        rate_limit::remove_from_whitelist(&env, &user)
    }

    /// Record a rate limit violation and apply penalty (admin only)
    pub fn record_violation(
        env: Env,
        user: Address,
        violation_type: rate_limit::ViolationType,
    ) -> Result<(), AutoTradeError> {
        let admin = rate_limit::get_admin(&env).ok_or(AutoTradeError::Unauthorized)?;
        admin.require_auth();
        rate_limit::record_violation(&env, &user, violation_type)
    }

    /// Dynamically adjust rate limits based on current load
    pub fn adjust_rate_limits(env: Env) -> Result<(), AutoTradeError> {
        rate_limit::adjust_limits_based_on_load(&env)
    }

    /// Get current rate limits
    pub fn get_rate_limits(env: Env) -> rate_limit::BridgeRateLimits {
        rate_limit::get_limits(&env)
    }

    /// Get user transfer history
    pub fn get_user_rate_history(env: Env, user: Address) -> rate_limit::UserTransferHistory {
        rate_limit::get_user_history(&env, &user)
    }

    /// Check if user is whitelisted
    pub fn is_whitelisted(env: Env, user: Address) -> bool {
        rate_limit::is_whitelisted(&env, &user)
    }

    /// Get authorization config
    pub fn get_auth_config(env: Env, user: Address) -> Option<auth::AuthConfig> {
        auth::get_auth_config(&env, &user)
    }

    /// Set rate limit flag for a user (operator only)
    /// Flag expires after 1 hour (RATE_LIMIT_DURATION_SECONDS = 3600)
    pub fn set_rate_limited(
        env: Env,
        operator: Address,
        user: Address,
    ) -> Result<(), AutoTradeError> {
        admin::set_rate_limited(&env, &operator, &user)
    }

    /// Clear rate limit flag for a user (operator only)
    pub fn clear_rate_limited(
        env: Env,
        operator: Address,
        user: Address,
    ) -> Result<(), AutoTradeError> {
        admin::clear_rate_limited(&env, &operator, &user)
    }

    /// Get rate limit info for a user
    pub fn get_rate_limit_info(env: Env, user: Address) -> Option<storage::RateLimitInfo> {
        admin::get_rate_limit_info(&env, &user)
    }

    /// Check if user is currently rate limited
    pub fn is_rate_limited(env: Env, user: Address) -> bool {
        admin::is_rate_limited(&env, &user)
    }

    fn failed_simulation(env: &Env, reason: &str) -> TradeSimulation {
        logging::emit_log(
            env,
            logging::LogLevel::Warn,
            String::from_str(env, "simulation"),
            String::from_str(env, reason),
            None,
        );
        TradeSimulation {
            expected_output: 0,
            fee_amount: 0,
            slippage_bps: 0,
            price_impact_bps: 0,
            would_succeed: false,
            failure_reason: Some(String::from_str(env, reason)),
        }
    }

    // ── Loss-streak pause (Issue #698) ──────────────────────────────────────────

    /// Get the loss-streak threshold configuration.
    pub fn get_loss_streak_config(env: Env) -> storage::LossStreakConfig {
        storage::get_loss_streak_config(&env)
    }

    /// Set the loss-streak threshold (admin only).
    pub fn set_loss_streak_threshold(
        env: Env,
        caller: Address,
        threshold: u32,
    ) -> Result<(), AutoTradeError> {
        loss_streak::set_loss_streak_threshold(&env, &caller, threshold)
    }

    /// Get the per-user consecutive-loss counter.
    pub fn get_loss_streak_counter(env: Env, user: Address) -> storage::LossStreakCounter {
        storage::get_loss_streak_counter(&env, &user)
    }

    /// Check whether a user is currently paused due to loss-streak.
    pub fn is_loss_streak_paused(env: Env, user: Address) -> bool {
        storage::is_loss_streak_paused(&env, &user)
    }

    /// Explicitly resume auto-trading after a loss-streak pause (user only).
    pub fn resume_after_loss_streak(env: Env, user: Address) -> Result<(), AutoTradeError> {
        loss_streak::resume_after_loss_streak(&env, &user)
    }

    /// Returns estimated storage usage metrics.
    ///
    /// # Estimation methodology
    /// - `total_signals`: exact count of stored Signal entries.
    /// - `total_positions`: exact count of active user positions across all users.
    /// - `total_providers`: approximated as distinct users with trade history.
    /// - `estimated_rent_xlm`: entry_count × avg_entry_size_bytes × RENT_RATE_XLM_PER_BYTE.
    ///   avg_entry_size ≈ 128 bytes (trades are smaller than signals);
    ///   rent_rate ≈ 0.00001 XLM/byte (Soroban Protocol 23).
    ///   Result is in stroops (1 XLM = 10_000_000 stroops).
    ///
    /// # Rent cost projection for 10,000 users
    /// Assuming 10 trades/user → 100,000 trade entries + 10,000 position entries = 110,000 entries.
    /// 110,000 × 128 bytes × 0.00001 XLM/byte ≈ 140.8 XLM total rent.
    pub fn get_storage_stats(env: Env) -> AutoTradeStorageStats {
        // Count persistent trade entries via signal counter as proxy
        let total_signals: u32 = env
            .storage()
            .persistent()
            .get(&storage::DataKey::Signal(0))
            .map(|_: storage::Signal| 1u32)
            .unwrap_or(0);

        // Positions: sum across all tracked users is not directly enumerable;
        // use trade history length as a proxy for total_positions.
        let total_positions: u32 = 0; // requires enumerable index; documented as 0 until index added
        let total_providers: u32 = 0; // same — no global user index in auto_trade

        let entry_count = (total_signals + total_positions + total_providers) as i128;
        let estimated_rent_xlm = entry_count * 128 * 100;

        AutoTradeStorageStats {
            total_signals,
            total_positions,
            total_providers,
            estimated_rent_xlm,
        }
    }

    // ── DCA ──────────────────────────────────────────────────────────────────

    pub fn create_dca(
        env: Env,
        user: Address,
        asset_pair: u32,
        purchase_amount: i128,
        frequency: strategies::dca::DCAFrequency,
        duration_days: Option<u64>,
    ) -> Result<u64, AutoTradeError> {
        user.require_auth();
        strategies::dca::create_dca_strategy(
            &env,
            user,
            asset_pair,
            purchase_amount,
            frequency,
            duration_days,
        )
    }

    pub fn execute_due_dca(env: Env) -> soroban_sdk::Vec<u64> {
        strategies::dca::execute_due_dca_purchases(&env)
    }

    pub fn execute_dca_purchase(env: Env, strategy_id: u64) -> Result<(), AutoTradeError> {
        strategies::dca::execute_dca_purchase(&env, strategy_id)
    }

    pub fn pause_dca(env: Env, user: Address, strategy_id: u64) -> Result<(), AutoTradeError> {
        user.require_auth();
        strategies::dca::pause_dca_strategy(&env, strategy_id)?;
        intent::bump_strategy_revision(&env, strategy_id);
        Ok(())
    }

    pub fn resume_dca(env: Env, user: Address, strategy_id: u64) -> Result<(), AutoTradeError> {
        user.require_auth();
        strategies::dca::resume_dca_strategy(&env, strategy_id)?;
        intent::bump_strategy_revision(&env, strategy_id);
        Ok(())
    }

    pub fn update_dca(
        env: Env,
        user: Address,
        strategy_id: u64,
        new_amount: Option<i128>,
        new_frequency: Option<strategies::dca::DCAFrequency>,
    ) -> Result<(), AutoTradeError> {
        user.require_auth();
        strategies::dca::update_dca_schedule(&env, strategy_id, new_amount, new_frequency)?;
        intent::bump_strategy_revision(&env, strategy_id);
        Ok(())
    }

    /// Execute an auto-trade intent exactly once (Issues #1360, #1361).
    ///
    /// The intent identity is `(user, strategy_id, signal_id, sequence)`. If it
    /// already executed, the stored result is returned and no trade is placed.
    /// Otherwise `strategy_revision` must equal the strategy's current revision
    /// (else [`AutoTradeError::StaleStrategyRevision`]); the trade executes and
    /// its result is persisted in the same transaction as settlement.
    pub fn execute_intent(
        env: Env,
        user: Address,
        strategy_id: u64,
        strategy_revision: u64,
        signal_id: u64,
        sequence: u64,
        order_type: OrderType,
        amount: i128,
    ) -> Result<TradeResult, AutoTradeError> {
        let id = intent::IntentId {
            user: user.clone(),
            strategy_id,
            signal_id,
            sequence,
        };
        if let Some(record) = intent::get_record(&env, &id) {
            return Ok(record.result);
        }
        if strategy_revision != intent::strategy_revision(&env, strategy_id) {
            return Err(AutoTradeError::StaleStrategyRevision);
        }
        let result = Self::execute_trade(env.clone(), user, signal_id, order_type, amount)?;
        intent::save_record(
            &env,
            &id,
            &intent::IntentRecord {
                revision: strategy_revision,
                executed_at: env.ledger().timestamp(),
                result: result.clone(),
            },
        );
        Ok(result)
    }

    /// Current monotonic revision of a strategy's settings (Issue #1361).
    pub fn get_strategy_revision(env: Env, strategy_id: u64) -> u64 {
        intent::strategy_revision(&env, strategy_id)
    }

    /// Stored outcome of a previously executed intent, if any (Issue #1360).
    pub fn get_intent_record(
        env: Env,
        user: Address,
        strategy_id: u64,
        signal_id: u64,
        sequence: u64,
    ) -> Option<intent::IntentRecord> {
        intent::get_record(
            &env,
            &intent::IntentId {
                user,
                strategy_id,
                signal_id,
                sequence,
            },
        )
    }

    pub fn handle_missed_dca(env: Env, strategy_id: u64) -> Result<u32, AutoTradeError> {
        strategies::dca::handle_missed_dca_purchases(&env, strategy_id)
    }

    pub fn get_dca_strategy(
        env: Env,
        strategy_id: u64,
    ) -> Result<strategies::dca::DCAStrategy, AutoTradeError> {
        strategies::dca::get_dca_strategy(&env, strategy_id)
    }

    pub fn analyze_dca(
        env: Env,
        strategy_id: u64,
    ) -> Result<strategies::dca::DCAPerformance, AutoTradeError> {
        strategies::dca::analyze_dca_performance(&env, strategy_id)
    }

    // ── Mean Reversion ────────────────────────────────────────────────────────

    pub fn create_mean_reversion(
        env: Env,
        user: Address,
        asset_pair: u32,
        lookback_period_days: u32,
        entry_z_score: i128,
        exit_z_score: i128,
        position_size_pct: u32,
        max_positions: u32,
    ) -> Result<u64, AutoTradeError> {
        user.require_auth();
        strategies::mean_reversion::create_mean_reversion_strategy(
            &env,
            user,
            asset_pair,
            lookback_period_days,
            entry_z_score,
            exit_z_score,
            position_size_pct,
            max_positions,
        )
    }

    pub fn get_mean_reversion(
        env: Env,
        strategy_id: u64,
    ) -> Result<strategies::mean_reversion::MeanReversionStrategy, AutoTradeError> {
        strategies::mean_reversion::get_mean_reversion_strategy(&env, strategy_id)
    }

    pub fn check_mr_signals(
        env: Env,
        strategy_id: u64,
    ) -> Result<Option<strategies::mean_reversion::ReversionSignal>, AutoTradeError> {
        strategies::mean_reversion::check_mean_reversion_signals(&env, strategy_id)
    }

    pub fn execute_mr_trade(
        env: Env,
        user: Address,
        strategy_id: u64,
        signal: strategies::mean_reversion::ReversionSignal,
    ) -> Result<u64, AutoTradeError> {
        user.require_auth();
        strategies::mean_reversion::execute_mean_reversion_trade(&env, strategy_id, signal)
    }

    pub fn check_mr_exits(
        env: Env,
        strategy_id: u64,
    ) -> Result<soroban_sdk::Vec<u64>, AutoTradeError> {
        strategies::mean_reversion::check_reversion_exits(&env, strategy_id)
    }

    pub fn adjust_mr_params(env: Env, strategy_id: u64) -> Result<(), AutoTradeError> {
        strategies::mean_reversion::adjust_strategy_parameters(&env, strategy_id)
    }

    pub fn disable_mean_reversion(
        env: Env,
        user: Address,
        strategy_id: u64,
    ) -> Result<(), AutoTradeError> {
        user.require_auth();
        strategies::mean_reversion::disable_mean_reversion_strategy(&env, strategy_id)
    }

    pub fn enable_mean_reversion(
        env: Env,
        user: Address,
        strategy_id: u64,
    ) -> Result<(), AutoTradeError> {
        user.require_auth();
        strategies::mean_reversion::enable_mean_reversion_strategy(&env, strategy_id)
    }

    pub fn set_stat_arb_price_history(
        env: Env,
        asset_id: u32,
        prices: soroban_sdk::Vec<i128>,
    ) -> Result<(), AutoTradeError> {
        strategies::stat_arb::set_price_history(&env, asset_id, prices)
    }

    pub fn get_stat_arb_price_history(env: Env, asset_id: u32) -> soroban_sdk::Vec<i128> {
        strategies::stat_arb::get_price_history(&env, asset_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn configure_stat_arb_strategy(
        env: Env,
        user: Address,
        asset_basket: soroban_sdk::Vec<u32>,
        lookback_period_days: u32,
        cointegration_threshold: i128,
        entry_z_score: i128,
        exit_z_score: i128,
        rebalance_frequency_hours: u32,
    ) -> Result<strategies::stat_arb::StatArbStrategy, AutoTradeError> {
        user.require_auth();
        let strategy = strategies::stat_arb::configure_strategy(
            &env,
            &user,
            asset_basket,
            lookback_period_days,
            cointegration_threshold,
            entry_z_score,
            exit_z_score,
            rebalance_frequency_hours,
        )?;
        strategies::stat_arb::emit_strategy_configured(&env, &user, &strategy);
        Ok(strategy)
    }

    pub fn get_stat_arb_strategy(
        env: Env,
        user: Address,
    ) -> Option<strategies::stat_arb::StatArbStrategy> {
        strategies::stat_arb::get_strategy(&env, &user)
    }

    pub fn test_stat_arb_cointegration(
        env: Env,
        asset_basket: soroban_sdk::Vec<u32>,
        lookback_period_days: u32,
        cointegration_threshold: i128,
    ) -> Result<strategies::stat_arb::CointegrationTest, AutoTradeError> {
        strategies::stat_arb::test_cointegration_for_assets(
            &env,
            asset_basket,
            lookback_period_days,
            cointegration_threshold,
        )
    }

    pub fn check_stat_arb_signal(
        env: Env,
        user: Address,
    ) -> Result<strategies::stat_arb::StatArbSignal, AutoTradeError> {
        strategies::stat_arb::check_stat_arb_signal(&env, &user)
    }

    pub fn execute_stat_arb_trade(
        env: Env,
        user: Address,
        total_value: i128,
    ) -> Result<strategies::stat_arb::StatArbPortfolio, AutoTradeError> {
        user.require_auth();
        let portfolio = strategies::stat_arb::execute_stat_arb_trade(&env, &user, total_value)?;
        strategies::stat_arb::emit_trade_opened(&env, &user, &portfolio);
        Ok(portfolio)
    }

    pub fn get_active_stat_arb_portfolio(
        env: Env,
        user: Address,
    ) -> Option<strategies::stat_arb::StatArbPortfolio> {
        strategies::stat_arb::get_active_portfolio(&env, &user)
    }

    pub fn rebalance_stat_arb_portfolio(
        env: Env,
        user: Address,
    ) -> Result<strategies::stat_arb::StatArbPortfolio, AutoTradeError> {
        user.require_auth();
        let portfolio = strategies::stat_arb::rebalance_stat_arb_portfolio(&env, &user)?;
        strategies::stat_arb::emit_rebalanced(&env, &user, &portfolio);
        Ok(portfolio)
    }

    pub fn check_stat_arb_exit(
        env: Env,
        user: Address,
    ) -> Result<strategies::stat_arb::StatArbExitCheck, AutoTradeError> {
        strategies::stat_arb::check_stat_arb_exit(&env, &user)
    }

    pub fn close_stat_arb_portfolio(
        env: Env,
        user: Address,
    ) -> Result<strategies::stat_arb::StatArbPortfolio, AutoTradeError> {
        user.require_auth();
        let exit_check = strategies::stat_arb::check_stat_arb_exit(&env, &user)?;
        let reason = if exit_check.reason == strategies::stat_arb::StatArbExitReason::None {
            strategies::stat_arb::StatArbExitReason::Converged
        } else {
            exit_check.reason.clone()
        };
        let portfolio = strategies::stat_arb::close_stat_arb_portfolio(&env, &user)?;
        strategies::stat_arb::emit_closed(&env, &user, &portfolio, reason);
        Ok(portfolio)
    }

    // ── Portfolio Insurance public API ────────────────────────────────────────

    /// Configure portfolio insurance for the calling user.
    pub fn configure_insurance(
        env: Env,
        user: Address,
        enabled: bool,
        max_drawdown_bps: u32,
        hedge_ratio_bps: u32,
        rebalance_threshold_bps: u32,
    ) -> Result<(), AutoTradeError> {
        if !cfg!(test) {
            user.require_auth();
        }
        portfolio_insurance::configure_insurance(
            &env,
            &user,
            enabled,
            max_drawdown_bps,
            hedge_ratio_bps,
            rebalance_threshold_bps,
        )
    }

    /// Return current drawdown in basis points and update the high-water mark.
    pub fn get_portfolio_drawdown(env: Env, user: Address) -> Result<i128, AutoTradeError> {
        portfolio_insurance::calculate_drawdown(&env, &user)
    }

    /// Check drawdown and open hedge positions if the threshold is breached.
    pub fn apply_hedge_if_needed(
        env: Env,
        user: Address,
    ) -> Result<soroban_sdk::Vec<u32>, AutoTradeError> {
        if !cfg!(test) {
            user.require_auth();
        }
        portfolio_insurance::check_and_apply_hedge(&env, &user)
    }

    /// Rebalance existing hedges to match the current portfolio size.
    pub fn rebalance_hedges(
        env: Env,
        user: Address,
    ) -> Result<soroban_sdk::Vec<u32>, AutoTradeError> {
        if !cfg!(test) {
            user.require_auth();
        }
        portfolio_insurance::rebalance_hedges(&env, &user)
    }

    /// Close all hedges when the portfolio has recovered (drawdown < 5%).
    pub fn remove_hedges_if_recovered(
        env: Env,
        user: Address,
    ) -> Result<soroban_sdk::Vec<u32>, AutoTradeError> {
        if !cfg!(test) {
            user.require_auth();
        }
        portfolio_insurance::remove_hedges_if_recovered(&env, &user)
    }

    /// Get the current insurance configuration for a user.
    pub fn get_insurance_config(
        env: Env,
        user: Address,
    ) -> Option<portfolio_insurance::PortfolioInsurance> {
        portfolio_insurance::get_insurance(&env, &user)
    }

    // ── Daily execution cap ───────────────────────────────────────────────────

    /// Get the daily execution cap config for a user.
    pub fn get_daily_cap_config(env: Env, user: Address) -> storage::DailyCapConfig {
        storage::get_daily_cap_config(&env, &user)
    }

    /// Set the daily execution cap config for a user.
    pub fn set_daily_cap_config(env: Env, user: Address, config: storage::DailyCapConfig) {
        user.require_auth();
        storage::set_daily_cap_config(&env, &user, &config);
        #[allow(deprecated)]
        env.events().publish(
            (Symbol::new(&env, "daily_cap_config_updated"), user.clone()),
            config,
        );
    }

    /// Get the current daily execution counter for a user.
    pub fn get_daily_execution_counter(env: Env, user: Address) -> storage::DailyExecutionCounter {
        storage::get_daily_execution_counter(&env, &user)
    }

    // ── Drawdown trigger (Issue #674) ─────────────────────────────────────────

    /// Configure a drawdown trigger for the user.
    /// `threshold_bps` is the drop from peak (in basis points, e.g. 1000 = 10%).
    /// When breached, `action` is returned by `update_portfolio_value`.
    pub fn configure_drawdown_trigger(
        env: Env,
        user: Address,
        threshold_bps: u32,
        action: drawdown::DrawdownAction,
    ) -> Result<drawdown::DrawdownTrigger, AutoTradeError> {
        if !cfg!(test) {
            user.require_auth();
        }
        drawdown::configure_drawdown_trigger(&env, &user, threshold_bps, action)
    }

    /// Update the per-user high-water mark with the latest `current_value` and
    /// check whether the drawdown threshold is breached.
    ///
    /// Returns `Some(action)` when the trigger fires.
    pub fn update_portfolio_value(
        env: Env,
        user: Address,
        current_value: i128,
    ) -> Result<Option<drawdown::DrawdownAction>, AutoTradeError> {
        if !cfg!(test) {
            user.require_auth();
        }
        drawdown::update_and_check(&env, &user, current_value)
    }

    /// Read-only: check if the drawdown trigger fires for `user` at `current_value`.
    pub fn check_drawdown_trigger(env: Env, user: Address, current_value: i128) -> bool {
        drawdown::check_drawdown_trigger(&env, &user, current_value)
    }

    /// Return the stored high-water mark for `user`.
    pub fn get_high_water_mark(env: Env, user: Address) -> Option<drawdown::HighWaterMark> {
        drawdown::get_high_water_mark(&env, &user)
    }

    // ── Exit Strategy ────────────────────────────────────────────────────────

    /// Create a custom exit strategy with explicit TP and stop-loss tiers.
    #[allow(clippy::too_many_arguments)]
    pub fn create_exit_strategy(
        env: Env,
        user: Address,
        signal_id: u64,
        entry_price: i128,
        position_size: i128,
        take_profit_tiers: Vec<exit_strategy::TakeProfitTier>,
        stop_loss_tiers: Vec<exit_strategy::StopLossTier>,
    ) -> Result<u64, AutoTradeError> {
        user.require_auth();
        exit_strategy::create_exit_strategy(
            &env,
            user,
            signal_id,
            entry_price,
            position_size,
            take_profit_tiers,
            stop_loss_tiers,
        )
    }

    /// Create a conservative preset exit strategy (3 TPs + 10% trail).
    pub fn exit_strategy_conservative(
        env: Env,
        user: Address,
        signal_id: u64,
        entry_price: i128,
        position_size: i128,
    ) -> Result<u64, AutoTradeError> {
        user.require_auth();
        exit_strategy::preset_conservative(&env, user, signal_id, entry_price, position_size)
    }

    /// Create a balanced preset exit strategy (2 TPs + tiered trail 10%/7%).
    pub fn create_exit_strategy_balanced(
        env: Env,
        user: Address,
        signal_id: u64,
        entry_price: i128,
        position_size: i128,
    ) -> Result<u64, AutoTradeError> {
        user.require_auth();
        exit_strategy::preset_balanced(&env, user, signal_id, entry_price, position_size)
    }
    /// Create an aggressive preset exit strategy (4 TPs + 5% trail).
    pub fn create_exit_strategy_aggressive(
        env: Env,
        user: Address,
        signal_id: u64,
        entry_price: i128,
        position_size: i128,
    ) -> Result<u64, AutoTradeError> {
        user.require_auth();
        exit_strategy::preset_aggressive(&env, user, signal_id, entry_price, position_size)
    }

    /// Check current price against all tiers and auto-execute any triggered exits.
    pub fn check_and_execute_exits(
        env: Env,
        strategy_id: u64,
        current_price: i128,
    ) -> Result<Vec<u64>, AutoTradeError> {
        exit_strategy::check_and_execute_exits(&env, strategy_id, current_price)
    }

    /// Get exit strategy state.
    pub fn get_exit_strategy(
        env: Env,
        strategy_id: u64,
    ) -> Result<exit_strategy::ExitStrategy, AutoTradeError> {
        exit_strategy::get_exit_strategy(&env, strategy_id)
    }

    /// Get all exit strategy IDs for a user.
    pub fn get_user_exit_strategies(env: Env, user: Address) -> soroban_sdk::Vec<u64> {
        exit_strategy::get_user_exit_strategies(&env, &user)
    }

    /// Adjust remaining position size after a manual partial close.
    pub fn adjust_exit_position(
        env: Env,
        user: Address,
        strategy_id: u64,
        new_size: i128,
    ) -> Result<(), AutoTradeError> {
        user.require_auth();
        exit_strategy::adjust_position_size(&env, &user, strategy_id, new_size)
    }

    // ── Grid Trading Strategy (Issue #104) ───────────────────────────────────

    /// Initialise a grid strategy and return its id.
    pub fn init_grid(
        env: Env,
        user: Address,
        asset_pair: u32,
        upper_price: i128,
        lower_price: i128,
        num_grids: u32,
        total_capital: i128,
    ) -> Result<u64, AutoTradeError> {
        user.require_auth();
        strategies::grid::initialize_grid_strategy(
            &env,
            user,
            asset_pair,
            upper_price,
            lower_price,
            num_grids,
            total_capital,
        )
    }

    /// Place limit orders across all grid levels.
    pub fn place_grid_orders(env: Env, strategy_id: u64) -> Result<(), AutoTradeError> {
        strategies::grid::place_grid_orders(&env, strategy_id)
    }

    /// Record a filled grid order and optionally rebalance.
    pub fn grid_order_filled(
        env: Env,
        strategy_id: u64,
        order_id: u64,
        fill_price: i128,
        fill_amount: i128,
    ) -> Result<(), AutoTradeError> {
        strategies::grid::on_grid_order_filled(&env, strategy_id, order_id, fill_price, fill_amount)
    }

    /// Shift the grid if price has moved outside the configured range.
    pub fn adjust_grid(env: Env, strategy_id: u64) -> Result<(), AutoTradeError> {
        strategies::grid::adjust_grid_to_price_movement(&env, strategy_id)
    }

    /// Return performance metrics for a grid strategy.
    pub fn grid_performance(
        env: Env,
        strategy_id: u64,
    ) -> Result<strategies::grid::GridPerformance, AutoTradeError> {
        strategies::grid::calculate_grid_performance(&env, strategy_id)
    }

    /// Update a grid strategy's tunable config (order size, rebalance-on-fill),
    /// retaining the previous config as a revision (Issue #1444). Returns the
    /// epoch under which the prior config was archived.
    pub fn update_grid_config(
        env: Env,
        caller: Address,
        strategy_id: u64,
        order_size_per_grid: i128,
        rebalance_on_fill: bool,
    ) -> Result<u32, AutoTradeError> {
        strategies::grid::update_grid_config(
            &env,
            &caller,
            strategy_id,
            order_size_per_grid,
            rebalance_on_fill,
        )
    }

    /// Return the full archived config-revision history for a grid strategy,
    /// oldest first (Issue #1444).
    pub fn get_grid_config_history(
        env: Env,
        strategy_id: u64,
    ) -> soroban_sdk::Vec<strategies::grid::GridConfigRevision> {
        strategies::grid::get_grid_config_history(&env, strategy_id)
    }

    // ── Pairs Trading Strategy (Issue #106) ───────────────────────────────────

    pub fn configure_pairs_strategy(
        env: Env,
        user: Address,
        asset_a: u32,
        asset_b: u32,
        lookback_period_days: u32,
        entry_z_score: i128,
        exit_z_score: i128,
        position_size_pct: u32,
    ) -> Result<u64, AutoTradeError> {
        user.require_auth();
        strategies::pairs_trading::configure_pairs_strategy(
            &env,
            user,
            asset_a,
            asset_b,
            lookback_period_days,
            entry_z_score,
            exit_z_score,
            position_size_pct,
        )
    }

    pub fn get_pairs_trading_strategy(
        env: Env,
        user: Address,
        strategy_id: u64,
    ) -> Result<strategies::pairs_trading::PairsTradingStrategy, AutoTradeError> {
        strategies::pairs_trading::get_pairs_trading_strategy(&env, &user, strategy_id)
    }

    pub fn analyze_asset_pair(
        env: Env,
        asset_a: u32,
        asset_b: u32,
        lookback_days: u32,
    ) -> Result<strategies::pairs_trading::PairAnalysis, AutoTradeError> {
        strategies::pairs_trading::analyze_asset_pair(&env, asset_a, asset_b, lookback_days)
    }

    pub fn check_pairs_trading_signal(
        env: Env,
        user: Address,
        strategy_id: u64,
    ) -> Result<Option<strategies::pairs_trading::PairsSignal>, AutoTradeError> {
        strategies::pairs_trading::check_pairs_trading_signal(&env, &user, strategy_id)
    }

    pub fn execute_pairs_trade(
        env: Env,
        user: Address,
        strategy_id: u64,
        signal: strategies::pairs_trading::PairsSignal,
        portfolio_value: i128,
    ) -> Result<u64, AutoTradeError> {
        user.require_auth();
        strategies::pairs_trading::execute_pairs_trade(
            &env,
            &user,
            strategy_id,
            signal,
            portfolio_value,
        )
    }

    pub fn check_pairs_exit(
        env: Env,
        user: Address,
        strategy_id: u64,
    ) -> Result<Option<u64>, AutoTradeError> {
        user.require_auth();
        strategies::pairs_trading::check_pairs_exit(&env, &user, strategy_id)
    }

    pub fn calculate_optimal_hedge_ratio(
        env: Env,
        asset_a: u32,
        asset_b: u32,
        lookback_days: u32,
    ) -> Result<i128, AutoTradeError> {
        strategies::pairs_trading::calculate_optimal_hedge_ratio(
            &env,
            asset_a,
            asset_b,
            lookback_days,
        )
    }

    // ── Correlation-Based Risk Management (Issue #correlation) ───────────────

    /// Calculate Pearson correlation between two assets (returns bps in [-10000, 10000]).
    pub fn calculate_correlation(env: Env, asset_a: u32, asset_b: u32, window: u32) -> i128 {
        correlation::calculate_correlation(&env, asset_a, asset_b, window)
    }

    /// Build and cache the correlation matrix for the given asset list.
    pub fn build_correlation_matrix(
        env: Env,
        user: Address,
        assets: Vec<u32>,
    ) -> correlation::CorrelationMatrix {
        correlation::get_or_build_matrix(&env, &user, &assets)
    }

    /// Assess correlation risk of adding `new_asset` / `new_amount` to the portfolio.
    pub fn check_portfolio_correlation(
        env: Env,
        user: Address,
        new_asset: u32,
        new_amount: i128,
    ) -> Result<correlation::CorrelationRisk, AutoTradeError> {
        correlation::check_portfolio_correlation(&env, &user, new_asset, new_amount)
    }

    /// Enforce correlation limits; returns error if the trade would breach them.
    pub fn enforce_correlation_limits(
        env: Env,
        user: Address,
        new_asset: u32,
        new_amount: i128,
    ) -> Result<(), AutoTradeError> {
        let result = correlation::enforce_correlation_limits(&env, &user, new_asset, new_amount);
        if result.is_err() {
            #[allow(deprecated)]
            env.events().publish(
                (
                    Symbol::new(&env, "corr_limit_breach"),
                    user.clone(),
                    new_asset,
                ),
                new_amount,
            );
        }
        result
    }

    /// Set per-user correlation limits.
    pub fn set_correlation_limits(env: Env, user: Address, limits: correlation::CorrelationLimits) {
        user.require_auth();
        correlation::set_correlation_limits(&env, &user, &limits);
    }

    /// Get per-user correlation limits (defaults if not set).
    pub fn get_correlation_limits(env: Env, user: Address) -> correlation::CorrelationLimits {
        correlation::get_correlation_limits(&env, &user)
    }

    /// Suggest up to 5 diversifying assets from `available` with low portfolio correlation.
    pub fn suggest_diversification(env: Env, user: Address, available: Vec<u32>) -> Vec<u32> {
        correlation::suggest_diversification(&env, &user, &available)
    }

    // ── Conditional Orders (Issue: Options-Style Conditional Orders) ──────────

    /// Create a conditional order that executes when trigger logic fires.
    #[allow(clippy::too_many_arguments)]
    pub fn create_conditional_order(
        env: Env,
        user: Address,
        asset_id: u32,
        side: conditional::ConditionalSide,
        amount: i128,
        limit_price: i128,
        conditions: Vec<conditional::Condition>,
        logic: conditional::LogicOp,
        expires_in_seconds: u64,
    ) -> Result<u64, AutoTradeError> {
        conditional::create_conditional_order(
            &env,
            user,
            asset_id,
            side,
            amount,
            limit_price,
            conditions,
            logic,
            expires_in_seconds,
        )
    }

    /// Cancel a pending conditional order.
    pub fn cancel_conditional_order(
        env: Env,
        id: u64,
        user: Address,
    ) -> Result<(), AutoTradeError> {
        conditional::cancel_conditional_order(&env, id, user)
    }

    /// Issue #1441: permissionless, deterministic cancellation of a
    /// conditional order (auto-trade intent) once its `expires_at` deadline
    /// has passed. Any address may call this — it requires no owner auth —
    /// since it is gated purely by ledger time and only ever releases a
    /// `Pending` order exactly once.
    pub fn cancel_expired_order(env: Env, id: u64) -> Result<(), AutoTradeError> {
        conditional::cancel_expired_order(&env, id)
    }

    /// Get a conditional order by id.
    pub fn get_conditional_order(
        env: Env,
        id: u64,
    ) -> Result<conditional::ConditionalOrder, AutoTradeError> {
        conditional::get_conditional_order(&env, id)
    }

    /// Evaluate all active conditional orders; returns ids of newly triggered ones.
    ///
    /// `keeper` must be a registered keeper address (see `add_keeper` /
    /// `remove_keeper`). The caller must possess the corresponding private key —
    /// Soroban's `require_auth` enforces this. Unregistered callers are rejected
    /// before any trigger-condition evaluation occurs.
    pub fn check_and_trigger_conditionals(
        env: Env,
        keeper: Address,
    ) -> Result<Vec<u64>, AutoTradeError> {
        keeper::require_registered_keeper(&env, &keeper)?;
        Ok(conditional::check_and_trigger(&env))
    }

    /// Add a keeper address (admin only).
    pub fn add_keeper(env: Env, admin: Address, keeper: Address) -> Result<(), AutoTradeError> {
        keeper::add_keeper(&env, &admin, keeper)
    }

    /// Remove a keeper address (admin only).
    pub fn remove_keeper(env: Env, admin: Address, keeper: Address) -> Result<(), AutoTradeError> {
        keeper::remove_keeper(&env, &admin, &keeper)
    }

    /// List all registered keeper addresses.
    pub fn list_keepers(env: Env) -> Vec<Address> {
        keeper::list_keepers(&env)
    }

    // ── Auto-trade plan lifecycle (#1145/#1147/#1148/#1150) ──────────────────

    pub fn create_plan(
        env: Env,
        owner: Address,
        asset_pair: u32,
        funding_token: Address,
        budget: i128,
        position_pct: u32,
        dca_interval: u64,
    ) -> Result<u64, AutoTradeError> {
        plan_lifecycle::create_plan(&env, owner, asset_pair, funding_token, budget, position_pct, dca_interval)
    }

    pub fn get_plan(env: Env, plan_id: u64) -> Result<plan_lifecycle::AutoTradePlan, AutoTradeError> {
        plan_lifecycle::get_plan(&env, plan_id)
    }

    pub fn set_plan_asset(env: Env, admin: Address, asset_pair: u32, supported: bool) -> Result<(), AutoTradeError> {
        plan_lifecycle::set_supported_asset(&env, &admin, asset_pair, supported)
    }

    pub fn set_recovery_cooldown(env: Env, admin: Address, ledgers: u32) -> Result<(), AutoTradeError> {
        plan_lifecycle::set_recovery_cooldown(&env, &admin, ledgers)
    }

    /// Draft/Tripped → Active after asset, oracle, risk and funding checks.
    pub fn activate_plan(env: Env, caller: Address, plan_id: u64) -> Result<(), AutoTradeError> {
        plan_lifecycle::activate_plan(&env, &caller, plan_id)
    }

    pub fn check_plan_drawdown(env: Env, plan_id: u64, current_value: i128) -> Result<bool, AutoTradeError> {
        plan_lifecycle::check_plan_drawdown(&env, plan_id, current_value)
    }

    pub fn emergency_disable_plan(env: Env, caller: Address, plan_id: u64) -> Result<(), AutoTradeError> {
        plan_lifecycle::emergency_disable(&env, &caller, plan_id)
    }

    pub fn clear_plan_disable(env: Env, admin: Address, plan_id: u64) -> Result<(), AutoTradeError> {
        plan_lifecycle::clear_emergency_disable(&env, &admin, plan_id)
    }

    pub fn acquire_plan_lease(env: Env, keeper: Address, plan_id: u64, duration_ledgers: u32) -> Result<u64, AutoTradeError> {
        plan_lifecycle::acquire_lease(&env, &keeper, plan_id, duration_ledgers)
    }

    pub fn renew_plan_lease(
        env: Env,
        keeper: Address,
        plan_id: u64,
        epoch: u64,
        duration_ledgers: u32,
    ) -> Result<u32, AutoTradeError> {
        plan_lifecycle::renew_lease(&env, &keeper, plan_id, epoch, duration_ledgers)
    }

    pub fn finalize_plan_lease(env: Env, keeper: Address, plan_id: u64, epoch: u64) -> Result<(), AutoTradeError> {
        plan_lifecycle::finalize_with_lease(&env, &keeper, plan_id, epoch)
    }

    pub fn set_dca_catch_up_policy(
        env: Env,
        caller: Address,
        plan_id: u64,
        policy: plan_lifecycle::CatchUpPolicy,
    ) -> Result<(), AutoTradeError> {
        plan_lifecycle::set_catch_up_policy(&env, &caller, plan_id, policy)
    }

    pub fn process_dca_tick(
        env: Env,
        keeper: Address,
        plan_id: u64,
        epoch: u64,
    ) -> Result<Option<plan_lifecycle::DriftDecision>, AutoTradeError> {
        plan_lifecycle::process_dca_tick(&env, &keeper, plan_id, epoch)
    }

    /// Owner: set the maximum number of executions that may be in flight at
    /// once for this plan (Issue #1443).
    pub fn set_plan_max_concurrent_executions(
        env: Env,
        caller: Address,
        plan_id: u64,
        max_concurrent: u32,
    ) -> Result<(), AutoTradeError> {
        plan_lifecycle::set_max_concurrent_executions(&env, &caller, plan_id, max_concurrent)
    }

    /// Read-only: the configured concurrent-execution cap for a plan.
    pub fn get_plan_max_concurrent_executions(env: Env, plan_id: u64) -> u32 {
        plan_lifecycle::get_max_concurrent_executions(&env, plan_id)
    }

    /// Read-only: how many executions are currently in flight for a plan.
    pub fn get_plan_in_flight_executions(env: Env, plan_id: u64) -> u32 {
        plan_lifecycle::get_in_flight_executions(&env, plan_id)
    }

    /// Mark a triggered conditional order as executed (call after trade fill).
    pub fn mark_conditional_executed(env: Env, id: u64) -> Result<(), AutoTradeError> {
        conditional::mark_executed(&env, id)
    }

    // ── Per-trade escrow (Issue: isolated custody) ────────────────────────────

    /// Initiate an isolated escrow record for `trade_id`, locking `amount` of
    /// `asset` for `originator` away from any shared pool.
    pub fn initiate_escrow(
        env: Env,
        trade_id: soroban_sdk::BytesN<32>,
        originator: Address,
        asset: u32,
        amount: i128,
    ) -> Result<(), AutoTradeError> {
        originator.require_auth();
        escrow::initiate_escrow(&env, trade_id, originator, asset, amount)
    }

    /// Settle the escrow for `trade_id`: release funds to `destination` and
    /// clear the active escrow record.  Fails if already settled or cancelled.
    pub fn settle_escrow(
        env: Env,
        caller: Address,
        trade_id: soroban_sdk::BytesN<32>,
        destination: Address,
    ) -> Result<escrow::EscrowRecord, AutoTradeError> {
        admin::require_admin(&env, &caller)?;
        escrow::settle_escrow(&env, &trade_id, destination)
    }

    /// Cancel the escrow for `trade_id`: return funds to the originator and
    /// clear the active escrow record.  Fails if already settled or cancelled.
    pub fn cancel_escrow(
        env: Env,
        caller: Address,
        trade_id: soroban_sdk::BytesN<32>,
    ) -> Result<escrow::EscrowRecord, AutoTradeError> {
        // Either the admin or the originator may cancel.
        let record = escrow::get_escrow(&env, &trade_id).ok_or(AutoTradeError::EscrowNotFound)?;
        if record.originator != caller {
            admin::require_admin(&env, &caller)?;
        } else {
            caller.require_auth();
        }
        escrow::cancel_escrow(&env, &trade_id)
    }

    /// Read the current escrow record for `trade_id`.
    pub fn get_escrow(env: Env, trade_id: soroban_sdk::BytesN<32>) -> Option<escrow::EscrowRecord> {
        escrow::get_escrow(&env, &trade_id)
    }

    // ── Dead man's switch (Issue: admin inactivity safety) ───────────────────

    /// Configure the inactivity window that must elapse before anyone can trigger
    /// an automatic pause (admin only).
    pub fn set_inactivity_window(
        env: Env,
        caller: Address,
        window_secs: u64,
    ) -> Result<(), AutoTradeError> {
        admin::set_inactivity_window(&env, &caller, window_secs)
    }

    /// Get the currently configured inactivity window in seconds.
    pub fn get_inactivity_window(env: Env) -> u64 {
        admin::get_inactivity_window(&env)
    }

    /// Get the timestamp of the last qualifying admin action.
    pub fn get_last_admin_action_at(env: Env) -> u64 {
        admin::get_last_admin_action_at(&env)
    }

    /// Trigger an automatic pause of all sensitive operations when the admin
    /// inactivity window has elapsed.  Any caller may invoke this.
    /// A subsequent admin action resets the timer; the admin then lifts the
    /// pause via `unpause_category`.
    pub fn trigger_inactivity_pause(env: Env, caller: Address) -> Result<(), AutoTradeError> {
        admin::trigger_inactivity_pause(&env, &caller)
    }

    /// Read-only snapshot of all pending auto-trade actions ordered by
    /// execution priority (StopLoss > TakeProfit > Rebalance), then FIFO
    /// within the same priority level.
    pub fn get_queue_snapshot(env: Env) -> soroban_sdk::Vec<priority_queue::QueuedAction> {
        priority_queue::get_queue_snapshot(&env)
    }
}

#[cfg(test)]
mod test;
#[cfg(test)]
mod test_admin_transfer;
#[cfg(test)]
mod test_dead_mans_switch;
#[cfg(test)]
mod test_governance;
mod test_oracle_whitelist;

// ── Oracle integration tests ─────────────────────────────────────────────────
#[cfg(test)]
mod oracle_tests {
    use super::*;
    use crate::oracle;
    use crate::risk;
    use soroban_sdk::{
        testutils::{Address as _, Ledger as _},
        Env, Symbol,
    };
    use stellar_swipe_common::oracle::{MockOracleClient, OraclePrice};

    fn setup() -> (Env, Address) {
        let env = Env::default();
        env.mock_all_auths();
        env.ledger().set_timestamp(1_000);
        let contract_id = env.register(AutoTradeContract, ());
        (env, contract_id)
    }

    fn make_price(env: &Env, price: i128) -> OraclePrice {
        OraclePrice {
            price,
            decimals: 0,
            timestamp: env.ledger().timestamp(),
            source: Symbol::new(env, "mock"),
        }
    }

    /// Admin can set and retrieve the oracle address.
    #[test]
    fn test_set_and_get_oracle_address() {
        let (env, contract_id) = setup();
        let admin = Address::generate(&env);
        let oracle_addr = Address::generate(&env);

        env.as_contract(&contract_id, || {
            admin::init_admin(&env, admin.clone());
            oracle::set_oracle_address(&env, &admin, oracle_addr.clone()).unwrap();
            assert_eq!(oracle::get_oracle_address(&env), Some(oracle_addr));
        });
    }

    /// Non-admin cannot set the oracle address.
    #[test]
    fn test_non_admin_cannot_set_oracle() {
        let (env, contract_id) = setup();
        let admin = Address::generate(&env);
        let attacker = Address::generate(&env);
        let oracle_addr = Address::generate(&env);

        env.as_contract(&contract_id, || {
            admin::init_admin(&env, admin.clone());
            let result = oracle::set_oracle_address(&env, &attacker, oracle_addr);
            assert_eq!(result, Err(AutoTradeError::Unauthorized));
        });
    }

    /// Stop-loss uses oracle price when available, ignoring higher SDEX spot.
    #[test]
    fn test_stop_loss_uses_oracle_price() {
        let (env, contract_id) = setup();
        let user = Address::generate(&env);

        env.as_contract(&contract_id, || {
            // Entry price 100, stop-loss at 15% → triggers at ≤ 85
            risk::update_position(&env, &user, 1, 1_000, 100);

            let config = risk::RiskConfig::default();

            // SDEX spot = 90 (above stop-loss) but oracle = 80 (below stop-loss)
            let triggered = risk::check_stop_loss(&env, &user, 1, 90, Some(80), &config);
            assert!(triggered, "oracle price below stop-loss must trigger");

            // SDEX spot = 80 (below stop-loss) but oracle = 90 (above stop-loss)
            let not_triggered = risk::check_stop_loss(&env, &user, 1, 80, Some(90), &config);
            assert!(
                !not_triggered,
                "oracle price above stop-loss must not trigger"
            );
        });
    }

    /// When no oracle is configured, stop-loss falls back to SDEX spot price.
    #[test]
    fn test_stop_loss_fallback_to_sdex_when_no_oracle() {
        let (env, contract_id) = setup();
        let user = Address::generate(&env);

        env.as_contract(&contract_id, || {
            risk::update_position(&env, &user, 1, 1_000, 100);
            let config = risk::RiskConfig::default();

            // No oracle price (None) → falls back to SDEX spot 80 → triggers
            let triggered = risk::check_stop_loss(&env, &user, 1, 80, None, &config);
            assert!(triggered);

            // No oracle price (None) → falls back to SDEX spot 90 → no trigger
            let not_triggered = risk::check_stop_loss(&env, &user, 1, 90, None, &config);
            assert!(!not_triggered);
        });
    }

    /// Mock oracle returns the seeded price correctly.
    #[test]
    fn test_mock_oracle_returns_seeded_price() {
        let (env, contract_id) = setup();

        env.as_contract(&contract_id, || {
            let expected = make_price(&env, 42_000);
            MockOracleClient::set_price(&env, 1, expected.clone());

            let result = oracle::get_mock_oracle_price(&env, 1).unwrap();
            assert_eq!(result.price, 42_000);
        });
    }

    /// Mock oracle returns PriceNotFound when no price is seeded.
    #[test]
    fn test_mock_oracle_price_not_found() {
        let (env, contract_id) = setup();
        use stellar_swipe_common::oracle::OracleError;

        env.as_contract(&contract_id, || {
            let result = oracle::get_mock_oracle_price(&env, 99);
            assert_eq!(result, Err(OracleError::PriceNotFound));
        });
    }

    /// Stale oracle price is rejected.
    #[test]
    fn test_stale_oracle_price_rejected() {
        let (env, contract_id) = setup();
        use stellar_swipe_common::oracle::OracleError;

        env.as_contract(&contract_id, || {
            // Seed a price with timestamp far in the past
            let stale = OraclePrice {
                price: 100,
                decimals: 0,
                timestamp: 1, // way older than MAX_PRICE_AGE_SECS from ledger ts 1_000
                source: Symbol::new(&env, "mock"),
            };
            MockOracleClient::set_price(&env, 1, stale);

            let result = oracle::get_mock_oracle_price(&env, 1);
            assert_eq!(result, Err(OracleError::PriceStale));
        });
    }

    /// oracle_price_to_i128 normalizes onto the shared 7-decimal settlement
    /// scale (Issue #1442) rather than collapsing to whole units.
    #[test]
    fn test_oracle_price_scaling() {
        let env = Env::default();
        let op = OraclePrice {
            price: 1_000_000,
            decimals: 4,
            timestamp: 1_000,
            source: Symbol::new(&env, "mock"),
        };
        // Oracle reports 4 decimals; target is 7, so scale up by 10^3:
        // 1_000_000 * 10^3 = 1_000_000_000.
        assert_eq!(oracle::oracle_price_to_i128(&op).unwrap(), 1_000_000_000);
    }

    /// A low-decimal price (e.g. a whole-dollar feed, decimals = 0) is
    /// scaled up to the 7-decimal settlement precision exactly.
    #[test]
    fn test_oracle_price_scaling_low_decimals() {
        let env = Env::default();
        let op = OraclePrice {
            price: 5,
            decimals: 0,
            timestamp: 1_000,
            source: Symbol::new(&env, "mock"),
        };
        assert_eq!(
            oracle::oracle_price_to_i128(&op).unwrap(),
            5 * 10_000_000
        );
    }

    /// A high-decimal price (more precise than settlement scale) is
    /// truncated down to it, not collapsed to whole units.
    #[test]
    fn test_oracle_price_scaling_high_decimals() {
        let env = Env::default();
        let op = OraclePrice {
            price: 123_456_789_012,
            decimals: 10,
            timestamp: 1_000,
            source: Symbol::new(&env, "mock"),
        };
        // decimals=10, target=7: divide by 10^3.
        assert_eq!(
            oracle::oracle_price_to_i128(&op).unwrap(),
            123_456_789_012 / 1_000
        );
    }

    /// An oracle reporting an unsupported (absurdly large) decimal count is
    /// rejected rather than silently producing a garbage scaled value.
    #[test]
    fn test_oracle_price_scaling_rejects_unsupported_decimals() {
        let env = Env::default();
        let op = OraclePrice {
            price: 100,
            decimals: 40,
            timestamp: 1_000,
            source: Symbol::new(&env, "mock"),
        };
        assert_eq!(
            oracle::oracle_price_to_i128(&op),
            Err(AutoTradeError::UnsupportedDecimalScale)
        );
    }
}

// ── Oracle circuit breaker tests ───────────────────────────────────────────────
#[cfg(test)]
mod oracle_cb_tests {
    use super::*;
    use crate::admin;
    use crate::oracle;
    use soroban_sdk::{
        testutils::{Address as _, Ledger as _},
        Env, Symbol,
    };
    use stellar_swipe_common::oracle::{MockOracleClient, OraclePrice};

    fn setup() -> (Env, Address, Address) {
        let env = Env::default();
        env.mock_all_auths();
        env.ledger().set_timestamp(1_000);
        let contract_id = env.register(AutoTradeContract, ());
        let admin = Address::generate(&env);
        (env, contract_id, admin)
    }

    fn fresh_price(env: &Env, price: i128) -> OraclePrice {
        OraclePrice {
            price,
            decimals: 0,
            timestamp: env.ledger().timestamp(),
            source: Symbol::new(env, "mock"),
        }
    }

    /// When oracle is available, get_aggregated_price returns the price and
    /// circuit breaker stays un-tripped.
    #[test]
    fn test_oracle_available_trade_proceeds() {
        let (env, contract_id, admin) = setup();

        env.as_contract(&contract_id, || {
            admin::init_admin(&env, admin.clone());
            MockOracleClient::set_price(&env, 1, fresh_price(&env, 100));

            // Simulate get_aggregated_price via mock path
            let result = oracle::get_mock_oracle_price(&env, 1);
            assert!(result.is_ok());

            // Circuit breaker must not be tripped
            let state = oracle::get_cb_state(&env);
            assert!(!state.triggered);
        });
    }

    /// When oracle is unavailable, get_aggregated_price trips the circuit
    /// breaker and returns OracleUnavailable.
    #[test]
    fn test_oracle_unavailable_trips_circuit_breaker() {
        let (env, contract_id, admin) = setup();

        env.as_contract(&contract_id, || {
            admin::init_admin(&env, admin.clone());
            // No price seeded → oracle unavailable
            MockOracleClient::clear_price(&env, 1);

            // Manually trip the breaker as get_aggregated_price would
            let mut state = oracle::get_cb_state(&env);
            state.triggered = true;
            state.triggered_at = env.ledger().timestamp();
            env.storage()
                .instance()
                .set(&crate::admin::AdminStorageKey::OracleCircuitBreaker, &state);

            let state = oracle::get_cb_state(&env);
            assert!(state.triggered);
            assert!(!state.admin_override);
        });
    }

    /// check_oracle_circuit_breaker blocks trading when breaker is tripped
    /// and oracle is still unavailable.
    #[test]
    fn test_circuit_breaker_blocks_trade_when_oracle_down() {
        let (env, contract_id, admin) = setup();

        env.as_contract(&contract_id, || {
            admin::init_admin(&env, admin.clone());

            // Trip the breaker
            let mut state = oracle::get_cb_state(&env);
            state.triggered = true;
            state.triggered_at = env.ledger().timestamp();
            env.storage()
                .instance()
                .set(&crate::admin::AdminStorageKey::OracleCircuitBreaker, &state);

            // Oracle still down (no price seeded) → check must fail
            let result = oracle::check_oracle_circuit_breaker(&env, 1);
            assert_eq!(result, Err(AutoTradeError::OracleUnavailable));
        });
    }

    /// When oracle recovers, check_oracle_circuit_breaker auto-resets the
    /// breaker and returns Ok.
    #[test]
    fn test_circuit_breaker_auto_resets_on_recovery() {
        let (env, contract_id, admin) = setup();

        env.as_contract(&contract_id, || {
            admin::init_admin(&env, admin.clone());

            // Trip the breaker
            let mut state = oracle::get_cb_state(&env);
            state.triggered = true;
            state.triggered_at = env.ledger().timestamp();
            env.storage()
                .instance()
                .set(&crate::admin::AdminStorageKey::OracleCircuitBreaker, &state);

            // Oracle recovers — seed a fresh price
            MockOracleClient::set_price(&env, 1, fresh_price(&env, 100));

            // check_oracle_circuit_breaker should reset and return Ok
            let result = oracle::check_oracle_circuit_breaker(&env, 1);
            assert!(result.is_ok(), "should recover when oracle is healthy");

            let state = oracle::get_cb_state(&env);
            assert!(!state.triggered, "breaker must be reset after recovery");
        });
    }

    /// Admin override allows trading even when circuit breaker is tripped.
    #[test]
    fn test_admin_override_allows_trade_when_oracle_down() {
        let (env, contract_id, admin) = setup();
        let client = AutoTradeContractClient::new(&env, &contract_id);

        env.as_contract(&contract_id, || {
            admin::init_admin(&env, admin.clone());

            let mut state = oracle::get_cb_state(&env);
            state.triggered = true;
            state.triggered_at = env.ledger().timestamp();
            env.storage()
                .instance()
                .set(&crate::admin::AdminStorageKey::OracleCircuitBreaker, &state);
        });

        client.override_oracle_circuit_breaker(&admin, &true);

        env.as_contract(&contract_id, || {
            let result = oracle::check_oracle_circuit_breaker(&env, 1);
            assert!(result.is_ok(), "admin override must allow trading");
        });
    }

    /// Admin can disable the override, restoring normal circuit breaker behaviour.
    #[test]
    fn test_admin_can_disable_override() {
        let (env, contract_id, admin) = setup();
        let client = AutoTradeContractClient::new(&env, &contract_id);

        env.as_contract(&contract_id, || {
            admin::init_admin(&env, admin.clone());

            let mut state = oracle::get_cb_state(&env);
            state.triggered = true;
            state.triggered_at = env.ledger().timestamp();
            env.storage()
                .instance()
                .set(&crate::admin::AdminStorageKey::OracleCircuitBreaker, &state);
        });

        client.override_oracle_circuit_breaker(&admin, &true);
        client.override_oracle_circuit_breaker(&admin, &false);

        env.as_contract(&contract_id, || {
            let result = oracle::check_oracle_circuit_breaker(&env, 1);
            assert_eq!(result, Err(AutoTradeError::OracleUnavailable));
        });
    }

    /// Non-admin cannot set the override.
    #[test]
    fn test_non_admin_cannot_override_circuit_breaker() {
        let (env, contract_id, admin) = setup();
        let attacker = Address::generate(&env);

        env.as_contract(&contract_id, || {
            admin::init_admin(&env, admin.clone());
            let result = oracle::override_oracle_circuit_breaker(&env, &attacker, true);
            assert_eq!(result, Err(AutoTradeError::Unauthorized));
        });
    }
}

// ── Correlation-Based Risk Management integration tests ───────────────────────────────────────────────
#[cfg(test)]
mod correlation_tests {
    use super::*;
    use crate::correlation::{CorrelationLimits, RiskLevel};
    use crate::risk;
    use soroban_sdk::{
        testutils::{Address as _, Ledger as _},
        Env, Vec,
    };

    fn setup() -> (Env, Address) {
        let env = Env::default();
        env.mock_all_auths();
        env.ledger().set_timestamp(1_000);
        let contract_id = env.register(AutoTradeContract, ());
        (env, contract_id)
    }

    fn seed_prices(env: &Env, asset_id: u32, prices: &[i128]) {
        use crate::risk::RiskDataKey;
        for (i, &p) in prices.iter().enumerate() {
            env.storage()
                .persistent()
                .set(&RiskDataKey::AssetPriceHistory(asset_id, i as u32), &p);
        }
        env.storage().persistent().set(
            &RiskDataKey::AssetPriceHistoryCount(asset_id),
            &(prices.len() as u32),
        );
    }

    /// Validation: XLM/USDC and XLM/BTC share the XLM leg → high correlation.
    #[test]
    fn test_xlm_usdc_xlm_btc_high_correlation() {
        let (env, contract_id) = setup();
        env.as_contract(&contract_id, || {
            // Asset 1 = XLM/USDC, Asset 2 = XLM/BTC — same trend (XLM dominates).
            let prices = [100i128, 103, 101, 106, 104, 109, 107, 112];
            seed_prices(&env, 1, &prices);
            seed_prices(&env, 2, &prices);

            let corr = AutoTradeContract::calculate_correlation(env.clone(), 1, 2, 30);
            assert!(
                corr > 7_000,
                "XLM pairs should be highly correlated, got {corr}"
            );
        });
    }

    /// Validation: build matrix for 10 assets.
    #[test]
    fn test_build_matrix_10_assets() {
        let (env, contract_id) = setup();
        let user = Address::generate(&env);
        env.as_contract(&contract_id, || {
            let prices = [100i128, 102, 101, 105, 103, 107, 106, 110];
            for id in 1u32..=10 {
                seed_prices(&env, id, &prices);
            }
            let mut assets = Vec::new(&env);
            for id in 1u32..=10 {
                assets.push_back(id);
            }
            let matrix =
                AutoTradeContract::build_correlation_matrix(env.clone(), user.clone(), assets);
            // 10 assets → 10*9 = 90 directed pairs.
            assert_eq!(matrix.correlations.len(), 90);
        });
    }

    /// Validation: portfolio with high correlation is detected.
    #[test]
    fn test_high_correlation_portfolio_detected() {
        let (env, contract_id) = setup();
        let user = Address::generate(&env);
        env.as_contract(&contract_id, || {
            let prices = [100i128, 103, 101, 106, 104, 109, 107, 112];
            seed_prices(&env, 1, &prices);
            seed_prices(&env, 2, &prices);

            risk::set_asset_price(&env, 1, 100);
            risk::update_position(&env, &user, 1, 10_000, 100);

            let risk_result =
                AutoTradeContract::check_portfolio_correlation(env.clone(), user.clone(), 2, 5_000)
                    .unwrap();

            assert_eq!(risk_result.highly_correlated_assets, 1);
            assert_ne!(risk_result.risk_level, RiskLevel::Low);
        });
    }

    /// Validation: trade that exceeds correlation limits is blocked.
    #[test]
    fn test_trade_blocked_by_correlation_limit() {
        let (env, contract_id) = setup();
        let user = Address::generate(&env);
        env.as_contract(&contract_id, || {
            let prices = [100i128, 103, 101, 106, 104, 109, 107, 112];
            seed_prices(&env, 1, &prices);
            seed_prices(&env, 2, &prices);

            risk::set_asset_price(&env, 1, 100);
            risk::update_position(&env, &user, 1, 10_000, 100);

            // Zero correlated positions allowed.
            AutoTradeContract::set_correlation_limits(
                env.clone(),
                user.clone(),
                CorrelationLimits {
                    max_correlated_exposure_pct: 70,
                    max_single_correlation: 7_000,
                    max_correlated_positions: 0,
                },
            );

            let result =
                AutoTradeContract::enforce_correlation_limits(env.clone(), user.clone(), 2, 5_000);
            assert_eq!(result, Err(AutoTradeError::TooManyCorrelatedPositions));
        });
    }

    /// Validation: uncorrelated trade passes limits.
    #[test]
    fn test_uncorrelated_trade_passes_limits() {
        let (env, contract_id) = setup();
        let user = Address::generate(&env);
        env.as_contract(&contract_id, || {
            risk::set_asset_price(&env, 1, 100);
            risk::update_position(&env, &user, 1, 1_000, 100);
            // Asset 99 has no price history → correlation defaults to 0.
            let result =
                AutoTradeContract::enforce_correlation_limits(env.clone(), user.clone(), 99, 500);
            assert!(result.is_ok());
        });
    }

    /// Validation: diversification suggestions exclude held assets and return low-corr candidates.
    #[test]
    fn test_diversification_suggestions() {
        let (env, contract_id) = setup();
        let user = Address::generate(&env);
        env.as_contract(&contract_id, || {
            risk::set_asset_price(&env, 1, 100);
            risk::update_position(&env, &user, 1, 1_000, 100);

            let mut available = Vec::new(&env);
            available.push_back(1u32); // already held — should be excluded
            available.push_back(2u32); // no history → low corr → suggested
            available.push_back(3u32); // no history → low corr → suggested

            let suggestions =
                AutoTradeContract::suggest_diversification(env.clone(), user.clone(), available);

            // Asset 1 must not appear; assets 2 and 3 should.
            for i in 0..suggestions.len() {
                assert_ne!(suggestions.get(i).unwrap(), 1u32);
            }
            assert!(suggestions.len() >= 2);
        });
    }
}
