//! Quote math of the modular offers (programV6 `take_offer`).
//!
//! A NAV offer pays its net input converted at NAV ([`calculate_nav_amount_out`]). A Prop
//! AMM offer takes a haircut off that ([`calculate_amount_out`]). Unlike the legacy instructions, buys and sells are priced on the same curve: each
//! direction converts its net input at NAV, then takes the greater of the utilization
//! curve and the cadence wave off the output. Only the directional pressure differs.
//!
//! Ported from onre-sol `instructions/execution/{quote,prop_amm,liquidity_target}.rs`
//! and `instructions/buffer/accrual_utils.rs`.
use crate::hard_wall::{
    cadence_haircut_shifted_scaled, cadence_start_shift_scaled, curve_haircut_scaled,
    effective_volume, wall_position, HARD_WALL_SCALE,
};
use crate::{
    buy, calculate_fee, sell, PricingError, APR_SCALE, MAX_BASIS_POINTS, MAX_TOKEN_DECIMALS,
    PRICE_DECIMALS,
};

const CADENCE_SCALE: u128 = 10_000;
const SECONDS_PER_YEAR: u128 = 31_536_000;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Asset in, managed token out.
    Buy,
    /// Managed token in, asset out.
    Sell,
}

/// Curve configuration and pressure tracker, as stored in the program's `PropAmmState`.
/// Volumes are in asset base units.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct PropAmmPressure {
    pub epoch_duration_seconds: u64,
    pub curve_exponent_scaled: u32,
    pub cadence_threshold: u32,
    pub cadence_wave_scaled: u32,
    pub wall_sensitivity_scaled: u32,
    pub curve_peg_haircut_bps: u16,
    pub cadence_u0_max_scaled: u32,

    pub epoch_start: u64,
    pub current_sell_volume: u128,
    pub current_buy_volume: u128,
    pub previous_net_sell_volume: u128,
    pub previous_net_buy_volume: u128,
    pub current_sell_trade_count: u32,
    pub current_buy_trade_count: u32,
}

/// Everything besides the input amount that determines a modular Prop AMM quote.
#[derive(Copy, Clone, Debug)]
pub struct QuoteParams {
    pub direction: Direction,
    /// Price of the offer's selected Pricer.
    pub price: u64,
    /// Price of the canonical Pricer (USD, instance zero), which values the TVL target.
    pub canonical_price: u64,
    pub fee_bps: u16,
    /// Fee floor in input base units.
    pub min_fee: u64,
    pub asset_decimals: u8,
    pub managed_decimals: u8,
    /// Managed mint supply minus the cached exclusions, before BUFFER accrual.
    pub circulating_supply: u64,
    /// Asset balance the curve prices against: the destination vault of a buy, the
    /// source vault of a sell.
    pub liquidity: u64,
    /// That vault's hard-wall target in basis points of TVL (see [`curve_target_bps`]).
    pub curve_target_bps: u16,
    pub pressure: PropAmmPressure,
}

/// Everything besides the input amount that determines a modular NAV quote.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct NavParams {
    pub direction: Direction,
    /// Price of the offer's selected Pricer.
    pub price: u64,
    pub fee_bps: u16,
    /// Fee floor in input base units.
    pub min_fee: u64,
    pub asset_decimals: u8,
    pub managed_decimals: u8,
}

/// Output of a modular NAV trade of `gross_input`: the input after its fee, converted at
/// the price and rounded down. No curve, cadence or liquidity target applies.
///
/// # Errors
/// * `InvalidAmount` - the fee consumes the input, or the output rounds to zero
/// * any error of the underlying building blocks
pub fn calculate_nav_amount_out(gross_input: u64, params: &NavParams) -> Result<u64, PricingError> {
    let fee = input_fee(gross_input, params.fee_bps, params.min_fee)?;
    let net_input = gross_input - fee;
    let out = match params.direction {
        Direction::Buy => buy::calculate_amount_out(
            net_input,
            params.price,
            0,
            params.asset_decimals,
            params.managed_decimals,
        )?,
        Direction::Sell => sell::calculate_amount_out_raw(
            net_input,
            params.price,
            0,
            0,
            params.managed_decimals,
            params.asset_decimals,
        )?,
    };
    if out == 0 {
        return Err(PricingError::InvalidAmount);
    }
    Ok(out)
}

