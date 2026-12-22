use std::collections::HashMap;

use async_trait::async_trait;
use onre_pricing::types::LiquidityParams;
use onre_pricing::{
    calculate_step_price_at, find_active_vector_at, modular, DampeningState, PricingError,
};
use solana_account::Account;
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;
use spl_associated_token_account::get_associated_token_address_with_program_id;
use spl_token_2022::extension::StateWithExtensions;

use crate::accounts::*;
use crate::constants::*;
use crate::errors::OnreError;
use crate::token_info::TokenInfo;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum SwapType {
    ExactIn,
    ExactOut,
}

#[derive(Debug, Clone)]
pub struct QuoteRequest {
    pub input_mint: Pubkey,
    pub output_mint: Pubkey,
    pub amount: u64,
    pub swap_type: SwapType,
}

#[derive(Debug, Clone)]
pub struct QuoteResult {
    pub input_mint: Pubkey,
    pub output_mint: Pubkey,
    pub amount: u64,
    pub expected_output: u64,
    pub not_enough_liquidity: bool,
}

/// Protocol identifier for OnRe
#[derive(Debug, Copy, Clone)]
pub enum PoolProtocol {
    OnRe,
}

/// Trait for account caching
#[async_trait]
pub trait AccountsCache: Send + Sync {
    async fn get_account(&self, pubkey: &Pubkey) -> Result<Option<Account>, OnreError>;
    async fn get_accounts(&self, pubkeys: &[Pubkey]) -> Result<Vec<Option<Account>>, OnreError>;
}

/// Trait for constructing venue from account data
pub trait FromAccount {
    fn from_account(pubkey: &Pubkey, account: &Account) -> Result<Self, OnreError>
    where
        Self: Sized;
}

/// Whether the offer can be routed, and if not, why. Anything but `Active` quotes as not
/// enough liquidity.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum VenueStatus {
    Active,
    /// Global kill switch (`State.is_killed`)
    KillSwitchActive,
    OfferDisabled,
    ManagedTokenDisabled,
    PricerDisabled,
    QuoterDisabled,
    FeeConfigDisabled,
    /// Neither a Prop AMM sell nor a NAV buy, not priced by the canonical Pricer, or a sell
    /// for an asset with more decimals than ONyc
    UnsupportedRoute,
    /// Neither the program nor its configured multisig is the managed mint's authority
    ProgramNotMintAuthority,
    /// ONyc's supply exclusions have not been set
    SupplyExclusionsMissing,
    /// A mint has a current or scheduled Token-2022 transfer fee
    TransferFeeUnsupported,
    /// A Token-2022 mint is paused, which stops all its transfers, mints and burns
    TokenPaused,
    /// A Token-2022 mint calls a hook program on transfers
    TransferHookUnsupported,
    /// An OnRe token account that a swap can go through is frozen. A swap that happens to
    /// move nothing through it, such as a buy without a refill, would still execute.
    VaultFrozen,
}

/// Batches one refresh may fetch while the OfferConfig keeps changing.
const MAX_BATCHES: usize = 3;

type AccountMap = HashMap<Pubkey, Account>;

fn pda(seeds: &[&[u8]]) -> Pubkey {
    Pubkey::find_program_address(seeds, &ONRE_PROGRAM_ID).0
}

