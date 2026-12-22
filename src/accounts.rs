//! Program account decoders. Offsets follow the Borsh layouts in the onre-sol IDL.
//!
//! Every `load` returns `None` for a wrong discriminator, a short account or a value the
//! adapter cannot represent.
use crate::constants::*;
use onre_pricing::{DampeningState, PriceVector, MAX_VECTORS};
use solana_pubkey::Pubkey;

/// The fields after the discriminator, if at least `len` bytes long.
struct Body<'a>(&'a [u8]);

impl<'a> Body<'a> {
    fn new(data: &'a [u8], discriminator: &[u8; 8], len: usize) -> Option<Self> {
        data.strip_prefix(discriminator)
            .filter(|body| body.len() >= len)
            .map(Self)
    }
    fn bytes<const N: usize>(&self, at: usize) -> [u8; N] {
        self.0[at..at + N].try_into().unwrap()
    }
    fn bool(&self, at: usize) -> bool {
        self.0[at] != 0
    }
    fn u16(&self, at: usize) -> u16 {
        u16::from_le_bytes(self.bytes(at))
    }
    fn u32(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.bytes(at))
    }
    fn u64(&self, at: usize) -> u64 {
        u64::from_le_bytes(self.bytes(at))
    }
    /// A `u128` volume, which never comes near `u64::MAX` asset units.
    fn volume(&self, at: usize) -> Option<u64> {
        u128::from_le_bytes(self.bytes(at)).try_into().ok()
    }
    /// An `i64` timestamp.
    fn time(&self, at: usize) -> Option<u64> {
        i64::from_le_bytes(self.bytes(at)).try_into().ok()
    }
    fn key(&self, at: usize) -> Pubkey {
        Pubkey::new_from_array(self.bytes(at))
    }
    /// An unset reference is stored as the default key.
    fn reference(&self, at: usize) -> Option<Pubkey> {
        Some(self.key(at)).filter(|key| *key != Pubkey::default())
    }
}

#[derive(Clone, Debug)]
pub struct State {
    pub is_killed: bool,
    pub onyc_mint: Pubkey,
    /// Whether ONyc accrues its per-mint BUFFER instead of the legacy singleton
    pub per_mint_buffer: bool,
}

impl State {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = Body::new(data, &STATE_ACCOUNT_DISCRIMINATOR, 938)?;
        Some(Self {
            is_killed: d.bool(64),
            onyc_mint: d.key(65),
            per_mint_buffer: d.bool(882),
        })
    }
}

/// One direction of a pair. OnRe can replace the referenced components at any time.
#[derive(Clone, Debug)]
pub struct OfferConfig {
    pub token_in_mint: Pubkey,
    pub token_out_mint: Pubkey,
    pub permissionless_instant: bool,
    /// Pays out the managed token instead of taking it in
    pub is_buy: bool,
    pub pricer: Pubkey,
    pub quoter: Pubkey,
    pub pressure_state: Option<Pubkey>,
    pub fee_config: Pubkey,
    pub proceeds_vault: Pubkey,
    pub source_vault: Option<Pubkey>,
    pub destination_vault: Option<Pubkey>,
    pub haircut_vault: Option<Pubkey>,
    pub enabled: bool,
}

impl OfferConfig {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = Body::new(data, &OFFER_CONFIG_ACCOUNT_DISCRIMINATOR, 463)?;
        Some(Self {
            token_in_mint: d.key(0),
            token_out_mint: d.key(32),
            permissionless_instant: d.bytes(72) == [1, 0],
            is_buy: d.bytes(74) == [0],
            pricer: d.key(75),
            quoter: d.key(107),
            pressure_state: d.reference(139),
            fee_config: d.key(171),
            proceeds_vault: d.key(203),
            source_vault: d.reference(235),
            destination_vault: d.reference(267),
            haircut_vault: d.reference(299),
            enabled: d.bool(333),
        })
    }

    pub fn managed_mint(&self) -> Pubkey {
        if self.is_buy {
            self.token_out_mint
        } else {
            self.token_in_mint
        }
    }
}

#[derive(Clone, Debug)]
pub struct ManagedToken {
    pub enabled: bool,
    /// Zero means unlimited, as for `max_mint_amount`
    pub max_supply: u64,
    pub max_mint_amount: u64,
    pub market_stats: Option<Pubkey>,
    pub mint_multisig: Option<Pubkey>,
}

