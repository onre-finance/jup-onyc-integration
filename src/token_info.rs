use solana_account::Account;
use solana_pubkey::Pubkey;
use spl_associated_token_account::get_associated_token_address_with_program_id;
use spl_token_2022::{
    extension::{
        pausable::PausableConfig, transfer_fee::TransferFeeConfig, transfer_hook::TransferHook,
        BaseStateWithExtensions, StateWithExtensions,
    },
    state::Mint,
};

use crate::constants::{TOKEN_22_PROGRAM, TOKEN_PROGRAM};
use crate::errors::OnreError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TokenInfo {
    pub pubkey: Pubkey,
    pub decimals: u8,
    pub token_program: Pubkey,
    pub supply: u64,
    pub mint_authority: Option<Pubkey>,
    /// Token-2022 charges a transfer fee now or from a scheduled epoch
    pub charges_fee: bool,
    /// Token-2022 calls a hook program on transfers, whose accounts OnRe does not pass
    pub has_transfer_hook: bool,
    /// Token-2022 transfers, mints and burns are paused
    pub paused: bool,
}

impl TokenInfo {
    pub fn new(pubkey: Pubkey, account: &Account, epoch: u64) -> Result<Self, OnreError> {
        if account.owner != TOKEN_PROGRAM && account.owner != TOKEN_22_PROGRAM {
            return Err(OnreError::UnsupportedTokenProgram(account.owner));
        }
        let mint = StateWithExtensions::<Mint>::unpack(&account.data)
            .map_err(|_| OnreError::DeserializationFailed(pubkey))?;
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
            pubkey,
            decimals: mint.base.decimals,
            token_program: account.owner,
            supply: mint.base.supply,
            mint_authority: mint.base.mint_authority.into(),
            charges_fee,
            // The extension alone, without a program, has no effect.
            has_transfer_hook: mint
                .get_extension::<TransferHook>()
                .is_ok_and(|hook| Option::<Pubkey>::from(hook.program_id).is_some()),
            paused: mint
                .get_extension::<PausableConfig>()
                .is_ok_and(|config| config.paused.into()),
        })
    }

    /// The wallet's associated token account.
    pub fn ata(&self, wallet: &Pubkey) -> Pubkey {
        get_associated_token_address_with_program_id(wallet, &self.pubkey, &self.token_program)
    }
}