/// Decodes a program account, or returns `None` if it has not been created.
fn optional<T>(
    accounts: &AccountMap,
    key: Pubkey,
    load: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<Option<T>, OnreError> {
    let Some(account) = accounts
        .get(&key)
        .filter(|account| !account.data.is_empty())
    else {
        return Ok(None);
    };
    decode(key, account, load).map(Some)
}

fn required<T>(
    accounts: &AccountMap,
    key: Pubkey,
    load: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<T, OnreError> {
    optional(accounts, key, load)?.ok_or(OnreError::NoAccountFound(key))
}

fn decode<T>(
    key: Pubkey,
    account: &Account,
    load: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<T, OnreError> {
    if account.owner != ONRE_PROGRAM_ID {
        return Err(OnreError::InvalidAccountOwner {
            account: key,
            expected: ONRE_PROGRAM_ID,
            actual: account.owner,
        });
    }
    load(&account.data).ok_or(OnreError::DeserializationFailed(key))
}

/// Everything read from chain besides the `OfferConfig` itself.
#[derive(Clone, Debug)]
struct Loaded {
    status: VenueStatus,
    managed_token: ManagedToken,
    pricer: Pricer,
    fee: FeeConfig,
    /// The curve of a sell
    prop_amm: Option<(DampeningState, u32)>,
    curve_target_bps: u16,
    token_in: TokenInfo,
    token_out: TokenInfo,
    /// Output tokens in the source vault, if the offer has one
    inventory: Option<u64>,
    excluded_supply: u64,
    /// The BUFFER that currently accrues, if it is initialized
    buffer: Option<Buffer>,
}

/// One direction of ONyc trading through the program's `take_offer`: a sell on a Prop AMM
/// offer or a buy on a NAV offer. OnRe provides the address of each OfferConfig.
#[derive(Clone, Debug)]
pub struct OnreVenue {
    key: Pubkey,
    offer: OfferConfig,
    /// From the FeeConfig, once that was read
    fee_vault: Option<Pubkey>,
    loaded: Option<Loaded>,
}

impl FromAccount for OnreVenue {
    fn from_account(pubkey: &Pubkey, account: &Account) -> Result<Self, OnreError> {
        let offer = decode(*pubkey, account, OfferConfig::load)?;
        if !offer.permissionless_instant {
            return Err(OnreError::PermissionlessNotAllowed);
        }
        Ok(Self {
            key: *pubkey,
            offer,
            fee_vault: None,
            loaded: None,
        })
    }
}

impl OnreVenue {
    /// Whether the last [`update_state`](Self::update_state) succeeded.
    pub fn initialized(&self) -> bool {
        self.loaded.is_some()
    }

    pub fn program_id(&self) -> Pubkey {
        ONRE_PROGRAM_ID
    }

    pub fn program_dependencies(&self) -> Vec<Pubkey> {
        vec![ONRE_PROGRAM_ID, TOKEN_PROGRAM, TOKEN_22_PROGRAM]
    }

    /// The OfferConfig.
    pub fn market_id(&self) -> Pubkey {
        self.key
    }

    pub fn protocol(&self) -> PoolProtocol {
        PoolProtocol::OnRe
    }

    pub fn label(&self) -> String {
        AMM_LABEL.to_string()
    }

    /// The input and the output mint. The venue does not trade the reverse direction.
    pub fn tradable_mints(&self) -> [Pubkey; 2] {
        [self.offer.token_in_mint, self.offer.token_out_mint]
    }

    /// Token details in [`tradable_mints`](Self::tradable_mints) order.
    pub fn token_info(&self) -> Result<[TokenInfo; 2], OnreError> {
        self.loaded().map(|l| [l.token_in, l.token_out])
    }

    pub fn status(&self) -> Result<VenueStatus, OnreError> {
        self.loaded().map(|l| l.status)
    }

    fn loaded(&self) -> Result<&Loaded, OnreError> {
        self.loaded.as_ref().ok_or(OnreError::NotInitialized)
    }

    fn canonical_pricer(&self) -> Pubkey {
        let mint = self.offer.managed_mint();
        pda(&[SEED_PRICER, mint.as_ref(), &[0], &[0; 8]])
    }

    /// Reserve, management and performance vaults of the legacy and the per-mint BUFFER.
    fn buffer_vaults(&self) -> [[Pubkey; 3]; 2] {
        let mint = self.offer.managed_mint();
        let mint = mint.as_ref();
        [
            [
                pda(&[SEED_RESERVE_VAULT_AUTHORITY]),
                pda(&[SEED_CONFIGURABLE_VAULT, SEED_MANAGEMENT_FEE_VAULT]),
                pda(&[SEED_CONFIGURABLE_VAULT, SEED_PERFORMANCE_FEE_VAULT]),
            ],
            [
                pda(&[SEED_BUFFER_RESERVE, mint]),
                pda(&[SEED_BUFFER_MANAGEMENT, mint]),
                pda(&[SEED_BUFFER_PERFORMANCE, mint]),
            ],
        ]
    }

    /// Owner and mint of the token accounts the offer trades through, besides the user's,
    /// the fee vault's and the BUFFER's.
    fn custody(&self) -> Vec<(Pubkey, Pubkey)> {
        let c = &self.offer;
        let intermediary = pda(&[SEED_PERMISSIONLESS_AUTHORITY]);
        let mut custody = vec![
            (intermediary, c.token_in_mint),
            (intermediary, c.token_out_mint),
        ];
        custody.extend(c.source_vault.map(|vault| (vault, c.token_out_mint)));
        custody.extend(
            [
                c.is_buy.then_some(c.proceeds_vault),
                c.destination_vault,
                c.haircut_vault,
            ]
            .into_iter()
            .flatten()
            .map(|vault| (vault, c.token_in_mint)),
        );
        custody
    }

    /// Accounts to watch. OnRe can replace an offer's components, and the fee vault is only
    /// known after the first `update_state`, so ask again after every one.
    pub fn get_required_pubkeys_for_update(&self) -> Vec<Pubkey> {
        let c = &self.offer;
        let managed = c.managed_mint();
        let mut keys = vec![
            self.key,
            pda(&[SEED_STATE]),
            pda(&[SEED_MANAGED_TOKEN, managed.as_ref()]),
            c.pricer,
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
        keys.extend(c.source_vault);
        keys.extend(self.fee_vault);
        let mut holders = self.custody();
        holders.extend(self.fee_vault.map(|vault| (vault, c.token_in_mint)));
        holders.extend(
            self.buffer_vaults()
                .as_flattened()
                .iter()
                .map(|v| (*v, managed)),
        );
        // For both token programs, since the mints may not be loaded yet.
        for (vault, mint) in holders {
            for program in [TOKEN_PROGRAM, TOKEN_22_PROGRAM] {
                keys.push(get_associated_token_address_with_program_id(
                    &vault, &mint, &program,
                ));
            }
        }
        keys
    }

    /// Refreshes the venue from one batch of accounts. If the OfferConfig in it references
    /// other components, everything is fetched again, so the data in use always comes from
    /// the last batch alone.
    ///
    /// On failure the venue returns `NotInitialized` until the next successful refresh. If
    /// the cache does not hold replaced components yet, that is `NoAccountFound`, and
    /// `get_required_pubkeys_for_update` then lists them.
    pub async fn update_state(&mut self, cache: &dyn AccountsCache) -> Result<(), OnreError> {
        self.loaded = None;
        for _ in 0..MAX_BATCHES {
            let keys = self.get_required_pubkeys_for_update();
            let batch = cache.get_accounts(&keys).await?;
            if batch.len() != keys.len() {
                break;
            }
            let accounts: AccountMap = keys
                .iter()
                .zip(batch)
                .filter_map(|(key, account)| Some((*key, account?)))
                .collect();
            self.offer = required(&accounts, self.key, OfferConfig::load)?;
            if let Some(fee) = optional(&accounts, self.offer.fee_config, FeeConfig::load)? {
                self.fee_vault = Some(fee.fee_vault);
            }
            if self.get_required_pubkeys_for_update() == keys {
                self.loaded = Some(self.load(&accounts)?);
                return Ok(());
            }
        }
        Err(OnreError::FailedToFetchMultipleAccounts)
    }

    fn load(&self, accounts: &AccountMap) -> Result<Loaded, OnreError> {
        let c = &self.offer;
        let managed = c.managed_mint();
        let state = required(accounts, pda(&[SEED_STATE]), State::load)?;
        // Other managed tokens take a different account list.
        if state.onyc_mint != managed {
            return Err(OnreError::InvalidMint(managed));
        }
        let managed_token = required(
            accounts,
            pda(&[SEED_MANAGED_TOKEN, managed.as_ref()]),
            ManagedToken::load,
        )?;
        let pricer = required(accounts, c.pricer, Pricer::load)?;
        let quoter = required(accounts, c.quoter, Quoter::load)?;
        let fee = required(accounts, c.fee_config, FeeConfig::load)?;
        // Always exists, so its absence means that the cache does not hold it yet.
        required(accounts, fee.fee_vault, |_| Some(()))?;
        let prop_amm = c
            .pressure_state
            .map(|key| required(accounts, key, load_prop_amm))
            .transpose()?;
        let excluded_supply = optional(
            accounts,
            pda(&[SEED_SUPPLY_EXCLUSIONS, managed.as_ref()]),
            load_excluded_supply,
        )?;
        let buffer = if state.per_mint_buffer {
            let key = pda(&[SEED_BUFFER, managed.as_ref()]);
            optional(accounts, key, Buffer::load_per_mint)?
        } else {
            optional(accounts, pda(&[SEED_BUFFER_STATE]), Buffer::load_legacy)?
        };

        // Without the Clock, or with an old one, a retired transfer fee only blocks the
        // mint for longer.
        let epoch = accounts
            .get(&SYSVAR_CLOCK)
            .and_then(|clock| clock.data.get(16..24)?.try_into().ok())
            .map_or(0, u64::from_le_bytes);
        let mint = |key| {
            let account = accounts.get(&key).ok_or(OnreError::NoAccountFound(key))?;
            TokenInfo::new(key, account, epoch)
        };
        let (token_in, token_out) = (mint(c.token_in_mint)?, mint(c.token_out_mint)?);

        let (mut inventory, mut frozen) = (c.source_vault.map(|_| 0), false);
        let mut custody = self.custody();
        if fee.basis_points > 0 || fee.minimum > 0 {
            custody.push((fee.fee_vault, c.token_in_mint));
        }
        if let Some(buffer) = &buffer {
            let vaults = self.buffer_vaults()[usize::from(state.per_mint_buffer)];
            for (vault, mints) in vaults.into_iter().zip(buffer.mints_to) {
                custody.extend(mints.then_some((vault, managed)));
            }
        }
        for (vault, mint) in custody {
            let is_output = mint == token_out.pubkey;
            let key = if is_output { token_out } else { token_in }.ata(&vault);
            // A missing account holds zero, as on chain.
            let Some(account) = accounts.get(&key).filter(|a| !a.data.is_empty()) else {
                continue;
            };
            let holding =
                StateWithExtensions::<spl_token_2022::state::Account>::unpack(&account.data)
                    .map_err(|_| OnreError::DeserializationFailed(key))?
                    .base;
            frozen |= holding.is_frozen();
            if is_output && Some(vault) == c.source_vault {
                inventory = Some(holding.amount);
            }
        }
        // Only `VaultConfig` vaults have targets; legacy vaults may serve as custody
        // without any. One of those, the redemption authority, is a bare signing PDA with
        // no account behind it.
        let curve_target_bps = match c.source_vault {
            Some(key) if key != pda(&[SEED_REDEMPTION_OFFER_VAULT_AUTHORITY]) => {
                let vault = accounts.get(&key).ok_or(OnreError::NoAccountFound(key))?;
                load_curve_target_bps(&vault.data).unwrap_or(0)
            }
            _ => 0,
        };

        let mint_authority = managed_token
            .mint_multisig
            .unwrap_or_else(|| pda(&[SEED_MINT_AUTHORITY]));
        let managed_info = if c.is_buy { token_out } else { token_in };
        let status = if state.is_killed {
            VenueStatus::KillSwitchActive
        } else if !c.enabled {
            VenueStatus::OfferDisabled
        } else if !managed_token.enabled {
            VenueStatus::ManagedTokenDisabled
        } else if !pricer.enabled {
            VenueStatus::PricerDisabled
        } else if !quoter.enabled {
            VenueStatus::QuoterDisabled
        } else if !fee.enabled {
            VenueStatus::FeeConfigDisabled
        } else if quoter.is_prop_amm == c.is_buy
            || c.pricer != self.canonical_pricer()
            // `onre-pricing` rounds the TVL target of such an asset unlike the program.
            || !c.is_buy && token_out.decimals > token_in.decimals
        {
            VenueStatus::UnsupportedRoute
        } else if managed_info.mint_authority != Some(mint_authority) {
            VenueStatus::ProgramNotMintAuthority
        } else if excluded_supply.is_none() {
            VenueStatus::SupplyExclusionsMissing
        } else if token_in.charges_fee || token_out.charges_fee {
            VenueStatus::TransferFeeUnsupported
        } else if token_in.has_transfer_hook || token_out.has_transfer_hook {
            VenueStatus::TransferHookUnsupported
        } else if token_in.paused || token_out.paused {
            VenueStatus::TokenPaused
        } else if frozen {
            VenueStatus::VaultFrozen
        } else {
            VenueStatus::Active
        };
        Ok(Loaded {
            status,
            managed_token,
            pricer,
            fee,
            prop_amm,
            curve_target_bps,
            token_in,
            token_out,
            inventory,
            excluded_supply: excluded_supply.unwrap_or(0),
            buffer,
        })
    }

    fn check(&self, request: &QuoteRequest) -> Result<(), OnreError> {
        if request.swap_type == SwapType::ExactOut {
            return Err(OnreError::ExactOutNotSupported);
        }
        for (requested, mint) in [
            (request.input_mint, self.offer.token_in_mint),
            (request.output_mint, self.offer.token_out_mint),
        ] {
            if requested != mint {
                return Err(OnreError::InvalidMint(requested));
            }
        }
        Ok(())
    }

    /// Quotes at the local clock. See [`quote_at`](Self::quote_at).
    pub fn quote(&self, request: QuoteRequest) -> Result<QuoteResult, OnreError> {
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| OnreError::TimeError)?
            .as_secs();
        self.quote_at(request, time)
    }

    /// The exact on-chain output if the swap executes at cluster time `time` against
    /// the loaded accounts.
    ///
    /// `not_enough_liquidity` means the offer cannot serve this amount: it is not
    /// [`Active`](VenueStatus::Active), or the amount exceeds the vault or mint caps.
    /// An amount too small to pay anything out quotes zero without the flag, and must
    /// not be sent.
    pub fn quote_at(&self, request: QuoteRequest, time: u64) -> Result<QuoteResult, OnreError> {
        self.check(&request)?;
        let loaded = self.loaded()?;
        let output = if request.amount == 0 {
            Some(0)
        } else if loaded.status != VenueStatus::Active {
            None
        } else {
            match self.amount_out(loaded, request.amount, time) {
                Ok(output) => output,
                Err(PricingError::InvalidAmount) => Some(0),
                Err(_) => None,
            }
        };
        Ok(QuoteResult {
            input_mint: request.input_mint,
            output_mint: request.output_mint,
            amount: request.amount,
            expected_output: output.unwrap_or(0),
            not_enough_liquidity: output.is_none(),
        })
    }

    /// `None` if the source vault or a mint cap does not allow the trade.
    fn amount_out(&self, l: &Loaded, amount: u64, time: u64) -> Result<Option<u64>, PricingError> {
        // The local clock may lag the cluster clock that wrote these timestamps, which
        // the program never sees in its future.
        let time = time
            .max(l.prop_amm.map_or(0, |(state, _)| state.epoch_start))
            .max(l.buffer.as_ref().map_or(0, |buffer| buffer.last_accrual));

        let vector = find_active_vector_at(&l.pricer.vectors, time)?;
        let price = calculate_step_price_at(
            vector.apr,
            vector.base_price,
            vector.base_time,
            vector.price_fix_duration,
            time,
        )?;
        let (fee_bps, min_fee) = (l.fee.basis_points, l.fee.minimum);
        let (decimals_in, decimals_out) = (l.token_in.decimals, l.token_out.decimals);
        let (out, supply) = match l.prop_amm {
            Some((dampening, u0_max)) if !self.offer.is_buy => {
                let params = LiquidityParams {
                    liquidity: l.inventory.unwrap_or(0),
                    liquidity_cap_target_bps: l.curve_target_bps,
                    circulating_supply: l.token_in.supply.saturating_sub(l.excluded_supply),
                    dampening,
                };
                let out = modular::calculate_prop_amm_sell(
                    amount,
                    price,
                    time,
                    fee_bps,
                    decimals_in,
                    decimals_out,
                    min_fee,
                    &params,
                    u0_max,
                )?;
                (out, l.token_in.supply)
            }
            _ => {
                let out = modular::calculate_nav_buy(
                    amount,
                    price,
                    fee_bps,
                    min_fee,
                    decimals_in,
                    decimals_out,
                )?;
                (out, l.token_out.supply)
            }
        };

        // The BUFFER mints first, even when the trade itself burns or pays from custody.
        let accrued = match &l.buffer {
            Some(buffer) => modular::gross_buffer_accrual(
                buffer.previous_supply,
                buffer.gross_apr,
                vector.apr,
                time - buffer.last_accrual,
            )?,
            None => 0,
        };
        let mint = |supply: u64, minted: u64| {
            let caps = &l.managed_token;
            let supply = supply.checked_add(minted)?;
            (minted == 0
                || (caps.max_mint_amount == 0 || minted <= caps.max_mint_amount)
                    && (caps.max_supply == 0 || supply <= caps.max_supply))
                .then_some(supply)
        };
        // An inventory vault that receives BUFFER fees also gains this trade's accrual on
        // chain. Not counted: it only refuses a buy of nearly the whole inventory.
        let fits = mint(supply, accrued).is_some_and(|supply| match l.inventory {
            Some(inventory) => out <= inventory,
            None => mint(supply, out).is_some(),
        });
        Ok(fits.then_some(out))
    }

    /// Builds `take_offer` for `user`, who signs and pays rent for token accounts that
    /// do not exist yet.
    ///
    /// * `minimum_amount_out` - enforced on chain; must be positive
    /// * `deadline` - last unix second at which the swap may execute, inclusive.
    ///   `u64::MAX` disables it
    pub fn generate_swap_instruction(
        &self,
        request: QuoteRequest,
        user: Pubkey,
        minimum_amount_out: u64,
        deadline: u64,
    ) -> Result<Instruction, OnreError> {
        self.check(&request)?;
        if minimum_amount_out == 0 {
            return Err(OnreError::InvalidMinimumOut);
        }
        let l = self.loaded()?;
        let c = &self.offer;
        let (token_in, token_out) = (l.token_in, l.token_out);
        let managed = if c.is_buy { token_out } else { token_in };
        let [legacy_buffer, buffer] = self
            .buffer_vaults()
            .map(|vaults| vaults.map(|vault| managed.ata(&vault)));

        let read = |key| AccountMeta::new_readonly(key, false);
        let write = |key| AccountMeta::new(key, false);
        // Anchor reads the program ID as an omitted optional account.
        let read_opt = |key: Option<Pubkey>| read(key.unwrap_or(ONRE_PROGRAM_ID));
        let write_opt = |key: Option<Pubkey>| key.map_or_else(|| read(ONRE_PROGRAM_ID), write);

        let singleton_stats = pda(&[SEED_MARKET_STATS]);
        let permissionless = pda(&[SEED_PERMISSIONLESS_AUTHORITY]);
        let mint = managed.pubkey.as_ref();

        let accounts = vec![
            read(self.key),
            read(pda(&[SEED_MANAGED_TOKEN, mint])),
            read(c.pricer),
            read(c.quoter),
            read(c.fee_config),
            read(c.proceeds_vault),
            read(l.fee.fee_vault),
            write(token_in.pubkey),
            write(token_out.pubkey),
            write(token_in.ata(&user)),
            write(token_out.ata(&user)),
            // Sells have no proceeds: the managed input is burned or kept in custody.
            write_opt(c.is_buy.then(|| token_in.ata(&c.proceeds_vault))),
            write(token_in.ata(&l.fee.fee_vault)),
            read(pda(&[SEED_MINT_AUTHORITY])),
            read(pda(&[SEED_STATE])),
            // BUFFER and reporting accounts. Both the per-mint and the legacy set are
            // always passed, so OnRe's one-way BUFFER switch needs no router change.
            write(pda(&[SEED_BUFFER, mint])),
            read(self.canonical_pricer()),
            write(l.managed_token.market_stats.unwrap_or(singleton_stats)),
            write(singleton_stats),
            read(pda(&[SEED_SUPPLY_EXCLUSIONS, mint])),
            write(buffer[0]),
            write(buffer[1]),
            write(buffer[2]),
            read_opt(l.managed_token.mint_multisig),
            write(pda(&[SEED_BUFFER_STATE])),
            write(legacy_buffer[0]),
            write(legacy_buffer[1]),
            write(legacy_buffer[2]),
            read(SYSVAR_INSTRUCTIONS),
            AccountMeta::new(user, true),
            read(token_in.token_program),
            read(token_out.token_program),
            read(ASSOCIATED_TOKEN_PROGRAM),
            read(SYSTEM_PROGRAM),
            // Custody. A role the offer does not configure must be omitted.
            write_opt(c.pressure_state),
            read_opt(c.source_vault),
            write_opt(c.source_vault.map(|vault| token_out.ata(&vault))),
            read_opt(c.destination_vault),
            write_opt(c.destination_vault.map(|vault| token_in.ata(&vault))),
            read_opt(c.haircut_vault),
            write_opt(c.haircut_vault.map(|vault| token_in.ata(&vault))),
            read(permissionless),
            write(token_in.ata(&permissionless)),
            write(token_out.ata(&permissionless)),
        ];

        let mut data = TAKE_OFFER_DISCRIMINATOR.to_vec();
        for value in [request.amount, minimum_amount_out, deadline] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        // approval_message: None. Permissionless offers reject an approval.
        data.push(0);

        Ok(Instruction {
            program_id: ONRE_PROGRAM_ID,
            accounts,
            data,
        })
    }
}