/// Output of a modular Prop AMM trade of `gross_input` at `time`.
///
/// # Errors
/// * `InvalidAmount` - the trade is too small: the fee consumes the input, or the
///   output rounds to zero
/// * `InsufficientLiquidity` - the trade's asset value exceeds the vault balance, the
///   vault or its target is empty, or the haircut reaches 100% (the program reports
///   that last case as `InvalidAmount`)
/// * any error of the underlying building blocks
pub fn calculate_amount_out(
    gross_input: u64,
    time: u64,
    params: &QuoteParams,
) -> Result<u64, PricingError> {
    let raw_output = calculate_nav_amount_out(
        gross_input,
        &NavParams {
            direction: params.direction,
            price: params.price,
            fee_bps: params.fee_bps,
            min_fee: params.min_fee,
            asset_decimals: params.asset_decimals,
            managed_decimals: params.managed_decimals,
        },
    )?;
    let asset_value = match params.direction {
        Direction::Buy => gross_input - input_fee(gross_input, params.fee_bps, params.min_fee)?,
        Direction::Sell => raw_output,
    };

    let hard_wall = if params.curve_target_bps == 0 {
        params.liquidity
    } else {
        liquidity_target(
            params.circulating_supply,
            params.canonical_price,
            params.curve_target_bps,
            params.managed_decimals,
            params.asset_decimals,
        )?
        .min(params.liquidity as u128) as u64
    };

    apply_curve(
        &params.pressure,
        params.direction,
        asset_value,
        raw_output,
        params.liquidity,
        hard_wall,
        time,
    )
}

/// Input fee `max(ceil(amount × bps), min_fee)`, which must leave a positive net input.
pub fn input_fee(gross_input: u64, fee_bps: u16, min_fee: u64) -> Result<u64, PricingError> {
    let fee = calculate_fee(gross_input, fee_bps)?.max(min_fee);
    if fee >= gross_input {
        return Err(PricingError::InvalidAmount);
    }
    Ok(fee)
}

/// TVL fraction the curve uses as its hard wall: the lower of the vault's refill and
/// hard-wall targets, ignoring one that is zero. Zero when neither is set; the curve
/// then prices against the whole balance.
pub fn curve_target_bps(refill_target_bps: u16, hard_wall_target_bps: u16) -> u16 {
    match (refill_target_bps, hard_wall_target_bps) {
        (0, target) | (target, 0) => target,
        (refill, hard_wall) => refill.min(hard_wall),
    }
}

/// `target_bps` of the managed token's TVL, in asset base units.
pub fn liquidity_target(
    circulating_supply: u64,
    price: u64,
    target_bps: u16,
    managed_decimals: u8,
    asset_decimals: u8,
) -> Result<u128, PricingError> {
    if target_bps as u128 > MAX_BASIS_POINTS {
        return Err(PricingError::InvalidBasisPoints);
    }
    let decimals = managed_decimals.max(asset_decimals);
    if decimals > MAX_TOKEN_DECIMALS {
        return Err(PricingError::DecimalsExceedMax {
            max: MAX_TOKEN_DECIMALS,
            was: decimals,
        });
    }

    let tvl = circulating_supply as u128 * price as u128 / 10_u128.pow(PRICE_DECIMALS as u32);
    let up = 10_u128.pow(asset_decimals.saturating_sub(managed_decimals) as u32);
    let down = 10_u128.pow(managed_decimals.saturating_sub(asset_decimals) as u32);
    let numerator = tvl
        .checked_mul(target_bps as u128)
        .and_then(|value| value.checked_mul(up))
        .ok_or(PricingError::MathOverflow)?;

    // Safe: 1e4 × 1e18 < u128::MAX.
    Ok(numerator / (MAX_BASIS_POINTS * down))
}

