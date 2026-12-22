//! One directed V6 offer: its accounts, status, quote and instruction.
use std::collections::HashMap;

use super::accounts::{
    load_excluded_supply, Buffer, FeeConfig, ManagedTokenConfig, OfferAccess, OfferConfig,
    OfferExecution, Pricer, PropAmmState, Quoter, QuoterKind, VaultConfig,
};
use crate::constants::*;
use crate::errors::OnreError;
use crate::state::State;
use crate::token_info::TokenInfo;
use onre_pricing::modular::{self, Direction, NavParams, QuoteParams};
use onre_pricing::{calculate_step_price_at, find_active_vector_at, PriceVector, PricingError};
use solana_account::Account;
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;
use spl_associated_token_account::get_associated_token_address_with_program_id;
use spl_token_2022::extension::{
    pausable::PausableConfig, transfer_fee::TransferFeeConfig, BaseStateWithExtensions,
    StateWithExtensions,
};

pub(super) type AccountMap = HashMap<Pubkey, Account>;

/// Whether an offer can be routed, and if not, why. Anything but `Active` quotes as
/// not enough liquidity.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModularStatus {
    Active,
    /// Global kill switch (`State.is_killed`), shared with v5
    KillSwitchActive,
    OfferDisabled,
    ManagedTokenDisabled,
    /// The offer's Pricer, or the canonical one that values the token's TVL
    PricerDisabled,
    QuoterDisabled,
    FeeConfigDisabled,
    /// The offer uses a Prop AMM quoter without its pressure state
    UnsupportedQuoter,
    /// Neither the program nor its configured multisig is the managed mint's authority
    ProgramNotMintAuthority,
    /// ONyc's supply exclusions have not been set
    SupplyExclusionsMissing,
    /// A mint has a current or scheduled Token-2022 transfer fee
    TransferFeeUnsupported,
    /// A Token-2022 mint is paused, which stops all its transfers, mints and burns
    TokenPaused,
    /// The token account of a sell's source vault, or of a buy's source or destination
    /// vault, is frozen. A buy that needs no refill would still execute with a frozen destination.
    VaultFrozen,
}

fn pda(seeds: &[&[u8]]) -> Pubkey {
    Pubkey::find_program_address(seeds, &ONRE_PROGRAM_ID).0
}

/// The canonical Pricer: USD denomination, instance zero.
fn canonical_pricer_key(managed_mint: &Pubkey) -> Pubkey {
    pda(&[SEED_PRICER, managed_mint.as_ref(), &[0], &[0; 8]])
}

struct AccountReader<'a>(&'a AccountMap);

