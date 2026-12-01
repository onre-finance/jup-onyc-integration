//! Quote-vs-chain parity for the ONyc/USDG venue against the mainnet program, run in LiteSVM.
//! Fixtures: `tests/fixtures/accounts/<offer>` and `tests/fixtures/onre.so`.
//! Refresh: `REFRESH=1 RPC=https://api.mainnet-beta.solana.com cargo test -p onre-jupiter --test parity`

use jupiter_amm_interface::{
    Amm, AmmContext, AmmError, ClockRef, KeyedAccount, QuoteParams, Swap, SwapMode, SwapParams,
};
use jupiter_amm_test_kit::{PoolSnapshot, PoolTest, assert_pool_parity};
use onre_jupiter::{ONYC_MINT, ONYC_USDG_OFFER, OnreJupiterAmm, USDG_MINT, encode_swap_data};
use solana_account::Account;
use solana_pubkey::Pubkey;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

const USDG: u64 = 1_000_000; // 6 decimals
const ONYC: u64 = 1_000_000_000; // 9 decimals

fn check(input: Pubkey, output: Pubkey, amount: u64) {
    let test = PoolTest::new(ONYC_USDG_OFFER).add_swap(input, output, amount);
    assert_pool_parity::<OnreJupiterAmm>(&test, |s, a| encode_swap_data(s, a, 0).unwrap());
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
/// Output has collapsed to 0 near the redemption-vault liquidity limit. The test kit needs an
/// `Ok` quote to check parity, so a zero output is asserted as a quote error instead.
#[test]
fn sell_near_liquidity_limit_is_a_quote_error() {
    let (amm, _) = load(&fixtures());
    assert!(quote(&amm, ONYC_MINT, USDG_MINT, 19_000_000 * ONYC).is_err());
}

// ---- state-dependent behaviour: patch accounts in memory / in a fixtures copy ----

const MAIN_OFFER: Pubkey = onre_jupiter::MAIN_OFFER;

fn fixtures() -> PathBuf {
    PoolTest::new(ONYC_USDG_OFFER).fixtures_dir
}

fn load(dir: &Path) -> (OnreJupiterAmm, HashMap<Pubkey, Box<Account>>) {
    load_with(dir, |_| {})
}

/// Builds and updates the AMM from the fixtures; `patch` edits the accounts before `update`.
fn load_with(
    dir: &Path,
    patch: impl FnOnce(&mut HashMap<Pubkey, Box<Account>>),
) -> (OnreJupiterAmm, HashMap<Pubkey, Box<Account>>) {
    let snap = PoolSnapshot::load_dir(dir).unwrap();
    let ctx = AmmContext {
        clock_ref: ClockRef::from(snap.clock().unwrap()),
    };
    let pool = KeyedAccount {
        key: ONYC_USDG_OFFER,
        account: snap.get(&ONYC_USDG_OFFER).unwrap().clone(),
        params: None,
    };
    let mut amm = OnreJupiterAmm::from_keyed_account(&pool, &ctx).unwrap();
    let mut accounts: HashMap<_, _> = amm
        .get_accounts_to_update()
        .into_iter()
        // the Token-2022 vault ATA does not exist for the Token program USDG
        .filter_map(|k| Some((k, Box::new(snap.get(&k)?.clone()))))
        .collect();
    patch(&mut accounts);
    amm.update(&accounts).unwrap();
    (amm, accounts)
}

fn quote(amm: &OnreJupiterAmm, i: Pubkey, o: Pubkey, amount: u64) -> Result<u64, AmmError> {
    amm.quote(&QuoteParams {
        amount,
        input_mint: i,
        output_mint: o,
        swap_mode: SwapMode::ExactIn,
        flow_type: Default::default(),
    })
    .map(|q| q.out_amount)
}

fn halve_main_offer_price(data: &mut [u8]) {
    for i in 0..10 {
        // discriminator(8) + mints(64), then 40-byte vectors with base_price at +16
        let o = 8 + 64 + i * 40 + 16;
        let p = u64::from_le_bytes(data[o..o + 8].try_into().unwrap());
        data[o..o + 8].copy_from_slice(&(p / 2).to_le_bytes());
    }
}

/// Copy of the fixtures with the main offer (`state.main_offer`) priced at half the pool offer.
fn fixtures_with_halved_main_offer() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("onre-jupiter-main-offer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for e in std::fs::read_dir(fixtures()).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), dir.join(e.file_name())).unwrap();
    }
    let f = dir.join(format!("{MAIN_OFFER}.bin"));
    let mut bytes = std::fs::read(&f).unwrap();
    // bincode Account: lamports(8) + data len(8) + data, so the offer payload starts at 16.
    halve_main_offer_price(&mut bytes[16..]);
    std::fs::write(&f, bytes).unwrap();
    dir
}