/// Applies the curve and cadence haircut to `raw_output`.
///
/// `asset_value` is the net asset input of a buy or the raw NAV output of a sell,
/// `liquidity` the vault's asset balance and `hard_wall` that balance capped by its
/// TVL target.
pub fn apply_curve(
    pressure: &PropAmmPressure,
    direction: Direction,
    asset_value: u64,
    raw_output: u64,
    liquidity: u64,
    hard_wall: u64,
    time: u64,
) -> Result<u64, PricingError> {
    if liquidity == 0 || hard_wall == 0 || asset_value > liquidity {
        return Err(PricingError::InsufficientLiquidity);
    }

    let (previous_net, current, opposite, trade_count) = match direction {
        Direction::Buy => (
            pressure.previous_net_buy_volume,
            pressure.current_buy_volume,
            pressure.current_sell_volume,
            pressure.current_buy_trade_count,
        ),
        Direction::Sell => (
            pressure.previous_net_sell_volume,
            pressure.current_sell_volume,
            pressure.current_buy_volume,
            pressure.current_sell_trade_count,
        ),
    };

    // Also rejects a zero epoch duration.
    let volume = effective_volume(
        pressure.epoch_start,
        pressure.epoch_duration_seconds,
        time,
        previous_net,
        current.saturating_sub(opposite),
        asset_value as u128,
    )?;
    let wall = wall_position(liquidity, volume, pressure.wall_sensitivity_scaled)?.min(hard_wall);
    let utilization = asset_value as u128 * HARD_WALL_SCALE / wall as u128;
    let curve = curve_haircut_scaled(
        utilization,
        pressure.curve_peg_haircut_bps,
        pressure.curve_exponent_scaled,
    )?;

    // The trade counts belong to the stored epoch only.
    let in_epoch = pressure.epoch_start != 0
        && time >= pressure.epoch_start
        && time - pressure.epoch_start < pressure.epoch_duration_seconds;
    let cadence = if in_epoch {
        // Validates the threshold and u0 max.
        let shift = cadence_start_shift_scaled(
            pressure.cadence_u0_max_scaled,
            trade_count,
            pressure.cadence_threshold,
        )?;
        let ramp = (trade_count as u128 * CADENCE_SCALE / pressure.cadence_threshold as u128)
            .min(CADENCE_SCALE);
        let wave = pressure.cadence_wave_scaled as u128 * ramp / CADENCE_SCALE;
        cadence_haircut_shifted_scaled(utilization, wave, shift)?
    } else {
        0
    };

    let factor = HARD_WALL_SCALE.saturating_sub(curve.max(cadence));
    if factor == 0 {
        return Err(PricingError::InsufficientLiquidity);
    }
    match (raw_output as u128 * factor / HARD_WALL_SCALE) as u64 {
        0 => Err(PricingError::InvalidAmount),
        out => Ok(out),
    }
}

