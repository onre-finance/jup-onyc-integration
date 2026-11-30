//! Building blocks of the Prop AMM hard wall, for callers that keep their own
//! pressure state: the modular Prop AMM (`take_offer`), whose tracker has both buy
//! and sell directions.
//!
//! [`effective_volume`] uses **fixed epoch boundaries**, the modular rule. The legacy
//! Prop AMM (`open_swap_sell`) keeps trade-anchored epochs:
//! [`crate::sell::apply_hard_wall_liquidity_factor_at_time`] and
//! [`crate::sell::preview_effective_sell_volume`] implement those for the sell-only
//! [`crate::DampeningState`]. The wall and haircut functions here are common to both.
use crate::hard_wall_math;
use crate::{sell, PricingError};
use core::num::NonZeroU64;

/// Fixed-point scale of utilizations and haircuts: `1e12` = 100%.
pub use crate::hard_wall_math::HARD_WALL_SCALE;

/// Directional pressure that prices a modular Prop AMM trade: the decayed
/// previous-epoch net, plus the current net while the stored epoch is still running,
/// plus the incoming trade.
///
/// Epoch boundaries are fixed multiples of `epoch_duration` from `epoch_start`:
/// - inside the stored epoch, `prev_net` decays linearly from the epoch start;
/// - in the epoch after it, `current_net` is the previous net and decays from that
///   scheduled boundary, whether or not a trade has rolled the stored state yet;
/// - before `epoch_start`, with no stored epoch (`epoch_start == 0`), or after two or
///   more epochs, only the incoming trade counts.
///
/// Errors on a zero `epoch_duration` and on overflow of the sum.
pub fn effective_volume(
    epoch_start: u64,
    epoch_duration: u64,
    time: u64,
    prev_net: u128,
    current_net: u128,
    incoming: u128,
) -> Result<u128, PricingError> {
    sell::effective_volume(
        epoch_start,
        epoch_duration,
        time,
        prev_net,
        current_net,
        incoming,
    )
}

/// Dynamic wall `W = L / (1 + sensitivity × V / L)`, at least 1.
///
/// `liquidity` is the balance that pays the trade, `effective_volume` the pressure
/// from [`effective_volume`], `wall_sensitivity_scaled` has scale 10_000.
pub fn wall_position(
    liquidity: u64,
    effective_volume: u128,
    wall_sensitivity_scaled: u32,
) -> Result<u64, PricingError> {
    let liquidity = NonZeroU64::new(liquidity).ok_or(PricingError::ZeroLiquidity)?;
    hard_wall_math::dynamic_wall_position(liquidity, effective_volume, wall_sensitivity_scaled)
        .map(NonZeroU64::get)
}

/// Curve haircut `peg_haircut × utilization^exponent`, scaled by [`HARD_WALL_SCALE`].
///
/// A zero utilization gives the peg haircut for a zero exponent and none otherwise.
/// Far above full utilization the result saturates to `u128::MAX`; treat any value
/// of [`HARD_WALL_SCALE`] or more as a 100% haircut.
pub fn curve_haircut_scaled(
    utilization_scaled: u128,
    curve_peg_haircut_bps: u16,
    curve_exponent_scaled: u32,
) -> Result<u128, PricingError> {
    hard_wall_math::curve_haircut_scaled(
        utilization_scaled,
        curve_peg_haircut_bps,
        curve_exponent_scaled,
    )
}

/// Cadence-wave target haircut for a utilization and a wave amplitude, scaled by
/// [`HARD_WALL_SCALE`] and capped at 100% for any amplitude. Zero utilization gives 0.
pub fn cadence_haircut_scaled(
    utilization_scaled: u128,
    wave_y_scaled: u128,
) -> Result<u128, PricingError> {
    sell::cadence_haircut_scaled(utilization_scaled, wave_y_scaled)
}
