//! Deterministic multi-hop oracle path selection (#1411) and Chainlink-style
//! price feed integration interface (#1583).
//!
//! When multiple route candidates exist between a source asset and a target
//! asset, the selection must be deterministic regardless of the order in which
//! candidates were discovered or stored. This module defines path ranking with
//! documented stable tie-breaks and enforces explicit hop and work limits so
//! that evaluation is always bounded.
//!
//! ## Path ranking
//!
//! Candidates are ranked in order of:
//!
//! 1. **Fewest hops** (ascending) — shorter paths incur less slippage and
//!    execution cost.
//! 2. **Best output quote** (descending) — among equally short paths, the one
//!    that produces the most output tokens is preferred.
//! 3. **Lexicographic hop sequence** (ascending) — when hops and quotes are
//!    equal, the path whose string of pool IDs comes first in byte order wins.
//!    This is the stable tie-break: it is deterministic regardless of the input
//!    ordering.
//!
//! The tie-break on lexicographic hop sequence means that two callers who
//! present the same set of candidates in different orders always select the
//! same route.
//!
//! ## Hop and work limits
//!
//! [`MAX_ORACLE_HOPS`] caps the number of hops in any single candidate. Any
//! candidate with more hops is silently skipped during evaluation.
//!
//! [`MAX_ORACLE_CANDIDATES`] caps the number of candidates evaluated per call.
//! Candidates beyond this limit are silently skipped. This prevents unbounded
//! work when a caller supplies a large candidate set.
//!
//! ## What done looks like (#1411)
//!
//! * Path ranking has documented stable tie-breaks.
//! * Candidate evaluation is bounded by an explicit hop and work limit.
//! * Permutation tests produce the same route and quote.
//!
//! ## Price feed integration (#1583)
//!
//! [`PriceOracle`] defines the Chainlink-style interface used for risk checks,
//! liquidations, and TWAP validation. [`OracleConfig`] stores the admin-
//! configurable oracle address and the tolerance band used to validate swap
//! prices against the oracle quote.

/// Maximum number of hops in a single oracle route candidate.
///
/// A candidate with more hops than this is skipped during evaluation.
pub const MAX_ORACLE_HOPS: usize = 5;

/// Maximum number of candidates evaluated per [`select_oracle_path`] call.
///
/// Candidates beyond this index are silently skipped. Callers that supply
/// more candidates must pre-filter them to this limit.
pub const MAX_ORACLE_CANDIDATES: usize = 128;

/// A single hop in an oracle route, identified by an opaque pool/feed ID.
///
/// The ID is a 32-byte opaque identifier (e.g. a pool address hash or a
/// price-feed key). Two hops with the same ID are considered identical.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OracleHop {
    /// Opaque 32-byte pool or feed identifier.
    pub pool_id: [u8; 32],
}

impl OracleHop {
    /// Creates a hop from a 32-byte pool identifier.
    pub fn new(pool_id: [u8; 32]) -> Self {
        Self { pool_id }
    }
}

/// A candidate oracle route from a source asset to a target asset.
///
/// A route is an ordered sequence of [`OracleHop`]s. The quote is the
/// expected output amount in the target asset's base unit (e.g. the smallest
/// divisible unit). A higher quote means the path delivers more output for
/// the same input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OracleRoute {
    /// Ordered sequence of hops from source to target.
    pub hops: Vec<OracleHop>,
    /// Expected output amount for a canonical unit of the source asset.
    ///
    /// A value of `0` means the route produces no output (effectively
    /// unusable), but it is not a structural error. Routes with quote 0 are
    /// ranked last among same-hop-count paths.
    pub quote: u128,
}

impl OracleRoute {
    /// Creates a route with explicit hops and a pre-computed quote.
    pub fn new(hops: Vec<OracleHop>, quote: u128) -> Self {
        Self { hops, quote }
    }

    /// Returns the number of hops in this route.
    pub fn hop_count(&self) -> usize {
        self.hops.len()
    }