impl AccountReader<'_> {
    /// Decodes a program account that must exist.
    fn required<T>(
        &self,
        key: Pubkey,
        load: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Result<T, OnreError> {
        self.optional(key, load)?
            .ok_or(OnreError::NoAccountFound(key))
    }

    /// Decodes a program account that may not have been created yet.
    fn optional<T>(
        &self,
        key: Pubkey,
        load: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Result<Option<T>, OnreError> {
        let Some(account) = self.0.get(&key).filter(|account| !account.data.is_empty()) else {
            return Ok(None);
        };
        check_owner(key, account)?;
        load(&account.data)
            .map(Some)
            .ok_or(OnreError::DeserializationFailed(key))
    }

    fn mint(&self, key: Pubkey) -> Result<MintInfo, OnreError> {
        let account = self.0.get(&key).ok_or(OnreError::NoAccountFound(key))?;
        MintInfo::load(key, account, self.epoch())
    }

    /// The cluster epoch from the Clock sysvar, or 0 if the cache does not hold it. An
    /// epoch older than the current one only keeps a retired transfer fee in effect.
    fn epoch(&self) -> u64 {
        self.0
            .get(&SYSVAR_CLOCK)
            .and_then(|clock| clock.data.get(16..24)?.try_into().ok())
            .map_or(0, u64::from_le_bytes)
    }

    /// `owner`'s ATA. Holds zero while it does not exist, as on chain.
    fn holding(&self, owner: &Pubkey, token: &TokenInfo) -> Result<Holding, OnreError> {
        let key = token.get_associated_token_address(owner);
        let Some(account) = self.0.get(&key).filter(|account| !account.data.is_empty()) else {
            return Ok(Holding::default());
        };
        StateWithExtensions::<spl_token_2022::state::Account>::unpack(&account.data)
            .map(|account| Holding {
                amount: account.base.amount,
                frozen: account.base.is_frozen(),
            })
            .map_err(|_| OnreError::DeserializationFailed(key))
    }

    /// The curve target of a liquidity vault. Only `VaultConfig` vaults have targets;
    /// legacy vaults may serve as custody without any. One of those, the redemption
    /// authority, is a bare signing PDA with no account behind it.
    fn curve_target_bps(&self, key: Pubkey) -> Result<u16, OnreError> {
        if key == pda(&[SEED_REDEMPTION_OFFER_VAULT_AUTHORITY]) {
            return Ok(0);
        }
        let account = self.0.get(&key).ok_or(OnreError::NoAccountFound(key))?;
        if !account
            .data
            .starts_with(&VAULT_CONFIG_ACCOUNT_DISCRIMINATOR)
        {
            return Ok(0);
        }
        let vault = self.required(key, VaultConfig::load)?;
        Ok(modular::curve_target_bps(
            vault.refill_target_bps,
            vault.hard_wall_target_bps,
        ))
    }
}

fn check_owner(key: Pubkey, account: &Account) -> Result<(), OnreError> {
    if account.owner != ONRE_PROGRAM_ID {
        return Err(OnreError::InvalidAccountOwner {
            account: key,
            expected: ONRE_PROGRAM_ID,
            actual: account.owner,
        });
    }
    Ok(())
}

/// A vault's token account.
#[derive(Copy, Clone, Debug, Default)]
struct Holding {
    amount: u64,
    frozen: bool,
}

#[derive(Copy, Clone, Debug)]
struct MintInfo {
    token: TokenInfo,
    authority: Option<Pubkey>,
    charges_fee: bool,
    paused: bool,
}

impl MintInfo {
    fn load(key: Pubkey, account: &Account, epoch: u64) -> Result<Self, OnreError> {
        let token = TokenInfo::new(&key, account)?;
        let mint = StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&account.data)
            .map_err(|_| OnreError::DeserializationFailed(key))?;
        // The program rejects a fee in the current epoch. A scheduled one is rejected
        // too, since it may take effect before the next refresh.
        let charges_fee = mint.get_extension::<TransferFeeConfig>().is_ok_and(|fees| {
            [fees.get_epoch_fee(epoch), &fees.newer_transfer_fee]
                .iter()
                .any(|fee| {
                    u16::from(fee.transfer_fee_basis_points) > 0 || u64::from(fee.maximum_fee) > 0
                })
        });
        Ok(Self {
            token,
            authority: mint.base.mint_authority.into(),
            charges_fee,
            paused: mint
                .get_extension::<PausableConfig>()
                .is_ok_and(|config| config.paused.into()),
        })
    }
}

/// Everything read from chain besides the `OfferConfig` itself.
#[derive(Clone, Debug)]
struct OfferData {
    state: State,
    managed_token: ManagedTokenConfig,
    pricer: Pricer,
    canonical_pricer: Pricer,
    quoter: Quoter,
    prop_amm: Option<PropAmmState>,
    fee: FeeConfig,
    token_in: MintInfo,
    token_out: MintInfo,
    /// Asset holding and target of the vault the curve prices against
    liquidity: Holding,
    curve_target_bps: u16,
    /// Managed tokens a buy pays out of, when it does not mint
    buy_inventory: Option<Holding>,
    excluded_supply: Option<u64>,
    /// The BUFFER that currently accrues, if it is initialized
    buffer: Option<Buffer>,
}

/// One directed OfferConfig with the accounts it needs.
#[derive(Clone, Debug)]
pub struct ModularOffer {
    key: Pubkey,
    config: OfferConfig,
    data: Option<OfferData>,
}

