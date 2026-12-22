//! Quotes of the program V6 `take_offer`: the steps the program does around this crate's
//! functions, in onre-sol `instructions/execution/{take_offer,quote,prop_amm}.rs`.
use crate::hard_wall::{
    cadence_haircut_shifted_scaled, cadence_start_shift_scaled, curve_haircut_scaled,
    effective_volume, wall_position, HARD_WALL_SCALE,
};
use crate::types::LiquidityParams;
use crate::{buy, calculate_fee, sell, PricingError, APR_SCALE};

const SECONDS_PER_YEAR: u128 = 31_536_000;

/// Output of a NAV buy: the input after `max(fee, min_fee)`, converted at `price`.
///
/// Errors with `InvalidAmount` if the fee takes the whole input or nothing is paid out.
pub fn calculate_nav_buy(
    amount_in: u64,
    price: u64,
    fee_bps: u16,
    min_fee: u64,
    in_decimals: u8,
    out_decimals: u8,
) -> Result<u64, PricingError> {
    let fee = calculate_fee(amount_in, fee_bps)?.max(min_fee);
    let net = amount_in.saturating_sub(fee);
    match buy::calculate_amount_out(net, price, 0, in_decimals, out_decimals)? {
        0 => Err(PricingError::InvalidAmount),
        out => Ok(out),
    }
}

/// Output of a Prop AMM sell. Takes the parameters of [`sell::calculate_amount_out`],
/// plus the cadence start shift, but its volume epochs have fixed boundaries.
/// `out_decimals` must not exceed `in_decimals`, or the TVL target rounds differently.
///
/// Errors with `InvalidAmount` if the trade is too small to pay out, and with
/// `InsufficientLiquidity` if it exceeds the balance or its haircut reaches 100%.
#[allow(clippy::too_many_arguments)]
pub fn calculate_prop_amm_sell(
    amount_in: u64,
    price: u64,
    time: u64,
    fee_bps: u16,
    in_decimals: u8,
    out_decimals: u8,
    min_fee: u64,
    params: &LiquidityParams,
    cadence_u0_max_scaled: u32,
) -> Result<u64, PricingError> {
    let raw = sell::calculate_amount_out_raw(
        amount_in,
        price,
        fee_bps,
        min_fee,
        in_decimals,
        out_decimals,
    )?;
    if raw == 0 {
        return Err(PricingError::InvalidAmount);
    }
    if raw > params.liquidity {
        return Err(PricingError::InsufficientLiquidity);
    }
    let cap = sell::calculate_liquidity_cap(
        params.liquidity,
        sell::calculate_tvl(price, params.circulating_supply)?,
        params.liquidity_cap_target_bps,
        in_decimals,
        out_decimals,
    )?;

    let d = &params.dampening;
    let volume = effective_volume(
        d.epoch_start,
        d.epoch_duration_seconds,
        time,
        d.prev_net_sell_volume.into(),
        d.sell_volume.saturating_sub(d.buy_volume).into(),
        raw.into(),
    )?;
    let wall = wall_position(params.liquidity, volume, d.wall_sensitivity_scaled)?.min(cap);
    let utilization = raw as u128 * HARD_WALL_SCALE / wall as u128;
    let curve = curve_haircut_scaled(utilization, d.max_haircut_bps, d.exponent_scaled)?;
    // The wave is zero outside the stored epoch, and then the shift has no effect.
    let cadence = cadence_haircut_shifted_scaled(
        utilization,
        sell::cadence_wave_y_scaled(d, time)?,
        cadence_start_shift_scaled(
            cadence_u0_max_scaled,
            d.sell_trade_count,
            d.cadence_threshold,
        )?,
    )?;

    let factor = HARD_WALL_SCALE.saturating_sub(curve.max(cadence));
    if factor == 0 {
        return Err(PricingError::InsufficientLiquidity);
    }
    match (raw as u128 * factor / HARD_WALL_SCALE) as u64 {
        0 => Err(PricingError::InvalidAmount),
        out => Ok(out),
    }
}

