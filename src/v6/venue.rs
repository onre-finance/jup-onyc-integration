//! The routable V6 pair: a buy offer, a sell offer, or both.
use super::offer::{AccountMap, ModularOffer, ModularStatus};
use crate::constants::{AMM_LABEL, ONRE_PROGRAM_ID, TOKEN_22_PROGRAM, TOKEN_PROGRAM};
use crate::errors::OnreError;
use crate::token_info::TokenInfo;
use crate::trading_venue::{
    AccountsCache, FromAccount, PoolProtocol, QuoteRequest, QuoteResult, SwapType,
};
use solana_account::Account;
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;

/// ONyc trading through program V6 `take_offer`.
///
/// Create it from one OfferConfig and [`add_offer`](Self::add_offer) the reverse one.
/// OnRe chooses the instance IDs, so the two addresses are configuration. Runs next to
/// [`OnreVenue`](crate::OnreVenue): the two systems have separate pressure, and separate
/// liquidity unless OnRe selects a legacy vault as custody.
#[derive(Clone, Debug)]
pub struct OnreV6Venue {
    offers: Vec<ModularOffer>,
}

/// Batches one refresh may fetch while the OfferConfigs keep changing.
const MAX_BATCHES: usize = 3;

impl FromAccount for OnreV6Venue {
    /// Accepts only instant permissionless offers.
    fn from_account(pubkey: &Pubkey, account: &Account) -> Result<Self, OnreError> {
        Ok(Self {
            offers: vec![ModularOffer::from_account(*pubkey, account)?],
        })
    }
}

impl OnreV6Venue {
    /// Adds the opposite direction of the same pair. Call `update_state` afterwards.
    pub fn add_offer(&mut self, pubkey: &Pubkey, account: &Account) -> Result<(), OnreError> {
        let offer = ModularOffer::from_account(*pubkey, account)?;
        let (first, new) = (self.offers[0].config(), offer.config());
        if self.offers.len() > 1
            || (first.token_in_mint, first.token_out_mint)
                != (new.token_out_mint, new.token_in_mint)
        {
            return Err(OnreError::InvalidMint(new.token_in_mint));
        }
        self.offers.push(offer);
        Ok(())
    }

    pub fn offers(&self) -> &[ModularOffer] {
        &self.offers
    }

    /// Whether every offer has been loaded by [`update_state`](Self::update_state).
    pub fn initialized(&self) -> bool {
        self.offers.iter().all(ModularOffer::initialized)
    }

    pub fn program_id(&self) -> Pubkey {
        ONRE_PROGRAM_ID
    }

    pub fn program_dependencies(&self) -> Vec<Pubkey> {
        vec![ONRE_PROGRAM_ID, TOKEN_PROGRAM, TOKEN_22_PROGRAM]
    }

    /// The OfferConfig the venue was created from.
    pub fn market_id(&self) -> Pubkey {
        self.offers[0].key()
    }

    pub fn protocol(&self) -> PoolProtocol {
        PoolProtocol::OnRe
    }

    pub fn label(&self) -> String {
        AMM_LABEL.to_string()
    }

    /// The input and output mint of the first offer.
    pub fn tradable_mints(&self) -> [Pubkey; 2] {
        let config = self.offers[0].config();
        [config.token_in_mint, config.token_out_mint]
    }

    /// Token details in [`tradable_mints`](Self::tradable_mints) order.
    pub fn token_info(&self) -> Result<[TokenInfo; 2], OnreError> {
        self.offers[0]
            .tokens()
            .map(|(token_in, token_out)| [token_in, token_out])
            .ok_or(OnreError::NotInitialized)
    }

    fn offer(&self, input_mint: &Pubkey, output_mint: &Pubkey) -> Result<&ModularOffer, OnreError> {
        let mints = self.tradable_mints();
        self.offers
            .iter()
            .find(|offer| {
                let config = offer.config();
                (config.token_in_mint, config.token_out_mint) == (*input_mint, *output_mint)
            })
            .ok_or_else(|| {
                // For a direction without an offer, both mints are known: blame the input.
                OnreError::InvalidMint(
                    if mints.contains(input_mint) && !mints.contains(output_mint) {
                        *output_mint
                    } else {
                        *input_mint
                    },
                )
            })
    }

