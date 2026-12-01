//! Jupiter `Amm` adapter for OnRe's ONyc/USDG prop AMM (v5 `open_swap_buy` / `open_swap_sell`).
//!
//! Pricing math comes from `onre-pricing`; account decoding and PDA derivation are ported
//! from `onre-titan`. The quote is computed at `AmmContext::clock_ref`'s unix timestamp.

use jupiter_amm_interface::{
    AccountProvider, Amm, AmmContext, AmmError, AmmLabel, ClockRef, KeyedAccount, Quote,
    QuoteParams, SingleProgramAmm, Swap, SwapAndAccountMetas, SwapMode, SwapParams,
    single_program_amm,
};
use onre_pricing::{
    MAX_VECTORS, PriceVector, buy, calculate_step_price_at, find_active_vector_at, sell,
    types::{DampeningState, LiquidityParams},
};
use solana_account::ReadableAccount;
use solana_instruction::AccountMeta;
use solana_pubkey::{Pubkey, pubkey};
use std::sync::atomic::Ordering;

pub const ONRE_PROGRAM_ID: Pubkey = pubkey!("onreuGhHHgVzMWSkj2oQDLDtvvGvoepBPkqyaubFcwe");
/// The mainnet ONyc/USDG offer (`offer` PDA of USDG -> ONyc); the pool key for Jupiter.
pub const ONYC_USDG_OFFER: Pubkey = pubkey!("8w1BAUUn6RbAtU3BuCUNXzHR7cxNyNga9pJLQYgpXJU");
/// `state.main_offer` today (the USDC -> ONyc offer). Its price sets the TVL for the hard wall.
pub const MAIN_OFFER: Pubkey = pubkey!("E88zkA9Pxb1i8EfSHrEW5ZUe6hiQbo8DHWQ3WhDFw7p6");
pub const ONYC_MINT: Pubkey = pubkey!("5Y8NV33Vv7WbnLfq3zBcKSdYPrk7g2KoiQoe7M2tcxp5");
pub const USDG_MINT: Pubkey = pubkey!("2u1tszSeqZ3qBWF3uNGPFc8TzMk2tdiwknnRMWGWjGWH");

/// `Swap::Placeholder` data byte: the encoder maps it to the instruction discriminator.
pub const OP_BUY: u8 = 0;
pub const OP_SELL: u8 = 1;
pub const OPEN_SWAP_BUY_DISCRIMINATOR: [u8; 8] = [143, 202, 194, 184, 129, 189, 219, 139];
pub const OPEN_SWAP_SELL_DISCRIMINATOR: [u8; 8] = [93, 206, 188, 72, 45, 138, 181, 71];

/// Native instruction data for `Swap::Placeholder { data: Some([op]) }`:
/// `discriminator(8) + amount(u64) + minimum_out(u64)`. `op` must be [`OP_BUY`] or [`OP_SELL`].
///
/// Jupiter passes `minimum_out = 0`: it checks slippage once at the end of the route, not per
/// leg. Callers with their own bound can pass it here.
pub fn encode_swap_data(
    swap: &Swap,
    in_amount: u64,
    minimum_out: u64,
) -> Result<Vec<u8>, AmmError> {
    let disc = match swap {
        Swap::Placeholder { data: Some(d) } => match d.as_slice() {
            [OP_BUY] => OPEN_SWAP_BUY_DISCRIMINATOR,
            [OP_SELL] => OPEN_SWAP_SELL_DISCRIMINATOR,
            _ => return Err(format!("invalid swap data: {d:?}").into()),
        },
        _ => return Err(format!("unexpected swap variant: {swap:?}").into()),
    };
    let mut out = disc.to_vec();
    out.extend_from_slice(&in_amount.to_le_bytes());
    out.extend_from_slice(&minimum_out.to_le_bytes());
    Ok(out)
}

const TOKEN_PROGRAM: Pubkey = pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const TOKEN_22_PROGRAM: Pubkey = pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
const ATA_PROGRAM: Pubkey = pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const SYSVAR_INSTRUCTIONS: Pubkey = pubkey!("Sysvar1nstructions1111111111111111111111111");
const SYSTEM_PROGRAM: Pubkey = pubkey!("11111111111111111111111111111111");