    /// Computes the stable sort key used to rank this route among candidates.
    ///
    /// The key is a tuple `(hop_count, inverted_quote, hop_sequence)` where:
    /// - `hop_count` sorts ascending (fewer hops first).
    /// - `inverted_quote` is `u128::MAX - quote`, so descending quote order
    ///   maps to ascending key order (enabling a single `sort` direction).
    /// - `hop_sequence` is the concatenated `pool_id` bytes, used as the
    ///   lexicographic tie-break.
    ///
    /// Because tuples are compared lexicographically, sorting by this key in
    /// ascending order implements the full three-level ranking.
    pub fn sort_key(&self) -> (usize, u128, Vec<u8>) {
        let hop_count = self.hop_count();
        let inverted_quote = u128::MAX - self.quote;
        let hop_sequence: Vec<u8> = self.hops.iter().flat_map(|h| h.pool_id).collect();
        (hop_count, inverted_quote, hop_sequence)
    }
}

/// Errors returned by [`select_oracle_path`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OraclePathError {
    /// No candidate passed the hop-count and work-limit filters.
    NoCandidates,
    /// Every candidate exceeds the [`MAX_ORACLE_HOPS`] limit.
    AllCandidatesExceedHopLimit,
}

/// Selects the best oracle route from `candidates`.
///
/// Candidates are filtered to those with at most [`MAX_ORACLE_HOPS`] hops and
/// the first [`MAX_ORACLE_CANDIDATES`] entries. The surviving candidates are
/// ranked by the three-level sort key (see [`OracleRoute::sort_key`]) and the
/// top-ranked candidate is returned.
///
/// The selection is deterministic: for any fixed set of candidates, the same
/// route is always returned regardless of the order in which the candidates
/// were supplied to this function.
///
/// Returns:
/// - `Ok(&OracleRoute)` — the best route.
/// - `Err(OraclePathError::NoCandidates)` — the slice is empty after applying
///   the work limit.
/// - `Err(OraclePathError::AllCandidatesExceedHopLimit)` — all candidates were
///   filtered out by the hop limit.
pub fn select_oracle_path(candidates: &[OracleRoute]) -> Result<&OracleRoute, OraclePathError> {
    if candidates.is_empty() {
        return Err(OraclePathError::NoCandidates);
    }

    // Apply work limit: consider at most MAX_ORACLE_CANDIDATES entries.
    let work_set = &candidates[..candidates.len().min(MAX_ORACLE_CANDIDATES)];

    // Filter out routes that exceed the hop limit.
    let eligible: Vec<&OracleRoute> = work_set
        .iter()
        .filter(|r| r.hop_count() <= MAX_ORACLE_HOPS && r.hop_count() > 0)
        .collect();

    if eligible.is_empty() {
        return Err(OraclePathError::AllCandidatesExceedHopLimit);
    }

    // Select the route with the smallest sort key (see OracleRoute::sort_key).
    // Using min_by_key gives us a deterministic single-pass selection without
    // requiring allocation of sorted indices.
    let best = eligible
        .into_iter()
        .min_by_key(|r| r.sort_key())
        .expect("eligible is non-empty");

    Ok(best)
}

/// Selects the best oracle path from `candidates`, consuming ownership and
/// returning the winning route by value.
///
/// Semantics are identical to [`select_oracle_path`], but ownership is
/// transferred so the caller does not need to manage lifetimes.
pub fn select_oracle_path_owned(
    mut candidates: Vec<OracleRoute>,
) -> Result<OracleRoute, OraclePathError> {
    if candidates.is_empty() {
        return Err(OraclePathError::NoCandidates);
    }

    // Apply work limit.
    candidates.truncate(MAX_ORACLE_CANDIDATES);

    // Filter out routes that exceed the hop limit or are empty.
    candidates.retain(|r| r.hop_count() > 0 && r.hop_count() <= MAX_ORACLE_HOPS);

    if candidates.is_empty() {
        return Err(OraclePathError::AllCandidatesExceedHopLimit);
    }

    // Sort ascending by sort key to place the best route at index 0.
    candidates.sort_by_key(|r| r.sort_key());

    Ok(candidates.remove(0))
}

// ─── Chainlink-style price feed interface (#1583) ─────────────────────────────

/// Basis-point denominator used for tolerance band arithmetic.
pub const BPS_DENOMINATOR: u128 = 10_000;

/// A price quote returned by a [`PriceOracle`].
///
/// `price` is expressed in the oracle's base unit for the requested asset and
/// `decimals` describes the number of decimal places used to scale it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PriceQuote {
    /// Price of the asset in the oracle's base unit.
    pub price: u128,
    /// Number of decimals the price is scaled by.
    pub decimals: u32,
}