    /// Status of the direction `input_mint` to `output_mint`; the two can differ.
    pub fn status(
        &self,
        input_mint: &Pubkey,
        output_mint: &Pubkey,
    ) -> Result<ModularStatus, OnreError> {
        self.offer(input_mint, output_mint)?.status()
    }

    /// Accounts to watch. OnRe can replace an offer's components, so ask again after
    /// every `update_state`.
    pub fn get_required_pubkeys_for_update(&self) -> Vec<Pubkey> {
        let mut keys: Vec<Pubkey> = self
            .offers
            .iter()
            .flat_map(ModularOffer::required_pubkeys)
            .collect();
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    /// Refreshes every offer from one batch of accounts. If an OfferConfig in it now
    /// references other components, everything is fetched again: the data in use always
    /// comes from the last batch alone, OfferConfigs included.
    ///
    /// Every offer is unloaded first, so none quotes from data older than this call. On
    /// failure this returns the first error; offers whose accounts were all present are
    /// loaded and usable, the others return `NotInitialized` until the next refresh.
    ///
    /// If the cache does not hold replaced components yet, that is `NoAccountFound`, and
    /// `get_required_pubkeys_for_update` then lists them.
    pub async fn update_state(&mut self, cache: &dyn AccountsCache) -> Result<(), OnreError> {
        for offer in &mut self.offers {
            offer.invalidate();
        }
        let mut batches = 0;
        let (accounts, refreshed) = loop {
            let accounts = self.fetch(cache).await?;
            batches += 1;
            let refreshed: Vec<Result<bool, OnreError>> = self
                .offers
                .iter_mut()
                .map(|offer| offer.refresh_config(&accounts))
                .collect();
            let changed = refreshed.iter().any(|changed| matches!(changed, Ok(true)));
            if !changed || batches == MAX_BATCHES {
                break (accounts, refreshed);
            }
        };
        let mut result = Ok(());
        for (offer, refreshed) in self.offers.iter_mut().zip(refreshed) {
            result = result.and(match refreshed {
                Ok(false) => offer.load_data(&accounts),
                // Still changing: this batch was not requested for its new components.
                Ok(true) => Err(OnreError::FailedToFetchMultipleAccounts),
                Err(error) => Err(error),
            });
        }
        result
    }

    async fn fetch(&self, cache: &dyn AccountsCache) -> Result<AccountMap, OnreError> {
        let keys = self.get_required_pubkeys_for_update();
        let accounts = cache.get_accounts(&keys).await?;
        if accounts.len() != keys.len() {
            return Err(OnreError::FailedToFetchMultipleAccounts);
        }
        Ok(keys
            .into_iter()
            .zip(accounts)
            .filter_map(|(key, account)| Some((key, account?)))
            .collect())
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
    /// `not_enough_liquidity` means the direction cannot serve this amount: it is not
    /// [`Active`](ModularStatus::Active), or the amount exceeds the vault or mint caps.
    /// An amount too small to pay anything out quotes zero without the flag, and must
    /// not be sent.
    pub fn quote_at(&self, request: QuoteRequest, time: u64) -> Result<QuoteResult, OnreError> {
        if request.swap_type == SwapType::ExactOut {
            return Err(OnreError::ExactOutNotSupported);
        }
        let offer = self.offer(&request.input_mint, &request.output_mint)?;
        if request.amount == 0 {
            return Ok(request.to_zero_result(false));
        }
        Ok(match offer.quote(request.amount, time)? {
            Some(expected_output) => QuoteResult {
                expected_output,
                ..request.to_zero_result(false)
            },
            None => request.to_zero_result(true),
        })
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
        if request.swap_type == SwapType::ExactOut {
            return Err(OnreError::ExactOutNotSupported);
        }
        if minimum_amount_out == 0 {
            return Err(OnreError::InvalidMinimumOut);
        }
        self.offer(&request.input_mint, &request.output_mint)?
            .instruction(user, request.amount, minimum_amount_out, deadline)
    }
}