/// Managed tokens a BUFFER mints before the trade settles. It changes no quote, since
/// quotes use the supply before accrual, but it counts against the supply cap.
pub fn gross_buffer_accrual(
    previous_supply: u64,
    gross_apr: u64,
    current_apr: u64,
    seconds_elapsed: u64,
) -> Result<u64, PricingError> {
    let apr_delta = gross_apr.saturating_sub(current_apr);
    if apr_delta == 0 || previous_supply == 0 || seconds_elapsed == 0 {
        return Ok(0);
    }

    // Safe: u64 × u64 + 3.2e13 < u128::MAX.
    let denominator = SECONDS_PER_YEAR * APR_SCALE + current_apr as u128 * seconds_elapsed as u128;
    let amount = (previous_supply as u128)
        .checked_mul(apr_delta as u128)
        .and_then(|value| value.checked_mul(seconds_elapsed as u128))
        .ok_or(PricingError::MathOverflow)?
        / denominator;

    amount.try_into().map_err(|_| PricingError::MathOverflow)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The state of the program's own unit tests: epoch [100, 200), 2 prior sells.
    fn pressure() -> PropAmmPressure {
        PropAmmPressure {
            epoch_duration_seconds: 100,
            curve_exponent_scaled: 20_000,
            cadence_threshold: 2,
            cadence_wave_scaled: 10_000,
            wall_sensitivity_scaled: 20_000,
            curve_peg_haircut_bps: 700,
            cadence_u0_max_scaled: 0,
            epoch_start: 100,
            current_sell_volume: 100,
            current_buy_volume: 0,
            previous_net_sell_volume: 20,
            previous_net_buy_volume: 0,
            current_sell_trade_count: 2,
            current_buy_trade_count: 0,
        }
    }

    fn mirrored(p: PropAmmPressure) -> PropAmmPressure {
        PropAmmPressure {
            current_sell_volume: p.current_buy_volume,
            current_buy_volume: p.current_sell_volume,
            previous_net_sell_volume: p.previous_net_buy_volume,
            previous_net_buy_volume: p.previous_net_sell_volume,
            current_sell_trade_count: p.current_buy_trade_count,
            current_buy_trade_count: p.current_sell_trade_count,
            ..p
        }
    }

    fn sell(p: &PropAmmPressure, raw: u64, liquidity: u64, time: u64) -> Result<u64, PricingError> {
        apply_curve(p, Direction::Sell, raw, raw, liquidity, liquidity, time)
    }

    #[test]
    fn curve_matches_the_program_golden_vectors() {
        // onre-sol execution/prop_amm.rs: curve_matches_reference_golden_vectors.
        for (raw, exponent, expected) in [
            (100_000, 25_000, 99_999),
            (5_000_000, 25_000, 4_938_128),
            (5_000_000, 10_000, 4_825_000),
            (5_000_000, 20_000, 4_912_500),
        ] {
            let p = PropAmmPressure {
                current_sell_volume: 0,
                previous_net_sell_volume: 0,
                current_sell_trade_count: 0,
                cadence_wave_scaled: 0,
                wall_sensitivity_scaled: 1,
                curve_exponent_scaled: exponent,
                ..pressure()
            };
            assert_eq!(sell(&p, raw, 10_000_000, 100), Ok(expected));
        }
    }

    #[test]
    fn both_directions_use_the_same_curve_with_their_own_pressure() {
        let (sells, buys) = (pressure(), mirrored(pressure()));
        for time in [0, 99, 100, 199, 200, 250, 299, 300, 450] {
            let priced = |p: &PropAmmPressure, direction| {
                apply_curve(p, direction, 50, 1_000_000, 1_000, 1_000, time).unwrap()
            };
            assert_eq!(
                priced(&sells, Direction::Sell),
                priced(&buys, Direction::Buy)
            );
            // Pressure in one direction does not price the other.
            assert_eq!(
                priced(&sells, Direction::Buy),
                priced(&buys, Direction::Sell)
            );
        }
        assert!(
            apply_curve(&sells, Direction::Sell, 50, 1_000_000, 1_000, 1_000, 100).unwrap()
                < apply_curve(&sells, Direction::Buy, 50, 1_000_000, 1_000, 1_000, 100).unwrap()
        );
    }

    #[test]
    fn cadence_applies_only_inside_the_stored_epoch() {
        let p = PropAmmPressure {
            current_sell_volume: 0,
            previous_net_sell_volume: 0,
            curve_peg_haircut_bps: 0,
            ..pressure()
        };
        assert!(sell(&p, 100_000, 1_000_000, 199).unwrap() < 100_000);
        for time in [99, 200, 300] {
            assert_eq!(sell(&p, 100_000, 1_000_000, time), Ok(100_000));
        }
    }

    #[test]
    fn start_shift_matches_the_program_vectors() {
        // onre-sol: starting_haircut_matches_the_model_and_ramps_to_the_threshold.
        for (count, haircut) in [(0, 0), (250, 4_938_271_604), (500, 15_686_274_509)] {
            let p = PropAmmPressure {
                current_sell_volume: 0,
                previous_net_sell_volume: 0,
                cadence_threshold: 500,
                cadence_wave_scaled: 1_000,
                cadence_u0_max_scaled: 1_000,
                current_sell_trade_count: count,
                ..pressure()
            };
            let raw = HARD_WALL_SCALE as u64;
            let big = 1_000_000_000_000_000_000;
            assert_eq!(
                apply_curve(&p, Direction::Sell, 1, raw, big, big, 100),
                Ok(raw - haircut)
            );
        }
    }

    #[test]
    fn liquidity_limits_and_dust_are_distinguished() {
        let p = pressure();
        assert_eq!(
            sell(&p, 1_001, 1_000, 100),
            Err(PricingError::InsufficientLiquidity)
        );
        assert_eq!(
            sell(&p, 1, 0, 100),
            Err(PricingError::InsufficientLiquidity)
        );
        assert_eq!(
            apply_curve(&p, Direction::Sell, 1, 1, 1_000, 0, 100),
            Err(PricingError::InsufficientLiquidity)
        );
        // The whole balance: pressure 120 + 1,000 shrinks the wall to 1,000 / 3.24 = 308,
        // so the haircut is 7% x (1,000 / 308)^2 = 73.8%. At sensitivity 3 it passes 100%.
        assert_eq!(sell(&p, 1_000, 1_000, 100), Ok(262));
        let steep = PropAmmPressure {
            wall_sensitivity_scaled: 30_000,
            ..p
        };
        assert_eq!(
            sell(&steep, 1_000, 1_000, 100),
            Err(PricingError::InsufficientLiquidity)
        );
        assert_eq!(
            apply_curve(&p, Direction::Buy, 500, 1, 1_000, 1_000, 100),
            Err(PricingError::InvalidAmount)
        );
    }

    #[test]
    fn fee_is_the_greater_of_percentage_and_minimum() {
        assert_eq!(input_fee(1_001, 100, 0), Ok(11));
        assert_eq!(input_fee(1_001, 100, 50), Ok(50));
        for (gross, bps, min) in [(0, 0, 0), (50, 0, 50), (1, 1, 0), (100, 10_000, 0)] {
            assert_eq!(input_fee(gross, bps, min), Err(PricingError::InvalidAmount));
        }
    }

    #[test]
    fn targets_match_the_program() {
        // onre-sol execution/liquidity_target.rs and model/vault.rs.
        let target = |supply, price, bps, managed, asset| {
            liquidity_target(supply, price, bps, managed, asset).unwrap()
        };
        assert_eq!(target(1_000_000_000, 2_000_000_000, 1_000, 9, 6), 200_000);
        assert_eq!(target(1_000_000, 2_000_000_000, 1_000, 6, 9), 200_000_000);
        assert_eq!(target(1_999, 1_000_000_000, 5_000, 3, 0), 0);
        assert_eq!(
            liquidity_target(1, 1, 10_001, 9, 6),
            Err(PricingError::InvalidBasisPoints)
        );

        for (refill, hard_wall, expected) in [
            (1_000, 100, 100),
            (2_000, 3_000, 2_000),
            (1_000, 0, 1_000),
            (0, 100, 100),
            (0, 0, 0),
        ] {
            assert_eq!(curve_target_bps(refill, hard_wall), expected);
        }
    }

    #[test]
    fn full_quotes_convert_each_direction_at_nav() {
        // NAV 2, 1% fee, no haircut: 100 USDC -> 49.5 ONyc, 100 ONyc -> 198 USDC.
        let params = |direction| QuoteParams {
            direction,
            price: 2_000_000_000,
            canonical_price: 2_000_000_000,
            fee_bps: 100,
            min_fee: 0,
            asset_decimals: 6,
            managed_decimals: 9,
            circulating_supply: 1_000_000_000_000_000,
            liquidity: 1_000_000_000_000,
            curve_target_bps: 0,
            pressure: PropAmmPressure {
                curve_peg_haircut_bps: 0,
                ..pressure()
            },
        };
        let buy = params(Direction::Buy);
        assert_eq!(
            calculate_amount_out(100_000_000, 200, &buy),
            Ok(49_500_000_000)
        );
        let sell = params(Direction::Sell);
        assert_eq!(
            calculate_amount_out(100_000_000_000, 200, &sell),
            Ok(198_000_000)
        );
    }

    #[test]
    fn nav_quotes_deduct_the_fee_and_round_down() {
        let nav = |direction, price, fee_bps, min_fee, amount| {
            calculate_nav_amount_out(
                amount,
                &NavParams {
                    direction,
                    price,
                    fee_bps,
                    min_fee,
                    asset_decimals: 6,
                    managed_decimals: 9,
                },
            )
        };
        let (buy, sell) = (Direction::Buy, Direction::Sell);
        // 100 USD - 1% = 99 USD at 1.5, and 66.67 ONyc - 1% at 1.5.
        assert_eq!(
            nav(buy, 1_500_000_000, 100, 0, 100_000_000),
            Ok(66_000_000_000)
        );
        assert_eq!(
            nav(sell, 1_500_000_000, 100, 0, 66_666_666_666),
            Ok(98_999_999)
        );
        // The fee rounds up (0.05 -> 1 unit) and the output down.
        assert_eq!(nav(buy, 3_000_000_000, 5, 0, 101), Ok(33_333));
        // The minimum fee applies while it exceeds the percentage.
        assert_eq!(
            nav(buy, 1_000_000_000, 5, 10_000, 1_000_000),
            Ok(990_000_000)
        );
        assert_eq!(
            nav(buy, 1_000_000_000, 5, 10_000, 40_000_000),
            Ok(39_980_000_000)
        );
        // Nothing left after the fee, and an output below one unit.
        assert_eq!(
            nav(buy, 1_000_000_000, 5, 10_000, 10_000),
            Err(PricingError::InvalidAmount)
        );
        assert_eq!(
            nav(sell, 1_000_000_000, 0, 0, 999),
            Err(PricingError::InvalidAmount)
        );
        assert_eq!(nav(sell, 1_000_000_000, 0, 0, 1_000), Ok(1));
        assert_eq!(
            nav(buy, 1_000_000_000, 0, 0, u64::MAX),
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
