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
use core::num::{NonZeroU32, NonZeroU64};

/// Fixed-point scale of utilizations and haircuts: `1e12` = 100%.
pub use crate::hard_wall_math::HARD_WALL_SCALE;

/// Scale of the cadence ramp and of `cadence_u0_max_scaled`: 10_000 = 1.0.
const CADENCE_SCALE: u128 = 10_000;
/// Largest `cadence_u0_max_scaled`: the wave starts at full utilization.
const MAX_CADENCE_U0_MAX_SCALED: u32 = 10_000;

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

/// Start shift `u0 = u0_max × ramp` of the cadence wave, scaled by [`HARD_WALL_SCALE`]:
/// the utilization the wave starts from. `ramp = min(trade_count, threshold) / threshold`
/// is the floored, scale-10_000 ramp of the wave amplitude.
///
/// `cadence_u0_max_scaled` has scale 10_000 (10_000 = utilization 1.0) and is a
/// utilization, not basis points of haircut. `trade_count` is the prior trades of the
/// priced direction in the current epoch, zero outside it. Zero when either is zero.
/// Errors with [`PricingError::InvalidCadenceConfig`] on a zero threshold or a
/// `cadence_u0_max_scaled` above 10_000.
pub fn cadence_start_shift_scaled(
    cadence_u0_max_scaled: u32,
    trade_count: u32,
    cadence_threshold: u32,
) -> Result<u128, PricingError> {
    let threshold = NonZeroU32::new(cadence_threshold).ok_or(PricingError::InvalidCadenceConfig)?;

    if cadence_u0_max_scaled > MAX_CADENCE_U0_MAX_SCALED {
        return Err(PricingError::InvalidCadenceConfig);
    }

    if cadence_u0_max_scaled == 0 || trade_count == 0 {
        return Ok(0);
    }

    let ramp = if trade_count >= threshold.get() {
        CADENCE_SCALE
    } else {
        trade_count as u128 * CADENCE_SCALE / threshold.get() as u128
    };

    // Safe: u0_max ≤ 1e4, ramp ≤ 1e4, × 1e12 ≤ 1e20 < u128::MAX. Exact: 1e12 / 1e8 = 1e4.
    Ok(cadence_u0_max_scaled as u128 * ramp * HARD_WALL_SCALE / (CADENCE_SCALE * CADENCE_SCALE))
}