const DISC_OFFER: [u8; 8] = [215, 88, 60, 71, 170, 162, 73, 229];
const DISC_STATE: [u8; 8] = [216, 146, 107, 94, 104, 75, 182, 177];
const DISC_REDEMPTION_OFFER: [u8; 8] = [170, 229, 178, 15, 184, 107, 140, 41];
const DISC_PAIR_STATE: [u8; 8] = [83, 138, 171, 182, 7, 98, 212, 149];
const DISC_EXCLUDED_BALANCE: [u8; 8] = [148, 113, 150, 192, 170, 44, 10, 140];

fn pda(seeds: &[&[u8]]) -> Pubkey {
    Pubkey::find_program_address(seeds, &ONRE_PROGRAM_ID).0
}

fn ata(owner: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ATA_PROGRAM,
    )
    .0
}

/// Little-endian reader over an account's payload (after the 8-byte discriminator).
struct Rd<'a>(&'a [u8]);

impl<'a> Rd<'a> {
    /// Checks discriminator and minimum payload length.
    fn new(
        data: &'a [u8],
        disc: &[u8; 8],
        payload_len: usize,
        what: &str,
    ) -> Result<Self, AmmError> {
        if data.len() < 8 + payload_len || data[..8] != *disc {
            return Err(format!("invalid {what} account").into());
        }
        Ok(Self(&data[8..]))
    }
    fn arr<const N: usize>(&self, o: usize) -> [u8; N] {
        self.0[o..o + N].try_into().unwrap()
    }
    fn key(&self, o: usize) -> Pubkey {
        Pubkey::new_from_array(self.arr(o))
    }
    fn u8(&self, o: usize) -> u8 {
        self.0[o]
    }
    fn u16(&self, o: usize) -> u16 {
        u16::from_le_bytes(self.arr(o))
    }
    fn u32(&self, o: usize) -> u32 {
        u32::from_le_bytes(self.arr(o))
    }
    fn u64(&self, o: usize) -> u64 {
        u64::from_le_bytes(self.arr(o))
    }
    fn i64(&self, o: usize) -> i64 {
        i64::from_le_bytes(self.arr(o))
    }
}

#[derive(Clone)]
struct OfferData {
    token_in_mint: Pubkey,
    token_out_mint: Pubkey,
    vectors: [PriceVector; MAX_VECTORS],
    fee_bps_permissionless: u16,
    allow_permissionless: bool,
    disabled: bool,
}

impl OfferData {
    // token_in(32) token_out(32) vectors(10*40) fee(2) bump needs_approval allow_perm disabled fee_perm(2) reserved(128)
    fn load(data: &[u8]) -> Result<Self, AmmError> {
        let r = Rd::new(data, &DISC_OFFER, 600, "offer")?;
        let mut vectors = [PriceVector::default(); MAX_VECTORS];
        for (i, v) in vectors.iter_mut().enumerate() {
            let o = 64 + i * 40;
            *v = PriceVector {
                start_time: r.u64(o),
                base_time: r.u64(o + 8),
                base_price: r.u64(o + 16),
                apr: r.u64(o + 24),
                price_fix_duration: r.u64(o + 32),
            };
        }
        Ok(Self {
            token_in_mint: r.key(0),
            token_out_mint: r.key(32),
            vectors,
            allow_permissionless: r.u8(468) != 0,
            disabled: r.u8(469) != 0,
            fee_bps_permissionless: r.u16(470),
        })
    }
}

#[derive(Clone)]
struct PairState {
    enabled: bool,
    minimum_sell_haircut_onyc: u64,
    dampening: DampeningState,
}

impl PairState {
    fn load(data: &[u8]) -> Result<Self, AmmError> {
        let r = Rd::new(data, &DISC_PAIR_STATE, 452, "prop amm pair state")?;
        let enabled = match r.u8(96) {
            0 => false,
            1 => true,
            _ => return Err("invalid prop amm pair state account".into()),
        };
        Ok(Self {
            enabled,
            minimum_sell_haircut_onyc: r.u64(123),
            dampening: DampeningState {
                max_haircut_bps: r.u16(97),
                exponent_scaled: r.u32(99),
                cadence_threshold: r.u32(103),
                cadence_wave_scaled: r.u32(107),
                epoch_duration_seconds: r.i64(111) as u64,
                wall_sensitivity_scaled: r.u32(119),
                sell_volume: r.u64(131),
                buy_volume: r.u64(139),
                prev_net_sell_volume: r.u64(147),
                sell_trade_count: r.u32(155),
                epoch_start: r.i64(159) as u64,
            },
        })
    }
}

