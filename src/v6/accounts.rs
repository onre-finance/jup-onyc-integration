//! Program V6 account decoders. Offsets follow the Borsh layouts in the onre-sol IDL.
//!
//! Every `load` returns `None` for a wrong discriminator, a short account or an
//! invalid enum value.
use crate::constants::*;
use crate::util::{read_i64, read_pubkey, read_u128, read_u16, read_u32, read_u64};
use onre_pricing::modular::{Direction, PropAmmPressure};
use onre_pricing::{PriceVector, MAX_VECTORS};
use solana_pubkey::Pubkey;

fn body<'a>(data: &'a [u8], discriminator: &[u8; 8], len: usize) -> Option<&'a [u8]> {
    data.strip_prefix(discriminator)
        .filter(|body| body.len() >= len)
}

/// Unset references are stored as the default key.
fn read_reference(data: &[u8], offset: usize) -> Option<Pubkey> {
    Some(read_pubkey(data, offset)).filter(|key| *key != Pubkey::default())
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum OfferAccess {
    Permissioned,
    Permissionless,
    Whitelisted,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum OfferExecution {
    Instant,
    Worker,
}

/// One direction of a pair. Mints, instance, access and execution never change; the
/// referenced components can be replaced by OnRe at any time.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct OfferConfig {
    pub token_in_mint: Pubkey,
    pub token_out_mint: Pubkey,
    pub instance_id: u64,
    pub access: OfferAccess,
    pub execution: OfferExecution,
    pub direction: Direction,
    pub pricer: Pubkey,
    pub quoter: Pubkey,
    pub pressure_state: Option<Pubkey>,
    pub fee_config: Pubkey,
    pub proceeds_vault: Pubkey,
    pub source_vault: Option<Pubkey>,
    pub destination_vault: Option<Pubkey>,
    pub haircut_vault: Option<Pubkey>,
    pub token_in_decimals: u8,
    pub token_out_decimals: u8,
    pub enabled: bool,
}

impl OfferConfig {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = body(data, &OFFER_CONFIG_ACCOUNT_DISCRIMINATOR, 463)?;
        Some(Self {
            token_in_mint: read_pubkey(d, 0),
            token_out_mint: read_pubkey(d, 32),
            instance_id: read_u64(d, 64),
            access: match d[72] {
                0 => OfferAccess::Permissioned,
                1 => OfferAccess::Permissionless,
                2 => OfferAccess::Whitelisted,
                _ => return None,
            },
            execution: match d[73] {
                0 => OfferExecution::Instant,
                1 => OfferExecution::Worker,
                _ => return None,
            },
            direction: match d[74] {
                0 => Direction::Buy,
                1 => Direction::Sell,
                _ => return None,
            },
            pricer: read_pubkey(d, 75),
            quoter: read_pubkey(d, 107),
            pressure_state: read_reference(d, 139),
            fee_config: read_pubkey(d, 171),
            proceeds_vault: read_pubkey(d, 203),
            source_vault: read_reference(d, 235),
            destination_vault: read_reference(d, 267),
            haircut_vault: read_reference(d, 299),
            token_in_decimals: d[331],
            token_out_decimals: d[332],
            enabled: d[333] != 0,
        })
    }

    pub fn managed_mint(&self) -> Pubkey {
        match self.direction {
            Direction::Buy => self.token_out_mint,
            Direction::Sell => self.token_in_mint,
        }
    }

    pub fn asset_mint(&self) -> Pubkey {
        match self.direction {
            Direction::Buy => self.token_in_mint,
            Direction::Sell => self.token_out_mint,
        }
    }

    /// The vault holding the asset: a sell pays out of it, a buy refills it, and a Prop
    /// AMM curve prices against its balance. A NAV buy may have none.
    pub fn curve_vault(&self) -> Option<Pubkey> {
        match self.direction {
            Direction::Buy => self.destination_vault,
            Direction::Sell => self.source_vault,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ManagedTokenConfig {
    pub managed_mint: Pubkey,
    pub enabled: bool,
    /// Zero means unlimited, as for `max_mint_amount`.
    pub max_supply: u64,
    pub max_mint_amount: u64,
    pub market_stats: Option<Pubkey>,
    pub mint_multisig: Option<Pubkey>,
}

impl ManagedTokenConfig {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = body(data, &MANAGED_TOKEN_CONFIG_ACCOUNT_DISCRIMINATOR, 243)?;
        Some(Self {
            managed_mint: read_pubkey(d, 0),
            enabled: d[33] != 0,
            max_supply: read_u64(d, 34),
            max_mint_amount: read_u64(d, 42),
            market_stats: read_reference(d, 51),
            mint_multisig: read_reference(d, 83),
        })
    }
}

#[derive(Copy, Clone, Debug)]
pub struct Pricer {
    pub managed_mint: Pubkey,
    pub vectors: [PriceVector; MAX_VECTORS],
    pub enabled: bool,
}

impl Pricer {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = body(data, &PRICER_ACCOUNT_DISCRIMINATOR, 507)?;
        Some(Self {
            managed_mint: read_pubkey(d, 8),
            vectors: core::array::from_fn(|i| {
                let offset = 41 + i * 40;
                PriceVector {
                    start_time: read_u64(d, offset),
                    base_time: read_u64(d, offset + 8),
                    base_price: read_u64(d, offset + 16),
                    apr: read_u64(d, offset + 24),
                    price_fix_duration: read_u64(d, offset + 32),
                }
            }),
            enabled: d[441] != 0,
        })
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum QuoterKind {
    Nav,
    PropAmm,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Quoter {
    pub kind: QuoterKind,
    pub enabled: bool,
}

impl Quoter {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = body(data, &QUOTER_ACCOUNT_DISCRIMINATOR, 75)?;
        Some(Self {
            kind: match d[0] {
                0 => QuoterKind::Nav,
                1 => QuoterKind::PropAmm,
                _ => return None,
            },
            enabled: d[9] != 0,
        })
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FeeConfig {
    pub fee_vault: Pubkey,
    pub basis_points: u16,
    pub minimum_fee_amount: u64,
    pub enabled: bool,
}

impl FeeConfig {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = body(data, &FEE_CONFIG_ACCOUNT_DISCRIMINATOR, 117)?;
        Some(Self {
            fee_vault: read_pubkey(d, 8),
            basis_points: read_u16(d, 41),
            minimum_fee_amount: read_u64(d, 43),
            enabled: d[51] != 0,
        })
    }
}

/// Liquidity targets of a vault, in basis points of TVL.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct VaultConfig {
    pub refill_target_bps: u16,
    pub hard_wall_target_bps: u16,
}

impl VaultConfig {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = body(data, &VAULT_CONFIG_ACCOUNT_DISCRIMINATOR, 110)?;
        Some(Self {
            refill_target_bps: read_u16(d, 41),
            hard_wall_target_bps: read_u16(d, 46),
        })
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PropAmmState {
    pub quoter: Pubkey,
    pub asset_mint: Pubkey,
    pub managed_mint: Pubkey,
    pub pressure: PropAmmPressure,
}

impl PropAmmState {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = body(data, &PROP_AMM_STATE_ACCOUNT_DISCRIMINATOR, 331)?;
        Some(Self {
            quoter: read_pubkey(d, 0),
            asset_mint: read_pubkey(d, 32),
            managed_mint: read_pubkey(d, 64),
            pressure: PropAmmPressure {
                epoch_duration_seconds: read_u64(d, 96),
                curve_exponent_scaled: read_u32(d, 104),
                cadence_threshold: read_u32(d, 108),
                cadence_wave_scaled: read_u32(d, 112),
                wall_sensitivity_scaled: read_u32(d, 116),
                curve_peg_haircut_bps: read_u16(d, 120),
                current_sell_volume: read_u128(d, 122),
                current_buy_volume: read_u128(d, 138),
                previous_net_sell_volume: read_u128(d, 154),
                previous_net_buy_volume: read_u128(d, 170),
                epoch_start: read_i64(d, 186).try_into().ok()?,
                current_sell_trade_count: read_u32(d, 194),
                current_buy_trade_count: read_u32(d, 198),
                cadence_u0_max_scaled: read_u32(d, 203),
            },
        })
    }
}

/// Cached total of the token accounts excluded from circulating supply.
pub fn load_excluded_supply(data: &[u8]) -> Option<u64> {
    body(data, &SUPPLY_EXCLUSIONS_ACCOUNT_DISCRIMINATOR, 762).map(|d| read_u64(d, 673))
}

/// The accrual inputs shared by the legacy singleton and per-mint BUFFER states.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Buffer {
    pub gross_apr: u64,
    pub previous_supply: u64,
    pub last_accrual: u64,
}

impl Buffer {
    /// The `["buffer_state"]` singleton, active for ONyc until the one-way switch.
    pub fn load_legacy(data: &[u8]) -> Option<Self> {
        let d = body(data, &BUFFER_STATE_ACCOUNT_DISCRIMINATOR, 205)?;
        Some(Self {
            gross_apr: read_u64(d, 32),
            previous_supply: read_u64(d, 40),
            last_accrual: read_i64(d, 61).try_into().ok()?,
        })
    }

    /// The per-mint `["buffer", mint]` state.
    pub fn load_managed(data: &[u8]) -> Option<Self> {
        let d = body(data, &MANAGED_BUFFER_STATE_ACCOUNT_DISCRIMINATOR, 294)?;
        Some(Self {
            previous_supply: read_u64(d, 128),
            last_accrual: read_i64(d, 144).try_into().ok()?,
            gross_apr: read_u64(d, 152),
        })
    }
}
