use crate::errors::OnreError;
use async_trait::async_trait;
use solana_account::Account;
use solana_pubkey::Pubkey;

/// Swap direction for quote requests
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum SwapType {
    ExactIn,
    ExactOut,
}

/// Quote request parameters
#[derive(Debug, Clone)]
pub struct QuoteRequest {
    pub input_mint: Pubkey,
    pub output_mint: Pubkey,
    pub amount: u64,
    pub swap_type: SwapType,
}

impl QuoteRequest {
    pub(crate) fn to_zero_result(&self, not_enough_liquidity: bool) -> QuoteResult {
        QuoteResult {
            input_mint: self.input_mint,
            output_mint: self.output_mint,
            amount: self.amount,
            expected_output: 0,
            not_enough_liquidity,
        }
    }
}

/// Quote result returned by the venue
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