/// Everything `update` reads from chain.
#[derive(Clone)]
struct Live {
    offer: OfferData,
    is_killed: bool,
    max_supply: u64,
    max_mint_amount: u64,
    /// ONyc mint authority is the program's `mint_authority` PDA: buys mint (and are capped),
    /// otherwise they pay out of the offer vault.
    program_mints_onyc: bool,
    /// `state.main_offer` vectors: the NAV that prices the TVL of the hard wall.
    main_vectors: [PriceVector; MAX_VECTORS],
    pair: PairState,
    redemption_disabled: bool,
    redemption_fee_bps_sell: u16,
    vault_target_bps: u16,
    redemption_vault_balance: u64,
    excluded_balance: u64,
    usdg_decimals: u8,
    onyc_decimals: u8,
    onyc_supply: u64,
    usdg_program: Pubkey,
    onyc_program: Pubkey,
}

#[derive(Clone)]
pub struct OnreJupiterAmm {
    offer_key: Pubkey,
    /// Offer as decoded from the keyed account; replaced by `update`.
    offer: OfferData,
    clock_ref: ClockRef,
    state_key: Pubkey,
    pair_key: Pubkey,
    redemption_offer_key: Pubkey,
    redemption_vault_authority: Pubkey,
    excluded_balance_key: Pubkey,
    live: Option<Live>,
}

single_program_amm!(OnreJupiterAmm, ONRE_PROGRAM_ID, "OnRe");

impl OnreJupiterAmm {
    fn live(&self) -> Result<&Live, AmmError> {
        self.live.as_ref().ok_or_else(|| "amm not updated".into())
    }

    fn redemption_vault_atas(&self) -> [Pubkey; 2] {
        [TOKEN_PROGRAM, TOKEN_22_PROGRAM].map(|p| {
            ata(
                &self.redemption_vault_authority,
                &self.offer.token_in_mint,
                &p,
            )
        })
    }

    fn quote_buy(&self, l: &Live, now: u64, amount: u64) -> Result<u64, AmmError> {
        let vector = find_active_vector_at(&l.offer.vectors, now).map_err(|e| e.to_string())?;
        let out = buy::calculate_amount_out_from_vector(
            vector,
            now,
            amount,
            l.offer.fee_bps_permissionless,
            l.usdg_decimals,
            l.onyc_decimals,
        )
        .map_err(|e| e.to_string())?;
        // 0 disables either cap; both only apply when the program mints the output.
        if l.program_mints_onyc {
            if l.max_mint_amount > 0 && out > l.max_mint_amount {
                return Err("max mint amount exceeded".into());
            }
            if l.max_supply > 0 && l.onyc_supply.checked_add(out).ok_or("overflow")? > l.max_supply
            {
                return Err("max supply exceeded".into());
            }
        }
        Ok(out)
    }

    fn quote_sell(&self, l: &Live, now: u64, amount: u64) -> Result<u64, AmmError> {
        let vector = find_active_vector_at(&l.offer.vectors, now).map_err(|e| e.to_string())?;
        let price = |v: &PriceVector| {
            calculate_step_price_at(v.apr, v.base_price, v.base_time, v.price_fix_duration, now)
        };
        // The sell is priced on the pool's offer, the TVL on `state.main_offer`.
        let main_vector = find_active_vector_at(&l.main_vectors, now).map_err(|e| e.to_string())?;
        sell::calculate_amount_out_with_tvl_price(
            amount,
            price(vector).map_err(|e| e.to_string())?,
            price(main_vector).map_err(|e| e.to_string())?,
            now,
            l.redemption_fee_bps_sell,
            l.onyc_decimals,
            l.usdg_decimals,
            l.pair.minimum_sell_haircut_onyc,
            &LiquidityParams {
                liquidity: l.redemption_vault_balance,
                liquidity_cap_target_bps: l.vault_target_bps,
                circulating_supply: l.onyc_supply.saturating_sub(l.excluded_balance),
                dampening: l.pair.dampening,
            },
        )
        .map_err(|e| e.to_string().into())
    }
}