impl PriceQuote {
    /// Creates a new price quote.
    pub fn new(price: u128, decimals: u32) -> Self {
        Self { price, decimals }
    }
}

/// Errors returned by [`PriceOracle::get_price`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OracleError {
    /// The oracle has no feed configured for the requested asset.
    AssetNotSupported,
    /// The oracle returned a stale or otherwise invalid price.
    StalePrice,
    /// The oracle is not configured.
    OracleNotConfigured,
}

/// Chainlink-style price feed interface.
///
/// Implementations wrap an external oracle contract and expose a single
/// `get_price(asset)` entry point used by risk checks, liquidations, and TWAP
/// validation.
pub trait PriceOracle {
    /// Returns the current price quote for `asset`.
    fn get_price(&self, asset: &[u8; 32]) -> Result<PriceQuote, OracleError>;
}

/// Admin-configurable oracle integration settings stored in contract storage.
///
/// `oracle_address` is the address of the external price feed contract and
/// `tolerance_bps` is the maximum allowed deviation (in basis points) between
/// a swap's execution price and the oracle quote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OracleConfig {
    /// Address of the configured oracle contract, if any.
    pub oracle_address: Option<[u8; 32]>,
    /// Tolerance band in basis points (1 bps = 0.01%).
    pub tolerance_bps: u32,
}

impl OracleConfig {
    /// Creates a disabled oracle configuration with the given tolerance band.
    pub fn new(tolerance_bps: u32) -> Self {
        Self {
            oracle_address: None,
            tolerance_bps,
        }
    }

    /// Returns `true` when an oracle address has been configured.
    pub fn is_enabled(&self) -> bool {
        self.oracle_address.is_some()
    }

    /// Sets the oracle address (admin action).
    pub fn set_oracle_address(&mut self, address: [u8; 32]) {
        self.oracle_address = Some(address);
    }

    /// Clears the oracle address, disabling oracle validation.
    pub fn clear_oracle_address(&mut self) {
        self.oracle_address = None;
    }

    /// Returns the configured oracle address, if any.
    pub fn oracle_address(&self) -> Option<[u8; 32]> {
        self.oracle_address
    }

    /// Sets the tolerance band in basis points (admin action).
    pub fn set_tolerance_bps(&mut self, tolerance_bps: u32) {
        self.tolerance_bps = tolerance_bps;
    }
}

/// Errors returned by [`validate_price_against_oracle`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PriceValidationError {
    /// The oracle is not configured, so validation cannot be performed.
    OracleNotConfigured,
    /// The oracle failed to return a price for the asset.
    OracleError(OracleError),
    /// The swap price deviates from the oracle price beyond the tolerance band.
    PriceOutOfTolerance,
}

