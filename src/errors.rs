use solana_pubkey::Pubkey;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum OnreError {
    #[error("Permissionless not allowed for this offer")]
    PermissionlessNotAllowed,

    #[error("No account found for pubkey: {0}")]
    NoAccountFound(Pubkey),

    #[error("Failed to fetch multiple accounts")]
    FailedToFetchMultipleAccounts,

    #[error("Failed to deserialize account data: {0}")]
    DeserializationFailed(Pubkey),

    #[error("Invalid mint: {0}")]
    InvalidMint(Pubkey),

    #[error("State account data is missing")]
    StateMissing,

    #[error("No active pricing vector")]
    NoActiveVector,

    #[error("Math overflow")]
    MathOverflow,

    #[error("Zero price not allowed")]
    ZeroPriceNotAllowed,

    #[error("Zero price fix duration not allowed")]
    ZeroPriceFixDurationNotAllowed,

    #[error("Decimals exceed max {max}, was {was}")]
    DecimalsExceedMax { max: u8, was: u8 },

    #[error(transparent)]
    CalculationError(onre_pricing::PricingError),

    #[error("Exact Out swap type is not supported")]
    ExactOutNotSupported,

    #[error("Token info does not extend to index {0}")]
    TokenInfoIndexError(usize),

    #[error("Failed to get system time")]
    TimeError,

    #[error("Kill switch is activated")]
    KillSwitchActivated,

    #[error("Venue not initialized - call update_state first")]
    NotInitialized,

    #[error("Unsupported token program: {0}")]
    UnsupportedTokenProgram(Pubkey),

    #[error("Invalid account owner for {account}: expected {expected}, got {actual}")]
    InvalidAccountOwner {
        account: Pubkey,
        expected: Pubkey,
        actual: Pubkey,
    },

    #[error("Invalid PDA: expected {expected}, got {actual}")]
    InvalidPda { expected: Pubkey, actual: Pubkey },

    #[error("Invalid quote return-data program: expected {expected}, got {actual}")]
    InvalidQuoteProgram { expected: Pubkey, actual: Pubkey },

    #[error("Invalid quote return-data length: expected {expected}, got {actual}")]
    InvalidQuoteLength { expected: usize, actual: usize },

    #[error("Quote does not match the requested offer, mints, or input amount")]
    QuoteMismatch,

    #[error("A positive input quote must have a non-zero minimum output")]
    InvalidMinimumOut,
}

/// Expected on-chain failure states of the v5 program.
///
/// These are deliberate protocol controls, not transient errors: integrators
/// should surface them as explicit venue/offer states and stop routing,
/// rather than retrying.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ExpectedFailure {
    /// Error 6024: global kill switch is on
    KillSwitchActivated,
    /// Error 6025: offer does not allow permissionless takes
    PermissionlessNotAllowed,
    /// Error 6112: the offer is disabled (`require_enabled`)
    OfferDisabled,
    /// Error 6113: the redemption offer is disabled
    RedemptionOfferDisabled,
}

/// Maps a v5 program custom error code to an expected, integrator-visible
/// state. Returns `None` for codes that should be treated as generic failures.
pub fn classify_program_error(code: u32) -> Option<ExpectedFailure> {
    match code {
        6024 => Some(ExpectedFailure::KillSwitchActivated),
        6025 => Some(ExpectedFailure::PermissionlessNotAllowed),
        6112 => Some(ExpectedFailure::OfferDisabled),
        6113 => Some(ExpectedFailure::RedemptionOfferDisabled),
        _ => None,
    }
}

/// Why the program V6 `take_offer` rejected a router swap.
///
/// Integrators should not retry the same transaction for any of these: each needs
/// refreshed accounts, a new quote, or a change on OnRe's side.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModularFailure {
    /// 6024: global kill switch is on. Stop routing.
    KillSwitchActivated,
    /// 6138: the offer, managed token, Pricer, Quoter or FeeConfig is disabled. Stop
    /// routing until a refresh reports the offer active again.
    ConfigurationDisabled,
    /// 6025, 6043, 6144, 6170: the offer no longer serves permissionless instant swaps.
    PermissionlessNotAllowed,
    /// 6090: the program cannot mint the managed token.
    ProgramNotMintAuthority,
    /// 6041: no pricing vector is active.
    NoActiveVector,
    /// 6161: OnRe has not set ONyc's supply exclusions.
    SupplyExclusionsRequired,
    /// 6003: a mint charges a Token-2022 transfer fee.
    TransferFeeNotSupported,
    /// 6126: the output fell below `minimum_amount_out`. Requote.
    MinimumOutNotMet,
    /// 6007: the transaction landed after `deadline`. Requote.
    Expired,
    /// 6095: the trade exceeds the liquidity vault's balance.
    InsufficientLiquidity,
    /// 6111: the trade is too small to pay out, or its haircut reached 100%.
    AmountNotTradable,
    /// 6001, 6002: the managed token's supply or per-mint cap.
    MintLimitExceeded,
    /// The accounts no longer match the on-chain configuration. Refresh the venue and
    /// rebuild the instruction. Check its status as well: a disabled canonical Pricer
    /// also reports this (6140), and a rebuilt instruction then fails the same way.
    StaleAccounts,
}

