//! Quote-vs-chain parity for the ONyc/USDG venue against the mainnet program, run in LiteSVM.
//! Fixtures: `tests/fixtures/accounts/<offer>` and `tests/fixtures/onre.so`.
//! Refresh: `REFRESH=1 RPC=https://api.mainnet-beta.solana.com cargo test -p onre-jupiter --test parity`

use jupiter_amm_test_kit::{PoolTest, assert_pool_parity};
use onre_jupiter::{ONYC_MINT, ONYC_USDG_OFFER, OnreJupiterAmm, USDG_MINT, encode_swap_data};
use solana_pubkey::Pubkey;

const USDG: u64 = 1_000_000; // 6 decimals
const ONYC: u64 = 1_000_000_000; // 9 decimals

fn check(input: Pubkey, output: Pubkey, amount: u64) {
    let test = PoolTest::new(ONYC_USDG_OFFER).add_swap(input, output, amount);
    assert_pool_parity::<OnreJupiterAmm>(&test, encode_swap_data);
}

fn buy(usdg: u64) {
    check(USDG_MINT, ONYC_MINT, usdg * USDG);
}

fn sell(onyc: u64) {
    check(ONYC_MINT, USDG_MINT, onyc * ONYC);
}

#[test]
fn buy_small() {
    buy(10);
}
#[test]
fn buy_medium() {
    buy(10_000);
}
#[test]
fn buy_large() {
    buy(1_000_000);
}
#[test]
fn sell_small() {
    sell(10);
}
#[test]
fn sell_medium() {
    sell(100_000);
}
#[test]
fn sell_large() {
    sell(5_000_000);
}
/// Past the output peak of the hard-wall curve (output falls as size grows).
#[test]
fn sell_beyond_wall_peak() {
    sell(10_000_000);
}
#[test]
fn sell_deep_in_wall() {
    sell(12_000_000);
}
/// Output has collapsed to 0 near the redemption-vault liquidity limit (19.5M+ ONyc is a quote error).
#[test]
fn sell_near_liquidity_limit() {
    sell(19_000_000);
}
