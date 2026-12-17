//! Governance-token staking fee discount tiers (issue #1545).

/// Staked amount thresholds and matching fee discounts in basis points.
/// Higher tiers unlock progressively lower swap fees.
pub const TIER_1_MIN: i128 = 100;
pub const TIER_1_DISCOUNT_BPS: u32 = 1_000; // 10%
pub const TIER_2_MIN: i128 = 1_000;
pub const TIER_2_DISCOUNT_BPS: u32 = 2_500; // 25%
pub const TIER_3_MIN: i128 = 10_000;
pub const TIER_3_DISCOUNT_BPS: u32 = 5_000; // 50%
pub const TIER_4_MIN: i128 = 100_000;
pub const TIER_4_DISCOUNT_BPS: u32 = 7_500; // 75%

/// Discount in basis points applying to the swap fee for a staked balance.
pub fn fee_discount_bps(staked: i128) -> u32 {
    match staked {
        s if s >= TIER_4_MIN => TIER_4_DISCOUNT_BPS,
        s if s >= TIER_3_MIN => TIER_3_DISCOUNT_BPS,
        s if s >= TIER_2_MIN => TIER_2_DISCOUNT_BPS,
        s if s >= TIER_1_MIN => TIER_1_DISCOUNT_BPS,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tier_applies_once_threshold_is_met() {
        assert_eq!(fee_discount_bps(0), 0);
        assert_eq!(fee_discount_bps(TIER_1_MIN - 1), 0);
        assert_eq!(fee_discount_bps(TIER_1_MIN), TIER_1_DISCOUNT_BPS);
        assert_eq!(fee_discount_bps(TIER_2_MIN - 1), TIER_1_DISCOUNT_BPS);
        assert_eq!(fee_discount_bps(TIER_2_MIN), TIER_2_DISCOUNT_BPS);
        assert_eq!(fee_discount_bps(TIER_3_MIN - 1), TIER_2_DISCOUNT_BPS);
        assert_eq!(fee_discount_bps(TIER_3_MIN), TIER_3_DISCOUNT_BPS);
        assert_eq!(fee_discount_bps(TIER_4_MIN - 1), TIER_3_DISCOUNT_BPS);
        assert_eq!(fee_discount_bps(TIER_4_MIN), TIER_4_DISCOUNT_BPS);
    }
}
