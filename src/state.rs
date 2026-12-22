//! The program's global State account.
use crate::constants::STATE_ACCOUNT_DISCRIMINATOR;
use crate::util::read_pubkey;
use solana_pubkey::Pubkey;

#[derive(Copy, Clone, Debug)]
pub struct State {
    is_killed: bool,
    pub onyc_mint: Pubkey,
    /// Whether ONyc accrues its per-mint BUFFER instead of the legacy singleton. Set
    /// once by OnRe's one-way switch.
    pub onyc_per_mint_buffer_active: bool,
}

impl State {
    pub fn load(data: &[u8]) -> Option<Self> {
        let d = data
            .strip_prefix(&STATE_ACCOUNT_DISCRIMINATOR)
            .filter(|d| d.len() >= 938)?;
        Some(State {
            is_killed: d[64] != 0,
            onyc_mint: read_pubkey(d, 65),
            onyc_per_mint_buffer_active: d[882] != 0,
        })
    }

    pub fn is_killed(&self) -> bool {
        self.is_killed
    }
}