impl Amm for OnreJupiterAmm {
    fn from_keyed_account(
        keyed_account: &KeyedAccount,
        amm_context: &AmmContext,
    ) -> Result<Self, AmmError> {
        if keyed_account.account.owner() != &ONRE_PROGRAM_ID {
            return Err("offer is not owned by the OnRe program".into());
        }
        let offer = OfferData::load(keyed_account.account.data())?;
        let key = keyed_account.key;
        let expected = pda(&[
            b"offer",
            offer.token_in_mint.as_ref(),
            offer.token_out_mint.as_ref(),
        ]);
        if key != expected {
            return Err("offer key is not the canonical offer PDA".into());
        }
        if !offer.allow_permissionless {
            return Err("offer does not allow permissionless swaps".into());
        }
        Ok(Self {
            offer_key: key,
            pair_key: pda(&[b"prop_amm_pair", key.as_ref()]),
            // The redemption offer runs the opposite direction (ONyc -> USDG).
            redemption_offer_key: pda(&[
                b"redemption_offer",
                offer.token_out_mint.as_ref(),
                offer.token_in_mint.as_ref(),
            ]),
            state_key: pda(&[b"state"]),
            redemption_vault_authority: pda(&[b"redemption_offer_vault_authority"]),
            excluded_balance_key: pda(&[b"circ_supply_excl_balance"]),
            offer,
            clock_ref: amm_context.clock_ref.clone(),
            live: None,
        })
    }

    fn label(&self) -> AmmLabel {
        Self::LABEL
    }

    fn program_id(&self) -> Pubkey {
        ONRE_PROGRAM_ID
    }

    fn key(&self) -> Pubkey {
        self.offer_key
    }

    /// `[USDG, ONyc]` (offer `token_in`, `token_out`).
    fn get_reserve_mints(&self) -> Vec<Pubkey> {
        vec![self.offer.token_in_mint, self.offer.token_out_mint]
    }

    fn get_accounts_to_update(&self) -> Vec<Pubkey> {
        let [vault, vault_22] = self.redemption_vault_atas();
        vec![
            self.offer_key,
            self.state_key,
            MAIN_OFFER,
            self.offer.token_in_mint,
            self.offer.token_out_mint,
            self.pair_key,
            self.redemption_offer_key,
            vault,
            vault_22,
            self.excluded_balance_key,
        ]
    }