impl ModularOffer {
    pub(super) fn from_account(key: Pubkey, account: &Account) -> Result<Self, OnreError> {
        check_owner(key, account)?;
        let config =
            OfferConfig::load(&account.data).ok_or(OnreError::DeserializationFailed(key))?;
        let expected = pda(&[
            SEED_OFFER_CONFIG,
            config.token_in_mint.as_ref(),
            config.token_out_mint.as_ref(),
            &config.instance_id.to_le_bytes(),
        ]);
        if key != expected {
            return Err(OnreError::InvalidPda {
                expected,
                actual: key,
            });
        }
        if config.access != OfferAccess::Permissionless
            || config.execution != OfferExecution::Instant
        {
            return Err(OnreError::PermissionlessNotAllowed);
        }
        Ok(Self {
            key,
            config,
            data: None,
        })
    }

    pub fn key(&self) -> Pubkey {
        self.key
    }

    pub fn config(&self) -> &OfferConfig {
        &self.config
    }

    pub fn initialized(&self) -> bool {
        self.data.is_some()
    }

    fn data(&self) -> Result<&OfferData, OnreError> {
        self.data.as_ref().ok_or(OnreError::NotInitialized)
    }

    /// The input and output token, once loaded.
    pub(super) fn tokens(&self) -> Option<(TokenInfo, TokenInfo)> {
        let data = self.data.as_ref()?;
        Some((data.token_in.token, data.token_out.token))
    }

    /// Accounts to fetch, all derived from the OfferConfig. The vault balances are
    /// listed for both token programs, since the mints may not be loaded yet.
    pub(super) fn required_pubkeys(&self) -> Vec<Pubkey> {
        let c = &self.config;
        let managed = c.managed_mint();
        let mut keys = vec![
            self.key,
            pda(&[SEED_STATE]),
            pda(&[SEED_MANAGED_TOKEN, managed.as_ref()]),
            c.pricer,
            canonical_pricer_key(&managed),
            c.quoter,
            c.fee_config,
            c.token_in_mint,
            c.token_out_mint,
            pda(&[SEED_SUPPLY_EXCLUSIONS, managed.as_ref()]),
            pda(&[SEED_BUFFER, managed.as_ref()]),
            pda(&[SEED_BUFFER_STATE]),
            SYSVAR_CLOCK,
        ];
        keys.extend(c.pressure_state);
        let inventory = c.source_vault.filter(|_| c.direction == Direction::Buy);
        for (vault, mint) in [
            (c.curve_vault(), c.asset_mint()),
            (inventory, c.token_out_mint),
        ] {
            let Some(vault) = vault else { continue };
            keys.push(vault);
            for program in [TOKEN_PROGRAM, TOKEN_22_PROGRAM] {
                keys.push(get_associated_token_address_with_program_id(
                    &vault, &mint, &program,
                ));
            }
        }
        keys
    }

    /// Drops the loaded data, so that the offer cannot quote until it is loaded again.
    pub(super) fn invalidate(&mut self) {
        self.data = None;
    }

    /// Reloads the OfferConfig alone. Returns whether it references other components
    /// than before; its data must then be fetched again.
    pub(super) fn refresh_config(&mut self, accounts: &AccountMap) -> Result<bool, OnreError> {
        let account = accounts
            .get(&self.key)
            .ok_or(OnreError::NoAccountFound(self.key))?;
        let before = self.required_pubkeys();
        self.config = Self::from_account(self.key, account)?.config;
        Ok(before != self.required_pubkeys())
    }