/// Cadence-wave target haircut started from `start_shift_scaled` (from
/// [`cadence_start_shift_scaled`]): [`cadence_haircut_scaled`] at the utilization
/// `u0 + (1 - u0) × utilization`, with the utilization clamped to 100% and the product
/// floored.
///
/// `start_shift_scaled` is the computed shift at scale [`HARD_WALL_SCALE`], not the
/// raw scale-10_000 config value, and `wave_y_scaled` is the already-ramped amplitude
/// at scale 10_000. Compute both from the same prior trade count of the same epoch.
///
/// A zero shift gives exactly [`cadence_haircut_scaled`], so zero utilization gives 0;
/// with a shift, it gives the starting haircut `E(u0) × wave / 3`. A shift above
/// [`HARD_WALL_SCALE`] errors with [`PricingError::InvalidCadenceConfig`].
pub fn cadence_haircut_shifted_scaled(
    utilization_scaled: u128,
    wave_y_scaled: u128,
    start_shift_scaled: u128,
) -> Result<u128, PricingError> {
    if start_shift_scaled == 0 {
        return sell::cadence_haircut_scaled(utilization_scaled, wave_y_scaled);
    }

    if start_shift_scaled > HARD_WALL_SCALE {
        return Err(PricingError::InvalidCadenceConfig);
    }

    let utilization = utilization_scaled.min(HARD_WALL_SCALE);

    // Safe: (1e12 - u0) × 1e12 ≤ 1e24 < u128::MAX; the sum is at most HARD_WALL_SCALE.
    let shifted_utilization =
        start_shift_scaled + (HARD_WALL_SCALE - start_shift_scaled) * utilization / HARD_WALL_SCALE;

    sell::cadence_haircut_scaled(shifted_utilization, wave_y_scaled)
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u128 = HARD_WALL_SCALE;

    /// Wave amplitude ramped by the trade count, scale 10_000, computed here
    /// independently of the code under test.
    fn reference_wave_y(max_wave_scaled: u128, trade_count: u32, threshold: u32) -> u128 {
        let count = trade_count.min(threshold) as u128;
        max_wave_scaled * (count * 10_000 / threshold as u128) / 10_000
    }

    /// ONR-65 model: `E(u0 + (1 - u0) × u) × y / 3`, `E(x) = 8x / (7x + 1)`, in f64.
    fn model_cadence_target(
        u0_max: f64,
        trade_count: u32,
        threshold: u32,
        wave_y: f64,
        utilization: f64,
    ) -> f64 {
        let ramp = trade_count.min(threshold) as f64 / threshold as f64;
        let (y, u0) = (wave_y * ramp, u0_max * ramp);
        let x = u0 + (1.0 - u0) * utilization;
        (8.0 * x / (7.0 * x + 1.0) * y / 3.0).min(1.0)
    }

    /// Shifted cadence haircut for the pair shape: threshold 500, wave y 0.1.
    fn pair_cadence(u0_max_scaled: u32, trade_count: u32, utilization: u128) -> u128 {
        let wave_y = reference_wave_y(1_000, trade_count, 500);
        let shift = cadence_start_shift_scaled(u0_max_scaled, trade_count, 500).unwrap();
        cadence_haircut_shifted_scaled(utilization, wave_y, shift).unwrap()
    }

    #[test]
    fn start_shift_ramps_with_the_trade_count() {
        // u0 max 0.10, threshold 500: u0 = 0.10 × min(count, 500) / 500.
        assert_eq!(cadence_start_shift_scaled(1_000, 0, 500), Ok(0));
        assert_eq!(cadence_start_shift_scaled(1_000, 100, 500), Ok(S / 50));
        assert_eq!(cadence_start_shift_scaled(1_000, 250, 500), Ok(S / 20));
        assert_eq!(cadence_start_shift_scaled(1_000, 500, 500), Ok(S / 10));
        assert_eq!(cadence_start_shift_scaled(1_000, 5_000, 500), Ok(S / 10));
        // Floored ramp, as for the wave: 1 of 3 trades is ramp 3_333.
        assert_eq!(
            cadence_start_shift_scaled(10_000, 1, 3),
            Ok(333_300_000_000)
        );
        // u0 max 0 disables the shift; no step requirement.
        assert_eq!(cadence_start_shift_scaled(0, 500, 500), Ok(0));
        assert_eq!(cadence_start_shift_scaled(2_500, 500, 500), Ok(S / 4));
    }

    #[test]
    fn invalid_start_shift_config_is_rejected() {
        assert_eq!(cadence_start_shift_scaled(10_000, 500, 500), Ok(S));
        for (u0_max, count, threshold) in [(10_001, 500, 500), (10_001, 0, 500), (1_000, 500, 0)] {
            assert_eq!(
                cadence_start_shift_scaled(u0_max, count, threshold),
                Err(PricingError::InvalidCadenceConfig)
            );
        }
        assert_eq!(
            cadence_haircut_shifted_scaled(0, 1_000, S + 1),
            Err(PricingError::InvalidCadenceConfig)
        );
        // A full shift starts at the wave top.
        assert_eq!(
            cadence_haircut_shifted_scaled(0, 1_000, S),
            cadence_haircut_scaled(S, 1_000)
        );
    }

    #[test]
    fn zero_shift_is_the_unshifted_haircut() {
        for wave_y in [0, 1, 500, 1_000, 30_000, 50_000, u128::MAX] {
            for utilization in [
                0,
                1,
                7,
                1_000_000,
                S / 100,
                S / 3,
                S / 2,
                S - 1,
                S,
                2 * S,
                u128::MAX,
            ] {
                assert_eq!(
                    cadence_haircut_shifted_scaled(utilization, wave_y, 0),
                    cadence_haircut_scaled(utilization, wave_y),
                    "wave {wave_y}, utilization {utilization}"
                );
            }
        }
    }

    #[test]
    fn starting_haircut_matches_the_model_table() {
        // ONR-65: starting haircut (u = 0) for threshold 500 and wave y 0.1, at 100 / 250 /
        // 500 trades, in percent.
        let table: [(u32, [&str; 3]); 5] = [
            (1_000, ["0.09", "0.49", "1.57"]),
            (2_000, ["0.17", "0.78", "2.22"]),
            (3_000, ["0.23", "0.98", "2.58"]),
            (5_000, ["0.31", "1.21", "2.96"]),
            (10_000, ["0.44", "1.48", "3.33"]),
        ];

        for (u0_max, percents) in table {
            for (count, percent) in [100, 250, 500].into_iter().zip(percents) {
                let haircut = pair_cadence(u0_max, count, 0);
                let model = model_cadence_target(u0_max as f64 / 10_000.0, count, 500, 0.1, 0.0);
                let expected = model * S as f64;
                // The integer floors only round down, by under two units of 1e-12.
                let below = expected - haircut as f64;
                assert!(
                    (-1e-3..2.0).contains(&below),
                    "u0 max {u0_max}, count {count}: {haircut} vs {expected}"
                );
                assert_eq!(
                    format!("{:.2}", haircut as f64 * 100.0 / S as f64),
                    percent,
                    "u0 max {u0_max}, count {count}"
                );
            }
        }

        // The issue's headline values, u0 max 0.10: 0.4938% at 250 trades, 1.5686% at 500.
        assert_eq!(pair_cadence(1_000, 250, 0), 4_938_271_604);
        assert_eq!(pair_cadence(1_000, 500, 0), 15_686_274_509);
    }

    #[test]
    fn shifted_haircut_matches_the_model_at_nonzero_utilization() {
        for (u0_max, count) in [(1_000, 500), (1_000, 250), (5_000, 100), (10_000, 500)] {
            for utilization in [1_000_000, S / 100, S / 10, S / 4, S / 2, S * 9 / 10, S] {
                let haircut = pair_cadence(u0_max, count, utilization);
                let model = model_cadence_target(
                    u0_max as f64 / 10_000.0,
                    count,
                    500,
                    0.1,
                    utilization as f64 / S as f64,
                );
                let expected = model * S as f64;
                assert!(
                    (expected - haircut as f64).abs() < 3.0,
                    "u0 max {u0_max}, count {count}, u {utilization}: {haircut} vs {expected}"
                );
            }
        }
    }

    #[test]
    fn shifted_haircut_floors_the_interpolation() {
        // For floored shifted utilization x, ease = floor(8 × x × S / (S + 7 × x))
        // and haircut = floor(ease × wave_y / 30_000) for these uncapped cases.

        // (9/10) × 3 = 2.7, so x = 100_000_000_002.
        // floor(800_000_000_016 × S / 1_700_000_000_014) = 470_588_235_299.
        // floor(470_588_235_299 / 30) = 15_686_274_509.
        assert_eq!(
            cadence_haircut_shifted_scaled(3, 1_000, S / 10),
            Ok(15_686_274_509)
        );

        // ((S - 1) / S) × 2 = 2 - 2/S, so x = 2.
        // floor(16 × S / (S + 14)) = 15, and floor(15 / 3) = 5.
        assert_eq!(cadence_haircut_shifted_scaled(2, 10_000, 1), Ok(5));

        // (3/4) × 5 = 3.75, so x = 250_000_000_003.
        // floor(2_000_000_000_024 × S / 2_750_000_000_021) = 727_272_727_275.
        // floor(727_272_727_275 / 2) = 363_636_363_637.
        assert_eq!(
            cadence_haircut_shifted_scaled(5, 15_000, S / 4),
            Ok(363_636_363_637)
        );

        // (1/2) × (S - 1) = S/2 - 0.5, so x = S - 1.
        // floor((8S - 8) × S / (8S - 7)) = S - 1, and the wave factor is 1.
        assert_eq!(
            cadence_haircut_shifted_scaled(S - 1, 30_000, S / 2),
            Ok(999_999_999_999)
        );
    }

    #[test]
    fn shifted_haircut_is_bounded_and_non_decreasing_in_utilization() {
        let steps = 1_000;
        let mut utilizations = vec![0, 1, 2, 10, 1_000, 1_000_000];
        utilizations.extend((1..=steps + 10).map(|i| i * S / steps));

        for wave_y in [1, 333, 1_000, 10_000, 30_000, 50_000] {
            // The wave top y / 3, capped at 100%.
            let top = cadence_haircut_scaled(S, wave_y).unwrap();
            assert_eq!(top, (wave_y * S / 30_000).min(S));

            for shift in [0, 1, S / 1_000, S / 10, S / 2, S - 1, S] {
                let mut previous = 0;
                for &utilization in &utilizations {
                    let shifted =
                        cadence_haircut_shifted_scaled(utilization, wave_y, shift).unwrap();
                    let unshifted = cadence_haircut_scaled(utilization, wave_y).unwrap();
                    let at = format!("wave {wave_y}, shift {shift}, u {utilization}");
                    assert!(shifted <= top, "{at}");
                    assert!(shifted >= unshifted, "{at}");
                    assert!(shifted >= previous, "{at}");
                    previous = shifted;
                }
            }
        }
    }

    #[test]
    fn shifted_haircut_is_non_decreasing_in_trade_count_and_u0_max() {
        for utilization in [0, S / 1_000, S / 10, S / 2, S] {
            for u0_max in [0, 1, 1_000, 5_000, 10_000] {
                let mut previous = 0;
                for count in 0..=600 {
                    let haircut = pair_cadence(u0_max, count, utilization);
                    assert!(haircut >= previous, "u0 max {u0_max}, count {count}");
                    previous = haircut;
                }
            }
            for count in [0, 1, 100, 250, 500, 600] {
                let mut previous = 0;
                for u0_max in (0..=10_000).step_by(250) {
                    let haircut = pair_cadence(u0_max, count, utilization);
                    assert!(haircut >= previous, "u0 max {u0_max}, count {count}");
                    previous = haircut;
                }
            }
        }
    }

    #[test]
    fn splitting_a_sell_no_longer_skips_the_starting_haircut() {
        // Composed as the modular program does: haircut = max(curve, shifted cadence),
        // out = amount × (1 - haircut). Pair shape: peg haircut 30%, exponent 2.1,
        // threshold 500, wave y 0.1, busy epoch (500 prior sells). Simplification: the
        // wall is held fixed at 1e10, so sell pressure does not shrink it between parts.
        let wall: u64 = 10_000_000_000;
        let amount = wall / 10;
        let parts: u32 = 100;

        let haircut_of = |sell: u64, u0_max: u32, count: u32| -> u64 {
            let utilization = sell as u128 * S / wall as u128;
            let wave_y = reference_wave_y(1_000, count, 500);
            let shift = cadence_start_shift_scaled(u0_max, count, 500).unwrap();
            let curve = curve_haircut_scaled(utilization, 3_000, 21_000).unwrap();
            let cadence = cadence_haircut_shifted_scaled(utilization, wave_y, shift).unwrap();
            let out = sell as u128 * S.saturating_sub(curve.max(cadence)) / S;
            sell - out as u64
        };

        // Returns the total haircut and the smallest per-part rate (scale S); the count
        // advances by one per part, as the on-chain recorder does.
        let split = |u0_max: u32| {
            let part = amount / parts as u64;
            let (mut total, mut min_rate) = (0, u128::MAX);
            for i in 0..parts {
                let haircut = haircut_of(part, u0_max, 500 + i);
                total += haircut;
                min_rate = min_rate.min(haircut as u128 * S / part as u128);
            }
            (total, min_rate)
        };

        let starting_haircut = 15_686_274_509; // E(0.10) × 0.1 / 3 = 1.5686%

        // Today: the split pays under 0.03% in total, against 1.57% for the single sell.
        let single_today = haircut_of(amount, 0, 500);
        let (split_today, _) = split(0);
        assert!(split_today * 10_000 < amount * 3, "{split_today}");
        assert!(single_today * 10_000 > amount * 156, "{single_today}");

        // u0 max 0.10: every part pays at least the starting haircut, so the split pays
        // at least 1.5686% in total, and the single sell pays more than today.
        let single_shifted = haircut_of(amount, 1_000, 500);
        let (split_shifted, min_rate) = split(1_000);
        assert!(min_rate >= starting_haircut, "{min_rate}");
        assert!(
            split_shifted as u128 * S >= amount as u128 * starting_haircut,
            "{split_shifted}"
        );
        assert!(split_shifted > 50 * split_today);
        assert!(single_shifted > single_today);
    }
}