    fn update(&mut self, accounts: impl AccountProvider) -> Result<(), AmmError> {
        // A failed update must not leave stale quotes behind.
        self.live = None;
        let data = |k: &Pubkey| Ok::<_, AmmError>(accounts.try_get(k)?.data().to_vec());
        let owner = |k: &Pubkey| Ok::<_, AmmError>(*accounts.try_get(k)?.owner());

        let offer = OfferData::load(&data(&self.offer_key)?)?;
        if (offer.token_in_mint, offer.token_out_mint)
            != (self.offer.token_in_mint, self.offer.token_out_mint)
        {
            return Err("offer mints changed".into());
        }

        // `state.main_offer` is not known before `state` is read, so it is pinned to the
        // current one (checked below); a change needs a new release.
        let main = OfferData::load(&data(&MAIN_OFFER)?)?;
        if owner(&MAIN_OFFER)? != ONRE_PROGRAM_ID
            || main.token_out_mint != self.offer.token_out_mint
        {
            return Err("invalid main offer account".into());
        }

        let s = data(&self.state_key)?;
        // State is borsh: boss(32) proposed_boss(32) is_killed(1) onyc_mint(32) admins(20*32)
        // approver1(32) approver2(32) bump(1) max_supply(8) redemption_admin(32) max_mint_amount(8) main_offer(32) reserved(56)
        let st = Rd::new(&s, &DISC_STATE, 938, "state")?;

        if st.key(850) != MAIN_OFFER {
            return Err("state.main_offer changed".into());
        }

        let ro = data(&self.redemption_offer_key)?;
        // offer(32) in(32) out(32) executed(16) requested(16) fee(2) counter(8) bump(1) vault_target_bps(2) disabled(1) fee_sell(2) reserved(104)
        let ro = Rd::new(&ro, &DISC_REDEMPTION_OFFER, 246, "redemption offer")?;

        let ex = data(&self.excluded_balance_key)?;
        let ex = Rd::new(&ex, &DISC_EXCLUDED_BALANCE, 56, "excluded balance")?;

        // Mint base layout (both token programs): supply @36, decimals @44.
        let usdg = data(&offer.token_in_mint)?;
        let onyc = data(&offer.token_out_mint)?;
        if usdg.len() < 82 || onyc.len() < 82 {
            return Err("invalid mint account".into());
        }
        let usdg_program = owner(&offer.token_in_mint)?;
        let onyc_program = owner(&offer.token_out_mint)?;

        let [vault, vault_22] = self.redemption_vault_atas();
        let vault = match usdg_program {
            p if p == TOKEN_PROGRAM => vault,
            p if p == TOKEN_22_PROGRAM => vault_22,
            _ => return Err("unsupported token program".into()),
        };
        let vault = data(&vault)?;
        if vault.len() < 72 {
            return Err("invalid redemption vault account".into());
        }

        self.live = Some(Live {
            is_killed: st.u8(64) != 0,
            max_supply: st.u64(802),
            max_mint_amount: st.u64(842),
            program_mints_onyc: onyc[..4] == [1, 0, 0, 0]
                && onyc[4..36] == pda(&[b"mint_authority"]).to_bytes(),
            main_vectors: main.vectors,
            pair: PairState::load(&data(&self.pair_key)?)?,
            redemption_disabled: ro.u8(141) != 0,
            redemption_fee_bps_sell: ro.u16(142),
            vault_target_bps: ro.u16(139),
            redemption_vault_balance: u64::from_le_bytes(vault[64..72].try_into().unwrap()),
            excluded_balance: ex.u64(0),
            usdg_decimals: usdg[44],
            onyc_decimals: onyc[44],
            onyc_supply: u64::from_le_bytes(onyc[36..44].try_into().unwrap()),
            usdg_program,
            onyc_program,
            offer,
        });
        Ok(())
    }

    fn quote(&self, p: &QuoteParams) -> Result<Quote, AmmError> {
        if p.swap_mode != SwapMode::ExactIn {
            return Err("exact out is not supported".into());
        }
        let l = self.live()?;
        if !self.is_active() {
            return Err("venue is not active".into());
        }
        let now = u64::try_from(self.clock_ref.unix_timestamp.load(Ordering::Relaxed))
            .map_err(|_| "negative clock")?;
        let out_amount = if (p.input_mint, p.output_mint) == (USDG_MINT, ONYC_MINT) {
            self.quote_buy(l, now, p.amount)?
        } else if (p.input_mint, p.output_mint) == (ONYC_MINT, USDG_MINT) {
            self.quote_sell(l, now, p.amount)?
        } else {
            return Err("unsupported mint pair".into());
        };
        if out_amount == 0 {
            return Err("zero output".into());
        }
        // Fees are already inside out_amount (the rate is the net price), so fee_amount stays 0.
        Ok(Quote {
            in_amount: p.amount,
            out_amount,
            ..Default::default()
        })
    }