/// The TVL that sizes the hard wall comes from `state.main_offer`, not the pool offer.
#[test]
fn sell_uses_main_offer_price_for_tvl() {
    let dir = fixtures_with_halved_main_offer();
    let amount = 5_000_000 * ONYC;
    let base = quote(&load(&fixtures()).0, ONYC_MINT, USDG_MINT, amount).unwrap();
    let halved = quote(&load(&dir).0, ONYC_MINT, USDG_MINT, amount).unwrap();
    assert_ne!(base, halved, "the main offer price must move the quote");

    let mut test = PoolTest::new(ONYC_USDG_OFFER).add_swap(ONYC_MINT, USDG_MINT, amount);
    test.fixtures_dir = dir.clone();
    assert_pool_parity::<OnreJupiterAmm>(&test, |s, a| encode_swap_data(s, a, 0).unwrap());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn buy_rejected_when_permissionless_turned_off() {
    let (mut amm, mut accounts) = load(&fixtures());
    assert!(amm.is_active());
    // allow_permissionless: payload offset 468
    accounts.get_mut(&ONYC_USDG_OFFER).unwrap().data[8 + 468] = 0;
    amm.update(&accounts).unwrap();
    assert!(!amm.is_active());
    assert!(quote(&amm, USDG_MINT, ONYC_MINT, 10 * USDG).is_err());
    assert!(quote(&amm, ONYC_MINT, USDG_MINT, 10 * ONYC).is_err());
}

#[test]
fn buy_rejected_above_max_mint_amount() {
    let amount = 1_000 * USDG;
    let out = quote(&load(&fixtures()).0, USDG_MINT, ONYC_MINT, amount).unwrap();
    // State.max_mint_amount: payload offset 842
    // `get_accounts_to_update()[1]` is the state PDA
    let state = load(&fixtures()).0.get_accounts_to_update()[1];
    let capped = |cap: u64| {
        load_with(&fixtures(), |a| {
            a.get_mut(&state).unwrap().data[8 + 842..8 + 850].copy_from_slice(&cap.to_le_bytes())
        })
        .0
    };
    assert_eq!(
        quote(&capped(out), USDG_MINT, ONYC_MINT, amount).unwrap(),
        out
    );
    assert!(quote(&capped(out - 1), USDG_MINT, ONYC_MINT, amount).is_err());
}

#[test]
fn user_accounts_must_be_the_signers_atas() {
    let (amm, _) = load(&fixtures());
    let user = Pubkey::new_unique();
    let jup = Pubkey::default();
    let params = |src, dst| SwapParams {
        swap_mode: SwapMode::ExactIn,
        in_amount: 1,
        out_amount: 1,
        source_mint: USDG_MINT,
        destination_mint: ONYC_MINT,
        source_token_account: src,
        destination_token_account: dst,
        token_transfer_authority: user,
        user,
        payer: user,
        quote_mint_to_referrer: None,
        jupiter_program_id: &jup,
        missing_dynamic_accounts_as_default: false,
    };
    assert!(
        amm.get_swap_and_account_metas(&params(Pubkey::new_unique(), Pubkey::new_unique()))
            .is_err()
    );
}

#[test]
fn encode_swap_data_validates_input() {
    let ph = |d: Option<Vec<u8>>| Swap::Placeholder { data: d };
    assert_eq!(
        encode_swap_data(&ph(Some(vec![0])), 5, 7).unwrap().len(),
        24
    );
    assert!(encode_swap_data(&ph(Some(vec![1])), 5, 7).is_ok());
    assert!(encode_swap_data(&ph(Some(vec![])), 5, 0).is_err());
    assert!(encode_swap_data(&ph(Some(vec![2])), 5, 0).is_err());
    assert!(encode_swap_data(&ph(None), 5, 0).is_err());
}

#[test]
fn failed_update_invalidates_quotes_until_next_good_update() {
    let (mut amm, mut accounts) = load(&fixtures());
    let amount = 10 * ONYC;
    assert!(quote(&amm, ONYC_MINT, USDG_MINT, amount).is_ok());
    let state = Pubkey::find_program_address(&[b"state"], &onre_jupiter::ONRE_PROGRAM_ID).0;
    // state.main_offer: payload offset 850
    let acc = accounts.get_mut(&state).unwrap();
    let good = acc.data[8 + 850..8 + 882].to_vec();
    acc.data[8 + 850] ^= 1;
    assert!(amm.update(&accounts).is_err());
    assert!(!amm.is_active());
    assert!(quote(&amm, ONYC_MINT, USDG_MINT, amount).is_err());
    accounts.get_mut(&state).unwrap().data[8 + 850..8 + 882].copy_from_slice(&good);
    amm.update(&accounts).unwrap();
    assert!(amm.is_active());
    assert!(quote(&amm, ONYC_MINT, USDG_MINT, amount).is_ok());
}