/// Managed tokens the BUFFER mints before a trade settles, which count against the
/// supply cap (onre-sol `instructions/buffer/accrual_utils.rs`).
pub fn gross_buffer_accrual(
    previous_supply: u64,
    gross_apr: u64,
    current_apr: u64,
    seconds_elapsed: u64,
) -> Result<u64, PricingError> {
    let apr_delta = gross_apr.saturating_sub(current_apr);
    // Safe: u64 × u64 + 3.2e13 < u128::MAX.
    let denominator = SECONDS_PER_YEAR * APR_SCALE + current_apr as u128 * seconds_elapsed as u128;
    (previous_supply as u128 * apr_delta as u128)
        .checked_mul(seconds_elapsed.into())
        .and_then(|value| (value / denominator).try_into().ok())
        .ok_or(PricingError::MathOverflow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DampeningState;

    /// The state of the program's own unit tests: epoch [100, 200), 2 prior sells.
    fn dampening() -> DampeningState {
        DampeningState {
            max_haircut_bps: 700,
            exponent_scaled: 20_000,
            cadence_threshold: 2,
            cadence_wave_scaled: 10_000,
            wall_sensitivity_scaled: 20_000,
            epoch_start: 100,
            epoch_duration_seconds: 100,
            sell_volume: 100,
            buy_volume: 0,
            sell_trade_count: 2,
            prev_net_sell_volume: 20,
        }
    }

    /// Without prior sells or cadence.
    fn quiet() -> DampeningState {
        DampeningState {
            cadence_wave_scaled: 0,
            sell_volume: 0,
            sell_trade_count: 0,
            prev_net_sell_volume: 0,
            ..dampening()
        }
    }

    /// A sell at NAV 1 without fee, decimals or TVL target.
    fn sell(
        d: DampeningState,
        amount: u64,
        liquidity: u64,
        time: u64,
    ) -> Result<u64, PricingError> {
        let params = LiquidityParams {
            liquidity,
            dampening: d,
            ..Default::default()
        };
        calculate_prop_amm_sell(amount, 1_000_000_000, time, 0, 0, 0, 0, &params, 0)
    }

    #[test]
    fn curve_matches_the_program_golden_vectors() {
        // onre-sol execution/prop_amm.rs: curve_matches_reference_golden_vectors.
        for (raw, exponent_scaled, expected) in [
            (100_000, 25_000, 99_999),
            (5_000_000, 25_000, 4_938_128),
            (5_000_000, 10_000, 4_825_000),
            (5_000_000, 20_000, 4_912_500),
        ] {
            let d = DampeningState {
                wall_sensitivity_scaled: 1,
                exponent_scaled,
                ..quiet()
            };
            assert_eq!(sell(d, raw, 10_000_000, 100), Ok(expected));
        }
    }

    #[test]
    fn cadence_applies_only_inside_the_stored_epoch() {
        let d = DampeningState {
            max_haircut_bps: 0,
            sell_trade_count: 2,
            cadence_wave_scaled: 10_000,
            ..quiet()
        };
        assert!(sell(d, 100_000, 1_000_000, 199).unwrap() < 100_000);
        for time in [99, 200, 300] {
            assert_eq!(sell(d, 100_000, 1_000_000, time), Ok(100_000));
        }
    }

    #[test]
    fn liquidity_limits_and_dust_are_distinguished() {
        let limit = Err(PricingError::InsufficientLiquidity);
        assert_eq!(sell(dampening(), 1_001, 1_000, 100), limit);
        assert_eq!(sell(dampening(), 1, 0, 100), limit);
        assert_eq!(
            sell(dampening(), 0, 1_000, 100),
            Err(PricingError::InvalidAmount)
        );
        // The whole balance: pressure 120 + 1,000 shrinks the wall to 1,000 / 3.24 = 308,
        // so the haircut is 7% x (1,000 / 308)^2 = 73.8%. At sensitivity 3 it passes 100%.
        assert_eq!(sell(dampening(), 1_000, 1_000, 100), Ok(262));
        let steep = DampeningState {
            wall_sensitivity_scaled: 30_000,
            ..dampening()
        };
        assert_eq!(sell(steep, 1_000, 1_000, 100), limit);
    }

    #[test]
    fn nav_buys_deduct_the_fee_and_round_down() {
        let buy = |amount, price, fee_bps, min_fee| {
            calculate_nav_buy(amount, price, fee_bps, min_fee, 6, 9)
        };
        // 100 USD - 1% = 99 USD at 1.5.
        assert_eq!(buy(100_000_000, 1_500_000_000, 100, 0), Ok(66_000_000_000));
        // The fee rounds up (0.05 -> 1 unit) and the output down.
        assert_eq!(buy(101, 3_000_000_000, 5, 0), Ok(33_333));
        // The minimum fee applies while it exceeds the percentage.
        assert_eq!(buy(1_000_000, 1_000_000_000, 5, 10_000), Ok(990_000_000));
        assert_eq!(
            buy(40_000_000, 1_000_000_000, 5, 10_000),
            Ok(39_980_000_000)
        );
        for amount in [0, 9_999, 10_000] {
            assert_eq!(
                buy(amount, 1_000_000_000, 5, 10_000),
                Err(PricingError::InvalidAmount)
            );
        }
        assert_eq!(
            buy(u64::MAX, 1_000_000_000, 0, 0),
            Err(PricingError::MathOverflow)
        );
    }

    #[test]
    fn buffer_accrual_matches_the_program_vectors() {
        // onre-sol buffer/accrual_utils.rs.
        let half_year = SECONDS_PER_YEAR as u64 / 2;
        for (supply, gross, current, seconds, expected) in [
            (0, 150_000, 50_000, half_year, 0),
            (1_000_000_000, 50_000, 50_000, half_year, 0),
            (1_000_000_000, 150_000, 50_000, 0, 0),
            (1_000_000_000, 100_000, 0, half_year, 50_000_000),
            (1_000_000_000, 150_000, 50_000, half_year, 48_780_487),
            (1_000_000_000, 80_000, 60_000, 2_592_000, 1_635_768),
        ] {
            assert_eq!(
                gross_buffer_accrual(supply, gross, current, seconds),
                Ok(expected)
            );
        }
    }
}