    fn get_swap_and_account_metas(&self, sp: &SwapParams) -> Result<SwapAndAccountMetas, AmmError> {
        let l = self.live()?;
        let is_buy = match (sp.source_mint, sp.destination_mint) {
            (USDG_MINT, ONYC_MINT) => true,
            (ONYC_MINT, USDG_MINT) => false,
            _ => return Err("unsupported mint pair".into()),
        };
        let user = sp.token_transfer_authority;
        let (usdg_p, onyc_p) = (&l.usdg_program, &l.onyc_program);
        // token_in / token_out of the *swap*, with their token programs.
        let (tin, tin_p, tout, tout_p) = if is_buy {
            (&USDG_MINT, usdg_p, &ONYC_MINT, onyc_p)
        } else {
            (&ONYC_MINT, onyc_p, &USDG_MINT, usdg_p)
        };

        let offer_va = pda(&[b"offer_vault_authority"]);
        let redemption_va = self.redemption_vault_authority;
        let proceeds = pda(&[b"configurable_vault", b"prop_amm_proceeds"]);
        let fee_vault = pda(&[
            b"configurable_vault",
            if is_buy {
                b"prop_amm_buy_fee".as_slice()
            } else {
                b"prop_amm_sell_fee".as_slice()
            },
        ]);
        let permissionless = pda(&[b"permissionless-1"]);
        let mint_authority = pda(&[b"mint_authority"]);
        let reserve_va = pda(&[b"reserve_vault_authority"]);
        let mgmt = pda(&[b"configurable_vault", b"management_fee"]);
        let perf = pda(&[b"configurable_vault", b"performance_fee"]);

        // The program only accepts the signer's canonical ATAs (and creates the output ATA with
        // the signer as payer), so reject any other account instead of building a failing swap.
        let (user_in, user_out) = (ata(&user, tin, tin_p), ata(&user, tout, tout_p));
        if !sp.missing_dynamic_accounts_as_default
            && (sp.source_token_account, sp.destination_token_account) != (user_in, user_out)
        {
            return Err("token accounts must be the signer's canonical ATAs".into());
        }

        let w = |k: Pubkey| AccountMeta::new(k, false);
        let r = |k: Pubkey| AccountMeta::new_readonly(k, false);
        // Shared prefix: offer .. token_out program, user ATAs.
        let mut m = vec![
            w(self.offer_key),
            w(self.pair_key),
            r(self.redemption_offer_key),
            r(self.state_key),
            r(offer_va),
        ];
        m.push(r(redemption_va));
        if is_buy {
            m.push(w(ata(&offer_va, tin, tin_p)));
            m.push(w(ata(&offer_va, tout, tout_p)));
            m.push(w(ata(&redemption_va, tin, tin_p)));
        } else {
            m.push(w(ata(&redemption_va, tin, tin_p)));
            m.push(w(ata(&redemption_va, tout, tout_p)));
        }
        m.extend([
            w(*tin),
            r(*tin_p),
            w(*tout),
            r(*tout_p),
            w(user_in),
            w(user_out),
            w(proceeds),
            w(ata(&proceeds, tin, tin_p)),
            w(fee_vault),
            w(ata(&fee_vault, tin, tin_p)),
        ]);
        if is_buy {
            m.extend([
                r(permissionless),
                w(ata(&permissionless, tin, tin_p)),
                w(ata(&permissionless, tout, tout_p)),
            ]);
        }
        m.extend([
            r(mint_authority),
            // BufferAccrualAccounts
            w(pda(&[b"buffer_state"])),
            w(ata(&reserve_va, &ONYC_MINT, onyc_p)),
            w(ata(&mgmt, &ONYC_MINT, onyc_p)),
            w(ata(&perf, &ONYC_MINT, onyc_p)),
            w(pda(&[b"market_stats"])),
            r(self.excluded_balance_key),
            r(SYSVAR_INSTRUCTIONS),
            AccountMeta::new(user, true),
            r(ATA_PROGRAM),
            r(SYSTEM_PROGRAM),
            r(MAIN_OFFER),
        ]);
        if !is_buy {
            m.push(r(ata(&offer_va, &ONYC_MINT, onyc_p)));
        }
        Ok(SwapAndAccountMetas {
            swap: Swap::Placeholder {
                data: Some(vec![if is_buy { OP_BUY } else { OP_SELL }]),
            },
            account_metas: m,
        })
    }

    /// Buys use 34 accounts, sells 31; the trait is not direction-aware, so this is the max.
    fn get_accounts_len(&self) -> usize {
        34
    }

    fn program_dependencies(&self) -> Vec<(Pubkey, String)> {
        vec![]
    }

    fn is_active(&self) -> bool {
        self.live.as_ref().is_some_and(|l| {
            !l.is_killed
                && !l.offer.disabled
                && l.offer.allow_permissionless
                && l.pair.enabled
                && !l.redemption_disabled
        })
    }
}