    pub(super) fn load_data(&mut self, accounts: &AccountMap) -> Result<(), OnreError> {
        let c = &self.config;
        let reader = AccountReader(accounts);
        let managed_mint = c.managed_mint();

        let state = reader.required(pda(&[SEED_STATE]), State::load)?;
        // Other managed tokens take a different account list.
        if state.onyc_mint != managed_mint {
            return Err(OnreError::InvalidMint(managed_mint));
        }
        let token_in = reader.mint(c.token_in_mint)?;
        let token_out = reader.mint(c.token_out_mint)?;
        let asset = match c.direction {
            Direction::Buy => token_in,
            Direction::Sell => token_out,
        };
        let (liquidity, curve_target_bps) = match c.curve_vault() {
            Some(vault) => (
                reader.holding(&vault, &asset.token)?,
                reader.curve_target_bps(vault)?,
            ),
            None => (Holding::default(), 0),
        };
        let buy_inventory = match (c.direction, c.source_vault) {
            (Direction::Buy, Some(vault)) => Some(reader.holding(&vault, &token_out.token)?),
            _ => None,
        };
        let buffer = if state.onyc_per_mint_buffer_active {
            let key = pda(&[SEED_BUFFER, managed_mint.as_ref()]);
            reader.optional(key, Buffer::load_managed)?
        } else {
            reader.optional(pda(&[SEED_BUFFER_STATE]), Buffer::load_legacy)?
        };

        self.data = Some(OfferData {
            state,
            managed_token: reader.required(
                pda(&[SEED_MANAGED_TOKEN, managed_mint.as_ref()]),
                ManagedTokenConfig::load,
            )?,
            pricer: reader.required(c.pricer, Pricer::load)?,
            canonical_pricer: reader.required(canonical_pricer_key(&managed_mint), Pricer::load)?,
            quoter: reader.required(c.quoter, Quoter::load)?,
            prop_amm: c
                .pressure_state
                .map(|key| reader.required(key, PropAmmState::load))
                .transpose()?,
            fee: reader.required(c.fee_config, FeeConfig::load)?,
            token_in,
            token_out,
            liquidity,
            curve_target_bps,
            buy_inventory,
            excluded_supply: reader.optional(
                pda(&[SEED_SUPPLY_EXCLUSIONS, managed_mint.as_ref()]),
                load_excluded_supply,
            )?,
            buffer,
        });
        Ok(())
    }

    /// Operational status from the last refresh. The kill switch dominates.
    pub fn status(&self) -> Result<ModularStatus, OnreError> {
        let d = self.data()?;
        let authority = d
            .managed_token
            .mint_multisig
            .unwrap_or_else(|| pda(&[SEED_MINT_AUTHORITY]));
        Ok(if d.state.is_killed() {
            ModularStatus::KillSwitchActive
        } else if !self.config.enabled {
            ModularStatus::OfferDisabled
        } else if !d.managed_token.enabled {
            ModularStatus::ManagedTokenDisabled
        } else if !d.pricer.enabled || !d.canonical_pricer.enabled {
            ModularStatus::PricerDisabled
        } else if !d.quoter.enabled {
            ModularStatus::QuoterDisabled
        } else if !d.fee.enabled {
            ModularStatus::FeeConfigDisabled
        } else if d.quoter.kind == QuoterKind::PropAmm && d.prop_amm.is_none() {
            ModularStatus::UnsupportedQuoter
        } else if self.managed(d).authority != Some(authority) {
            ModularStatus::ProgramNotMintAuthority
        } else if d.excluded_supply.is_none() {
            ModularStatus::SupplyExclusionsMissing
        } else if d.token_in.charges_fee || d.token_out.charges_fee {
            ModularStatus::TransferFeeUnsupported
        } else if d.token_in.paused || d.token_out.paused {
            ModularStatus::TokenPaused
        } else if d.liquidity.frozen || d.buy_inventory.is_some_and(|holding| holding.frozen) {
            ModularStatus::VaultFrozen
        } else {
            ModularStatus::Active
        })
    }