/// Validates `swap_price` against the oracle quote for `asset` within the
/// configured tolerance band.
///
/// Returns `Ok(())` when the oracle is not configured (validation is optional)
/// or when the deviation is within `config.tolerance_bps`. Otherwise returns
/// the corresponding [`PriceValidationError`].
pub fn validate_price_against_oracle<O: PriceOracle>(
    oracle: &O,
    config: &OracleConfig,
    asset: &[u8; 32],
    swap_price: u128,
) -> Result<(), PriceValidationError> {
    if !config.is_enabled() {
        // Oracle validation is optional; skip when no oracle is configured.
        return Ok(());
    }

    let quote = oracle
        .get_price(asset)
        .map_err(PriceValidationError::OracleError)?;

    let oracle_price = quote.price;
    if oracle_price == 0 {
        return Err(PriceValidationError::OracleError(OracleError::StalePrice));
    }

    let diff = if swap_price >= oracle_price {
        swap_price - oracle_price
    } else {
        oracle_price - swap_price
    };

    // diff / oracle_price <= tolerance_bps / BPS_DENOMINATOR
    // => diff * BPS_DENOMINATOR <= oracle_price * tolerance_bps
    let lhs = diff.saturating_mul(BPS_DENOMINATOR);
    let rhs = oracle_price.saturating_mul(config.tolerance_bps as u128);

    if lhs > rhs {
        return Err(PriceValidationError::PriceOutOfTolerance);
    }

    Ok(())
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(n: u8) -> OracleHop {
        OracleHop::new([n; 32])
    }

    /// Mock oracle contract used to verify the price feed integration.
    struct MockOracle {
        price: u128,
        decimals: u32,
        supported: bool,
    }

    impl MockOracle {
        fn new(price: u128) -> Self {
            Self {
                price,
                decimals: 8,
                supported: true,
            }
        }
    }

    impl PriceOracle for MockOracle {
        fn get_price(&self, _asset: &[u8; 32]) -> Result<PriceQuote, OracleError> {
            if !self.supported {
                return Err(OracleError::AssetNotSupported);
            }
            Ok(PriceQuote::new(self.price, self.decimals))
        }
    }

    #[test]
    fn oracle_config_admin_setters() {
        let mut cfg = OracleConfig::new(50);
        assert!(!cfg.is_enabled());
        assert_eq!(cfg.oracle_address(), None);

        cfg.set_oracle_address([7u8; 32]);
        assert!(cfg.is_enabled());
        assert_eq!(cfg.oracle_address(), Some([7u8; 32]));

        cfg.set_tolerance_bps(100);
        assert_eq!(cfg.tolerance_bps, 100);

        cfg.clear_oracle_address();
        assert!(!cfg.is_enabled());
    }

    #[test]
    fn swap_price_within_tolerance_passes() {
        let oracle = MockOracle::new(10_000);
        let mut cfg = OracleConfig::new(100); // 1% tolerance
        cfg.set_oracle_address([1u8; 32]);
        let asset = [9u8; 32];

        // Exactly at the oracle price.
        assert_eq!(
            validate_price_against_oracle(&oracle, &cfg, &asset, 10_000),
            Ok(())
        );
        // Within the 1% band (10_100 is exactly 1% above).
        assert_eq!(
            validate_price_against_oracle(&oracle, &cfg, &asset, 10_100),
            Ok(())
        );
        // Within the band below.
        assert_eq!(
            validate_price_against_oracle(&oracle, &cfg, &asset, 9_900),
            Ok(())
        );
    }

    #[test]
    fn swap_price_outside_tolerance_rejected() {
        let oracle = MockOracle::new(10_000);
        let mut cfg = OracleConfig::new(100); // 1% tolerance
        cfg.set_oracle_address([1u8; 32]);
        let asset = [9u8; 32];

        assert_eq!(
            validate_price_against_oracle(&oracle, &cfg, &asset, 10_101),
            Err(PriceValidationError::PriceOutOfTolerance)
        );
        assert_eq!(
            validate_price_against_oracle(&oracle, &cfg, &asset, 9_899),
            Err(PriceValidationError::PriceOutOfTolerance)
        );
    }

    #[test]
    fn validation_skipped_when_oracle_not_configured() {
        let oracle = MockOracle::new(10_000);
        let cfg = OracleConfig::new(100);
        let asset = [9u8; 32];

        // No oracle address configured: validation is optional and passes.
        assert_eq!(
            validate_price_against_oracle(&oracle, &cfg, &asset, 1),
            Ok(())
        );
    }

    #[test]
    fn oracle_error_propagates() {
        let oracle = MockOracle {
            price: 0,
            decimals: 8,
            supported: false,
        };
        let mut cfg = OracleConfig::new(100);
        cfg.set_oracle_address([1u8; 32]);
        let asset = [9u8; 32];

        assert_eq!(
            validate_price_against_oracle(&oracle, &cfg, &asset, 10_000),
            Err(PriceValidationError::OracleError(
                OracleError::AssetNotSupported
            ))
        );
    }

    #[test]
    fn zero_oracle_price_is_rejected() {
        let oracle = MockOracle::new(0);
        let mut cfg = OracleConfig::new(100);
        cfg.set_oracle_address([1u8; 32]);
        let asset = [9u8; 32];

        assert_eq!(
            validate_price_against_oracle(&oracle, &cfg, &asset, 10_000),
            Err(PriceValidationError::OracleError(OracleError::StalePrice))
        );
    }

    #[test]
    fn select_prefers_fewest_hops() {
        let short = OracleRoute::new(vec![pool(1)], 100);
        let long = OracleRoute::new(vec![pool(1), pool(2)], 1_000);
        let candidates = vec![long, short.clone()];
        assert_eq!(select_oracle_path(&candidates), Ok(&short));
    }
}