/// Maps a program V6 `take_offer` custom error code. Returns `None` for codes that
/// should be treated as generic failures.
///
/// Separate from [`classify_program_error`], which keeps its v5 meaning.
pub fn classify_modular_program_error(code: u32) -> Option<ModularFailure> {
    Some(match code {
        6024 => ModularFailure::KillSwitchActivated,
        6138 => ModularFailure::ConfigurationDisabled,
        6025 | 6043 | 6144 | 6170 => ModularFailure::PermissionlessNotAllowed,
        6090 => ModularFailure::ProgramNotMintAuthority,
        6041 => ModularFailure::NoActiveVector,
        6161 => ModularFailure::SupplyExclusionsRequired,
        6003 => ModularFailure::TransferFeeNotSupported,
        6126 => ModularFailure::MinimumOutNotMet,
        6007 => ModularFailure::Expired,
        6095 => ModularFailure::InsufficientLiquidity,
        6111 => ModularFailure::AmountNotTradable,
        6001 | 6002 => ModularFailure::MintLimitExceeded,
        // InvalidFee (replaced FeeConfig), InvalidMarketStatsPda, InvalidConfigurableVault
        // and its token account, IncompatiblePricer, IncompatibleQuoter,
        // LiquidityVaultRequired, MintMultisigRequired, InvalidMintMultisig,
        // LegacyBufferAccountsRequired, HaircutVaultRequired, UnexpectedHaircutVault
        6018 | 6026 | 6118 | 6123 | 6140 | 6141 | 6143 | 6147 | 6149 | 6154 | 6155 | 6156 => {
            ModularFailure::StaleAccounts
        }
        _ => return None,
    })
}

impl From<onre_pricing::PricingError> for OnreError {
    fn from(e: onre_pricing::PricingError) -> Self {
        match e {
            onre_pricing::PricingError::MathOverflow => OnreError::MathOverflow,
            onre_pricing::PricingError::NoActiveVector => OnreError::NoActiveVector,
            onre_pricing::PricingError::ZeroPriceNotAllowed => OnreError::ZeroPriceNotAllowed,
            onre_pricing::PricingError::ZeroPriceFixDurationNotAllowed => {
                OnreError::ZeroPriceFixDurationNotAllowed
            }
            onre_pricing::PricingError::DecimalsExceedMax { max, was } => {
                OnreError::DecimalsExceedMax { max, was }
            }
            // Any other current or future non_exhaustive variant surfaces.
            _ => OnreError::CalculationError(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classifies_v5_emergency_error_codes() {
        assert_eq!(
            classify_program_error(6024),
            Some(ExpectedFailure::KillSwitchActivated)
        );
        assert_eq!(
            classify_program_error(6112),
            Some(ExpectedFailure::OfferDisabled)
        );
        assert_eq!(
            classify_program_error(6113),
            Some(ExpectedFailure::RedemptionOfferDisabled)
        );
        assert_eq!(
            classify_program_error(6025),
            Some(ExpectedFailure::PermissionlessNotAllowed)
        );
        assert_eq!(classify_program_error(1), None);
    }

    #[test]
    fn test_classifies_v6_error_codes_without_changing_v5() {
        for (code, expected) in [
            (6024, ModularFailure::KillSwitchActivated),
            (6138, ModularFailure::ConfigurationDisabled),
            (6126, ModularFailure::MinimumOutNotMet),
            (6095, ModularFailure::InsufficientLiquidity),
            (6141, ModularFailure::StaleAccounts),
        ] {
            assert_eq!(classify_modular_program_error(code), Some(expected));
        }
        assert_eq!(classify_modular_program_error(1), None);
        assert_eq!(classify_program_error(6138), None);
    }

    #[test]
    fn test_unmapped_pricing_error_surfaces_faithfully() {
        // Previously-unmapped variants must no longer collapse to MathOverflow.
        let err: OnreError = onre_pricing::PricingError::InsufficientLiquidity.into();
        assert!(matches!(err, OnreError::CalculationError(_)));
        assert_eq!(
            err.to_string(),
            "token out amount exceeds available liquidity"
        );
    }
}
