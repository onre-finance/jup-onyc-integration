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

    #[error("Exact Out swap type is not supported")]
    ExactOutNotSupported,

    #[error("Failed to get system time")]
    TimeError,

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

    #[error("A positive input quote must have a non-zero minimum output")]
    InvalidMinimumOut,
}

/// Why `take_offer` rejected a router swap.
///
/// Integrators should not retry the same transaction for any of these: each needs
/// refreshed accounts, a new quote, or a change on OnRe's side.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExpectedFailure {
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
    /// rebuild the instruction.
    StaleAccounts,
}

/// Maps a `take_offer` custom error code. Returns `None` for codes that
/// should be treated as generic failures.
pub fn classify_program_error(code: u32) -> Option<ExpectedFailure> {
    Some(match code {
        6024 => ExpectedFailure::KillSwitchActivated,
        6138 => ExpectedFailure::ConfigurationDisabled,
        6025 | 6043 | 6144 | 6170 => ExpectedFailure::PermissionlessNotAllowed,
        6090 => ExpectedFailure::ProgramNotMintAuthority,
        6041 => ExpectedFailure::NoActiveVector,
        6161 => ExpectedFailure::SupplyExclusionsRequired,
        6003 => ExpectedFailure::TransferFeeNotSupported,
        6126 => ExpectedFailure::MinimumOutNotMet,
        6007 => ExpectedFailure::Expired,
        6095 => ExpectedFailure::InsufficientLiquidity,
        6111 => ExpectedFailure::AmountNotTradable,
        6001 | 6002 => ExpectedFailure::MintLimitExceeded,
        // InvalidFee (replaced FeeConfig), InvalidMarketStatsPda, InvalidConfigurableVault
        // and its token account, IncompatiblePricer, IncompatibleQuoter,
        // LiquidityVaultRequired, MintMultisigRequired, InvalidMintMultisig,
        // LegacyBufferAccountsRequired, HaircutVaultRequired, UnexpectedHaircutVault
        6018 | 6026 | 6118 | 6123 | 6140 | 6141 | 6143 | 6147 | 6149 | 6154 | 6155 | 6156 => {
            ExpectedFailure::StaleAccounts
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_program_error_codes() {
        for (code, expected) in [
            (6024, ExpectedFailure::KillSwitchActivated),
            (6138, ExpectedFailure::ConfigurationDisabled),
            (6126, ExpectedFailure::MinimumOutNotMet),
            (6095, ExpectedFailure::InsufficientLiquidity),
            (6141, ExpectedFailure::StaleAccounts),
        ] {
            assert_eq!(classify_program_error(code), Some(expected));
        }
        assert_eq!(classify_program_error(1), None);
    }
}