impl ManagedToken {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = Body::new(data, &MANAGED_TOKEN_CONFIG_ACCOUNT_DISCRIMINATOR, 243)?;
        Some(Self {
            enabled: d.bool(33),
            max_supply: d.u64(34),
            max_mint_amount: d.u64(42),
            market_stats: d.reference(51),
            mint_multisig: d.reference(83),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Pricer {
    pub vectors: [PriceVector; MAX_VECTORS],
    pub enabled: bool,
}

impl Pricer {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = Body::new(data, &PRICER_ACCOUNT_DISCRIMINATOR, 507)?;
        Some(Self {
            vectors: core::array::from_fn(|i| {
                let at = 41 + i * 40;
                PriceVector {
                    start_time: d.u64(at),
                    base_time: d.u64(at + 8),
                    base_price: d.u64(at + 16),
                    apr: d.u64(at + 24),
                    price_fix_duration: d.u64(at + 32),
                }
            }),
            enabled: d.bool(441),
        })
    }
}

pub struct Quoter {
    /// The Prop AMM instead of NAV
    pub is_prop_amm: bool,
    pub enabled: bool,
}

impl Quoter {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = Body::new(data, &QUOTER_ACCOUNT_DISCRIMINATOR, 75)?;
        Some(Self {
            is_prop_amm: match d.bytes(0) {
                [0] => false,
                [1] => true,
                _ => return None,
            },
            enabled: d.bool(9),
        })
    }
}

#[derive(Clone, Debug)]
pub struct FeeConfig {
    pub fee_vault: Pubkey,
    pub basis_points: u16,
    pub minimum: u64,
    pub enabled: bool,
}

impl FeeConfig {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = Body::new(data, &FEE_CONFIG_ACCOUNT_DISCRIMINATOR, 117)?;
        Some(Self {
            fee_vault: d.key(8),
            basis_points: d.u16(41),
            minimum: d.u64(43),
            enabled: d.bool(51),
        })
    }
}

/// The TVL fraction that caps the curve's liquidity, in basis points: the lower of a
/// `VaultConfig`'s refill and hard-wall targets, where zero means unset.
pub fn load_curve_target_bps(data: &[u8]) -> Option<u16> {
    let d = Body::new(data, &VAULT_CONFIG_ACCOUNT_DISCRIMINATOR, 110)?;
    let targets = [d.u16(41), d.u16(46)];
    Some(
        targets
            .into_iter()
            .filter(|bps| *bps > 0)
            .min()
            .unwrap_or(0),
    )
}

/// Sell-side curve settings and pressure of a `PropAmmState`, and its cadence `u0` max.
pub fn load_prop_amm(data: &[u8]) -> Option<(DampeningState, u32)> {
    let d = Body::new(data, &PROP_AMM_STATE_ACCOUNT_DISCRIMINATOR, 331)?;
    let state = DampeningState {
        epoch_duration_seconds: d.u64(96),
        exponent_scaled: d.u32(104),
        cadence_threshold: d.u32(108),
        cadence_wave_scaled: d.u32(112),
        wall_sensitivity_scaled: d.u32(116),
        max_haircut_bps: d.u16(120),
        sell_volume: d.volume(122)?,
        buy_volume: d.volume(138)?,
        prev_net_sell_volume: d.volume(154)?,
        epoch_start: d.time(186)?,
        sell_trade_count: d.u32(194),
    };
    Some((state, d.u32(203)))
}

/// Cached total of the token accounts excluded from circulating supply.
pub fn load_excluded_supply(data: &[u8]) -> Option<u64> {
    Some(Body::new(data, &SUPPLY_EXCLUSIONS_ACCOUNT_DISCRIMINATOR, 762)?.u64(673))
}

/// The accrual inputs of a BUFFER.
#[derive(Clone, Debug)]
pub struct Buffer {
    pub gross_apr: u64,
    pub previous_supply: u64,
    pub last_accrual: u64,
    /// Whether the reserve, management and performance vaults can receive an accrual
    pub mints_to: [bool; 3],
}

impl Buffer {
    /// The `["buffer_state"]` singleton, active for ONyc until the one-way switch.
    pub fn load_legacy(data: &[u8]) -> Option<Self> {
        let d = Body::new(data, &BUFFER_STATE_ACCOUNT_DISCRIMINATOR, 205)?;
        Some(Self {
            gross_apr: d.u64(32),
            previous_supply: d.u64(40),
            last_accrual: d.time(61)?,
            mints_to: [d.u64(32) > 0, d.u16(48) > 0, d.u16(50) > 0],
        })
    }

    /// The `["buffer", mint]` state.
    pub fn load_per_mint(data: &[u8]) -> Option<Self> {
        let d = Body::new(data, &MANAGED_BUFFER_STATE_ACCOUNT_DISCRIMINATOR, 294)?;
        Some(Self {
            previous_supply: d.u64(128),
            last_accrual: d.time(144)?,
            gross_apr: d.u64(152),
            mints_to: [d.u64(152) > 0, d.u16(160) > 0, d.u16(162) > 0],
        })
    }
}