    fn managed<'a>(&self, data: &'a OfferData) -> &'a MintInfo {
        match self.config.direction {
            Direction::Buy => &data.token_out,
            Direction::Sell => &data.token_in,
        }
    }

    /// Output for a positive `amount` at `time`, or `None` if the offer cannot serve
    /// it. An input too small to pay anything out returns zero.
    pub(super) fn quote(&self, amount: u64, time: u64) -> Result<Option<u64>, OnreError> {
        if self.status()? != ModularStatus::Active {
            return Ok(None);
        }
        let d = self.data()?;
        let Some(excluded) = d.excluded_supply else {
            return Ok(None);
        };
        // The local clock may lag the cluster clock that wrote these timestamps, which
        // the program never sees in its future.
        let time = time
            .max(d.prop_amm.map_or(0, |state| state.pressure.epoch_start))
            .max(d.buffer.map_or(0, |buffer| buffer.last_accrual));

        let supply = self.managed(d).token.supply;
        let c = &self.config;
        let (asset_decimals, managed_decimals) = match c.direction {
            Direction::Buy => (c.token_in_decimals, c.token_out_decimals),
            Direction::Sell => (c.token_out_decimals, c.token_in_decimals),
        };
        let quoted = (|| {
            let (_, price) = price_at(&d.pricer.vectors, time)?;
            let (canonical, canonical_price) = price_at(&d.canonical_pricer.vectors, time)?;
            let (fee_bps, min_fee) = (d.fee.basis_points, d.fee.minimum_fee_amount);
            let out = match (d.quoter.kind, d.prop_amm) {
                (QuoterKind::PropAmm, Some(prop_amm)) => modular::calculate_amount_out(
                    amount,
                    time,
                    &QuoteParams {
                        direction: c.direction,
                        price,
                        canonical_price,
                        fee_bps,
                        min_fee,
                        asset_decimals,
                        managed_decimals,
                        circulating_supply: supply.saturating_sub(excluded),
                        liquidity: d.liquidity.amount,
                        curve_target_bps: d.curve_target_bps,
                        pressure: prop_amm.pressure,
                    },
                )?,
                // `status` already refused this combination.
                (QuoterKind::PropAmm, None) => return Err(PricingError::InsufficientLiquidity),
                // A linked pressure state records the trade but does not price it.
                (QuoterKind::Nav, _) => modular::calculate_nav_amount_out(
                    amount,
                    &NavParams {
                        direction: c.direction,
                        price,
                        fee_bps,
                        min_fee,
                        asset_decimals,
                        managed_decimals,
                    },
                )?,
            };
            let accrued = match d.buffer {
                Some(buffer) => modular::gross_buffer_accrual(
                    buffer.previous_supply,
                    buffer.gross_apr,
                    canonical.apr,
                    time - buffer.last_accrual,
                )?,
                None => 0,
            };
            Ok((out, accrued))
        })();
        let (out, accrued) = match quoted {
            Ok(quoted) => quoted,
            Err(PricingError::InvalidAmount) => return Ok(Some(0)),
            Err(
                PricingError::NoActiveVector
                | PricingError::TimeBeforeBase
                | PricingError::InsufficientLiquidity
                | PricingError::ZeroLiquidity
                | PricingError::MathOverflow,
            ) => return Ok(None),
            Err(error) => return Err(error.into()),
        };

        // The BUFFER mints first, even when the trade itself burns or pays from custody.
        let mints_fit = |minted: u64, supply_before: u64| {
            let m = &d.managed_token;
            minted == 0
                || (m.max_mint_amount == 0 || minted <= m.max_mint_amount)
                    && supply_before
                        .checked_add(minted)
                        .is_some_and(|supply| m.max_supply == 0 || supply <= m.max_supply)
        };
        // An inventory vault that receives BUFFER fees also gains this trade's accrual on
        // chain. Not counted: it only refuses a buy of nearly the whole inventory.
        let trade_fits = match (c.direction, d.buy_inventory) {
            (Direction::Buy, None) => mints_fit(out, supply.saturating_add(accrued)),
            (Direction::Buy, Some(inventory)) => out <= inventory.amount,
            // The curve already rejects a Prop AMM sell above the balance.
            (Direction::Sell, _) => out <= d.liquidity.amount,
        };
        Ok((mints_fit(accrued, supply) && trade_fits).then_some(out))
    }

    /// Builds `take_offer`. `deadline` is the last valid unix second, inclusive.
    pub(super) fn instruction(
        &self,
        user: Pubkey,
        amount: u64,
        minimum_amount_out: u64,
        deadline: u64,
    ) -> Result<Instruction, OnreError> {
        let d = self.data()?;
        let c = &self.config;
        let (token_in, token_out) = (d.token_in.token, d.token_out.token);
        let managed = self.managed(d).token;
        let input_ata = |owner: &Pubkey| token_in.get_associated_token_address(owner);
        let output_ata = |owner: &Pubkey| token_out.get_associated_token_address(owner);
        let managed_ata = |seeds: &[&[u8]]| managed.get_associated_token_address(&pda(seeds));

        let read = |key| AccountMeta::new_readonly(key, false);
        let write = |key| AccountMeta::new(key, false);
        // Anchor reads the program ID as an omitted optional account.
        let read_opt = |key: Option<Pubkey>| read(key.unwrap_or(ONRE_PROGRAM_ID));
        let write_opt = |key: Option<Pubkey>| key.map_or_else(|| read(ONRE_PROGRAM_ID), write);

        let singleton_stats = pda(&[SEED_MARKET_STATS]);
        let permissionless = pda(&[SEED_PERMISSIONLESS_AUTHORITY]);
        let mint = managed.pubkey;
        let mint = mint.as_ref();

        let accounts = vec![
            read(self.key),
            read(pda(&[SEED_MANAGED_TOKEN, mint])),
            read(c.pricer),
            read(c.quoter),
            read(c.fee_config),
            read(c.proceeds_vault),
            read(d.fee.fee_vault),
            write(token_in.pubkey),
            write(token_out.pubkey),
            write(input_ata(&user)),
            write(output_ata(&user)),
            // Sells have no proceeds: the managed input is burned or kept in custody.
            write_opt((c.direction == Direction::Buy).then(|| input_ata(&c.proceeds_vault))),
            write(input_ata(&d.fee.fee_vault)),
            read(pda(&[SEED_MINT_AUTHORITY])),
            read(pda(&[SEED_STATE])),
            // BUFFER and reporting accounts. Both the per-mint and the legacy set are
            // always passed, so OnRe's one-way BUFFER switch needs no router change.
            write(pda(&[SEED_BUFFER, mint])),
            read(canonical_pricer_key(&managed.pubkey)),
            write(d.managed_token.market_stats.unwrap_or(singleton_stats)),
            write(singleton_stats),
            read(pda(&[SEED_SUPPLY_EXCLUSIONS, mint])),
            write(managed_ata(&[SEED_BUFFER_RESERVE, mint])),
            write(managed_ata(&[SEED_BUFFER_MANAGEMENT, mint])),
            write(managed_ata(&[SEED_BUFFER_PERFORMANCE, mint])),
            read_opt(d.managed_token.mint_multisig),
            write(pda(&[SEED_BUFFER_STATE])),
            write(managed_ata(&[SEED_RESERVE_VAULT_AUTHORITY])),
            write(managed_ata(&[
                SEED_CONFIGURABLE_VAULT,
                SEED_MANAGEMENT_FEE_VAULT,
            ])),
            write(managed_ata(&[
                SEED_CONFIGURABLE_VAULT,
                SEED_PERFORMANCE_FEE_VAULT,
            ])),
            read(SYSVAR_INSTRUCTIONS),
            AccountMeta::new(user, true),
            read(token_in.get_token_program()),
            read(token_out.get_token_program()),
            read(ASSOCIATED_TOKEN_PROGRAM),
            read(SYSTEM_PROGRAM),
            // Custody. A role the offer does not configure must be omitted.
            write_opt(c.pressure_state),
            read_opt(c.source_vault),
            write_opt(c.source_vault.map(|vault| output_ata(&vault))),
            read_opt(c.destination_vault),
            write_opt(c.destination_vault.map(|vault| input_ata(&vault))),
            read_opt(c.haircut_vault),
            write_opt(c.haircut_vault.map(|vault| input_ata(&vault))),
            read(permissionless),
            write(input_ata(&permissionless)),
            write(output_ata(&permissionless)),
        ];

        let mut data = Vec::with_capacity(33);
        data.extend_from_slice(&TAKE_OFFER_DISCRIMINATOR);
        data.extend_from_slice(&amount.to_le_bytes());
        data.extend_from_slice(&minimum_amount_out.to_le_bytes());
        data.extend_from_slice(&deadline.to_le_bytes());
        // approval_message: None. Permissionless offers reject an approval.
        data.push(0);

        Ok(Instruction {
            program_id: ONRE_PROGRAM_ID,
            accounts,
            data,
        })
    }
}

fn price_at(vectors: &[PriceVector], time: u64) -> Result<(PriceVector, u64), PricingError> {
    let vector = *find_active_vector_at(vectors, time)?;
    let price = calculate_step_price_at(
        vector.apr,
        vector.base_price,
        vector.base_time,
        vector.price_fix_duration,
        time,
    )?;
    Ok((vector, price))
}
