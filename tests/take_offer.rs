//! Both routes through `OnreVenue`, against the locally built onre-sol program: ONyc
//! sells on a Prop AMM offer and ONyc buys on a NAV offer.

mod common;

use common::*;
use onre_pricing::PriceVector;
use onre_titan::constants::*;
use onre_titan::errors::{ExpectedFailure, OnreError};
use onre_titan::trading_venue::{AccountsCache, FromAccount, SwapType, VenueStatus};
use onre_titan::OnreVenue;
use solana_account::Account;
use solana_pubkey::Pubkey;
use solana_sdk::instruction::InstructionError;
use solana_sdk::message::Message;
use solana_sdk::signer::Signer;
use solana_sdk::transaction::TransactionError;

/// Compute limit the README recommends
const RECOMMENDED_COMPUTE_UNITS: u64 = 500_000;
/// Price during the harness Pricer's first daily step
const FIRST_PRICE: u64 = 1_050_287_671;
/// OnRe's InvalidTimestamp
const INVALID_TIMESTAMP: u32 = 6_125;
/// Token program error codes, not OnRe's
const ACCOUNT_FROZEN: u32 = 17;
const MINT_PAUSED: u32 = 67;

const SIDES: [Side; 2] = [Side::Buy, Side::Sell];

/// The setups of a buy: minting without any vault, minting with a linked pressure state
/// while refilling the sell route's vault, and paying out of an ONyc vault.
fn buy_setups() -> [(bool, Option<Pubkey>, Option<Pubkey>); 3] {
    [
        (false, None, None),
        (true, None, Some(liquidity_vault())),
        (false, Some(onyc_vault()), None),
    ]
}

fn set_up_buy(
    f: &mut Fixture,
    (linked, source, destination): (bool, Option<Pubkey>, Option<Pubkey>),
) {
    f.update_offer(Side::Buy, |c| {
        (c.linked, c.source, c.destination) = (linked, source, destination)
    });
}

/// ONyc for `amount` USD at `price` after the harness fee of 5 bps, at least 0.01 USD.
fn nav_out(amount: u64, price: u64) -> u64 {
    let net = amount - (amount * 5).div_ceil(10_000).max(USD / 100);
    (net as u128 * 1_000_000_000_000 / price as u128) as u64
}

/// The venue refuses to quote and the program refuses to execute.
fn assert_refused(f: &mut Fixture, side: Side, amount: u64, failure: ExpectedFailure) {
    let quote = f.quote(side, amount);
    assert!(
        quote.not_enough_liquidity && quote.expected_output == 0,
        "{side:?} {amount} {failure:?}"
    );
    assert_eq!(f.swap(side, amount, 1), Err(failure), "{side:?} {amount}");
}

/// The largest sell that is quotable, and the next amount.
fn largest_sell(f: &Fixture) -> (u64, u64) {
    let venue = f.venue(Side::Sell);
    let (mut fits, mut exceeds) = (ONYC, 100_000 * ONYC);
    while exceeds - fits > 1 {
        let middle = fits + (exceeds - fits) / 2;
        let quote = venue.quote_at(f.request(Side::Sell, middle), f.now());
        if quote.unwrap().not_enough_liquidity {
            exceeds = middle;
        } else {
            fits = middle;
        }
    }
    (fits, exceeds)
}

/// Linked buys and sells of several sizes while pressure, cadence, epochs, daily price
/// steps and BUFFER accrual all move.
fn assert_parity(f: &mut Fixture) {
    for round in 0..3 {
        for amount in [USD, 1_234_567_891, 5_000 * USD] {
            f.assert_exact(Side::Buy, amount);
            f.advance(601);
        }
        for amount in [ONYC, 512_345_678_901, 2_500 * ONYC] {
            f.assert_exact(Side::Sell, amount);
            f.advance(601);
        }
        // On top of that pressure these may lose their whole output to the haircut, or
        // exceed what is left in the vault; quote and program must agree either way.
        for amount in [6_000 * ONYC, 9_000 * ONYC] {
            if f.quote(Side::Sell, amount).not_enough_liquidity {
                let refused = f.swap(Side::Sell, amount, 1);
                assert!(
                    matches!(
                        refused,
                        Err(ExpectedFailure::AmountNotTradable
                            | ExpectedFailure::InsufficientLiquidity)
                    ),
                    "{amount}: {refused:?}"
                );
            } else {
                f.assert_exact(Side::Sell, amount);
            }
        }
        // Into the next epoch and price step, then past two epochs.
        f.advance([DAY, 3 * DAY, 0][round]);
    }
}

#[test]
fn quotes_equal_onchain_output() {
    let mut f = Fixture::new(Setup::default());
    assert_parity(&mut f);
    // The legacy BUFFER minted, so accrual did run without affecting the quotes.
    let reserve = pda(&[b"reserve_vault_authority"]);
    assert!(f.balance(reserve, f.onyc()) > 0);
    // The sell haircut was retained.
    assert!(f.balance(vault(4, 0), f.onyc()) > 0);
}

#[test]
fn quotes_equal_onchain_output_after_the_buffer_switch_and_cadence_shift() {
    let mut f = Fixture::new(Setup {
        asset_2022: true,
        ..Setup::default()
    });
    f.set_cadence_u0_max(1_000);
    f.assert_exact(Side::Buy, 1_000 * USD);
    let mut venue = f.venue(Side::Sell);
    f.advance(3_600);
    f.switch_buffer();
    // A router that only refreshes accounts follows the switch.
    f.refresh(&mut venue).unwrap();
    assert_eq!(
        venue
            .quote_at(f.request(Side::Sell, 100 * ONYC), f.now())
            .unwrap()
            .expected_output,
        f.assert_exact(Side::Sell, 100 * ONYC)
    );
    f.advance(3_600);
    assert_parity(&mut f);
    let reserve = pda(&[b"buffer_reserve", f.onyc().as_ref()]);
    assert!(f.balance(reserve, f.onyc()) > 0);
}

#[test]
fn a_mint_multisig_is_followed() {
    let mut f = Fixture::new(Setup::default());
    f.switch_buffer();
    let direct = SIDES.map(|side| f.swap_ix(side, 100 * USD, 1));
    let multisig = f.enable_mint_multisig();
    // Built before the change; refreshing the venue is enough to follow it.
    for (side, direct) in SIDES.into_iter().zip(direct) {
        assert_eq!(f.execute(side, direct), Err(ExpectedFailure::StaleAccounts));
        assert_eq!(f.swap_ix(side, 100 * USD, 1).accounts[23].pubkey, multisig);
    }
    f.advance(3_600);
    f.assert_exact(Side::Buy, 1_000 * USD);
    f.assert_exact(Side::Sell, 1_000 * ONYC);
}

#[test]
fn sells_are_quotable_up_to_the_last_unit_of_liquidity() {
    // No TVL target and a flatter wall, so the haircut stays below 100%.
    let mut f = Fixture::new(Setup {
        refill_target_bps: 0,
        hard_wall_target_bps: 0,
        wall_sensitivity: 10_000,
        ..Setup::default()
    });
    let (fits, exceeds) = largest_sell(&f);
    assert!(fits > 19_000 * ONYC);
    assert_refused(
        &mut f,
        Side::Sell,
        exceeds,
        ExpectedFailure::InsufficientLiquidity,
    );
    f.assert_exact(Side::Sell, fits);
}

#[test]
fn sells_across_the_hard_wall_are_exact() {
    // One sell per fresh epoch. The 10% TVL target caps the wall at about 10,600 USD
    // of the 20,000 in the vault; it binds for the smaller sizes, and the trade's own
    // volume moves the wall below it for the larger ones.
    let mut previous = 10_000;
    for amount in [100, 1_000, 5_000, 10_000, 14_000, 18_000] {
        let mut f = Fixture::new(Setup::default());
        let out = f.assert_exact(Side::Sell, amount * ONYC);
        let paid_bps = out * 1_000 * 10_000 / (amount * ONYC / 1_000 * 1_050);
        assert!(paid_bps < previous, "{amount}: {paid_bps} bps");
        previous = paid_bps;
    }
    assert!(previous < 2_000);
}

#[test]
fn sells_are_exact_across_epoch_and_step_boundaries() {
    const EPOCH: i64 = 5_000;
    // Without a TVL target, so every second of volume decay moves the wall.
    let mut f = Fixture::new(Setup {
        epoch: EPOCH,
        refill_target_bps: 0,
        hard_wall_target_bps: 0,
        ..Setup::default()
    });
    // The pressure epoch and the daily price step both started in this second.
    let start = f.now() as i64;
    let trade = |f: &mut Fixture| {
        f.assert_exact(Side::Buy, 300 * USD);
        f.assert_exact(Side::Sell, 900 * ONYC);
        f.assert_exact(Side::Sell, 700 * ONYC);
    };
    trade(&mut f);
    for boundary in [EPOCH, 3 * EPOCH, DAY] {
        f.advance(start + boundary - 1 - f.now() as i64);
        trade(&mut f);
        let before = f.quote(Side::Sell, 900 * ONYC).expected_output;
        f.advance(1);
        assert_eq!(f.now() as i64, start + boundary);
        assert_ne!(
            before,
            f.quote(Side::Sell, 900 * ONYC).expected_output,
            "{boundary}"
        );
        trade(&mut f);
    }
}

#[test]
fn prices_are_exact_across_vectors_and_intraday_steps() {
    let mut f = Fixture::new(Setup::default());
    f.advance(1);
    f.switch_buffer(); // before it, ONyc's Pricer copies the legacy main offer
    let now = f.now();
    // Based before they start, with steps that divide neither a day nor each other.
    let vectors = [
        PriceVector {
            start_time: now + 40_000,
            base_time: now + 40_000 - 100_123,
            base_price: 1_060_000_000,
            apr: 150_000,
            price_fix_duration: 5_000,
        },
        PriceVector {
            start_time: now + 80_000,
            base_time: now + 80_000 - 7_777,
            base_price: 1_080_000_000,
            apr: 90_000,
            price_fix_duration: 7_000,
        },
    ];
    for vector in vectors {
        f.add_pricer_vector(vector);
    }
    let [first, second] = vectors;
    for boundary in [
        first.start_time,
        first.base_time + 21 * 5_000,
        first.base_time + 25 * 5_000,
        second.start_time,
        second.base_time + 2 * 7_000,
        second.base_time + 15 * 7_000,
    ] {
        f.advance((boundary - 1 - f.now()) as i64);
        let before = f.assert_exact(Side::Buy, 1_000 * USD);
        f.assert_exact(Side::Sell, 100 * ONYC);
        f.advance(1);
        assert_eq!(f.now(), boundary);
        // A higher NAV buys less ONyc.
        assert!(f.assert_exact(Side::Buy, 1_000 * USD) < before);
        f.assert_exact(Side::Sell, 100 * ONYC);
    }
}

#[test]
fn a_separate_market_stats_account_is_followed() {
    let mut f = Fixture::new(Setup::default());
    let stale = SIDES.map(|side| f.swap_ix(side, 10 * ONYC, 1));
    let stats = f.create_market_stats();
    for (side, stale) in SIDES.into_iter().zip(stale) {
        assert_eq!(f.execute(side, stale), Err(ExpectedFailure::StaleAccounts));
        let ix = f.swap_ix(side, 10 * ONYC, 1);
        assert_eq!(
            [ix.accounts[17].pubkey, ix.accounts[18].pubkey],
            [stats, pda(&[b"market_stats"])]
        );
        f.assert_exact(side, 10 * ONYC);
    }
}

#[test]
fn untradable_amounts_are_not_offered() {
    let mut f = Fixture::new(Setup::default());
    // Within the vault balance, but so far past the wall that the haircut is 100%.
    let untradable = ExpectedFailure::AmountNotTradable;
    assert_refused(&mut f, Side::Sell, 19_000 * ONYC, untradable);
    // Not more than the minimum fee: too small rather than too large.
    for (side, amount) in [(Side::Buy, USD / 100), (Side::Sell, ONYC / 50)] {
        for small in [0, amount] {
            let quote = f.quote(side, small);
            assert_eq!(
                (quote.expected_output, quote.not_enough_liquidity),
                (0, false)
            );
        }
        assert_eq!(f.swap(side, amount, 1), Err(untradable));
        f.assert_exact(side, amount * 2);
    }
}

#[test]
fn deadline_is_inclusive_and_enforced() {
    let mut f = Fixture::new(Setup::default());
    let ix = |f: &Fixture, deadline| {
        f.venue(Side::Buy)
            .generate_swap_instruction(
                f.request(Side::Buy, 10 * USD),
                f.ctx.user.pubkey(),
                1,
                deadline,
            )
            .unwrap()
    };
    let (late, exact) = (ix(&f, f.now() - 1), ix(&f, f.now()));
    assert_eq!(f.execute(Side::Buy, late), Err(ExpectedFailure::Expired));
    assert!(f.execute(Side::Buy, exact).is_ok());
}

#[test]
fn emergency_states_are_not_quotable_and_classified() {
    let mut f = Fixture::new(Setup::default());
    for side in SIDES {
        let components = f.offers[side as usize];
        for (component, key, status) in [
            ("offer_config", f.offer(side), VenueStatus::OfferDisabled),
            (
                "managed_token",
                f.managed_token(),
                VenueStatus::ManagedTokenDisabled,
            ),
            ("pricer", f.pricer(), VenueStatus::PricerDisabled),
            (
                "quoter",
                quoter(components.quoter),
                VenueStatus::QuoterDisabled,
            ),
            (
                "fee_config",
                fee_config(components.fee),
                VenueStatus::FeeConfigDisabled,
            ),
        ] {
            let instruction = format!("set_{component}_enabled");
            f.set_enabled(&instruction, key, false);
            assert_eq!(f.status(side), status);
            assert_refused(
                &mut f,
                side,
                100 * USD,
                ExpectedFailure::ConfigurationDisabled,
            );
            f.set_enabled(&instruction, key, true);
            assert_eq!(f.status(side), VenueStatus::Active);
        }
        f.set_kill_switch(true);
        assert_eq!(f.status(side), VenueStatus::KillSwitchActive);
        assert_refused(
            &mut f,
            side,
            100 * USD,
            ExpectedFailure::KillSwitchActivated,
        );
        f.set_kill_switch(false);
        f.assert_exact(side, 10 * ONYC);
    }

    // Each route has its own offer and quoter, although they share the pressure state.
    for (off, on) in [(Side::Buy, Side::Sell), (Side::Sell, Side::Buy)] {
        let key = quoter(f.offers[off as usize].quoter);
        f.set_enabled("set_quoter_enabled", key, false);
        f.set_enabled("set_offer_config_enabled", f.offer(off), false);
        f.assert_exact(on, 10 * ONYC);
        f.set_enabled("set_quoter_enabled", key, true);
        f.set_enabled("set_offer_config_enabled", f.offer(off), true);
    }

    // Every settlement refreshes the market stats, which need the exclusions.
    let key = f.supply_exclusions();
    let exclusions = f.ctx.svm.get_account(&key).unwrap();
    f.ctx.svm.set_account(key, Account::default()).unwrap();
    for side in SIDES {
        assert_eq!(f.status(side), VenueStatus::SupplyExclusionsMissing);
        let required = ExpectedFailure::SupplyExclusionsRequired;
        assert_refused(&mut f, side, 100 * USD, required);
    }
    f.ctx.svm.set_account(key, exclusions).unwrap();

    f.take_back_mint_authority();
    for side in SIDES {
        assert_eq!(f.status(side), VenueStatus::ProgramNotMintAuthority);
        assert!(f.quote(side, 100 * USD).not_enough_liquidity);
        assert!(f.swap(side, 100 * USD, 1).is_err());
    }
}

#[test]
fn other_kinds_of_offers_are_unsupported() {
    // A Prop AMM buy, a NAV sell, and a Pricer the program does not use for ONyc itself.
    let mut f = Fixture::new(Setup::default());
    f.create_pricer(1);
    for side in SIDES {
        let supported = f.offers[side as usize];
        f.update_offer(side, |c| c.quoter = NAV + PROP_AMM - c.quoter);
        assert_eq!(f.status(side), VenueStatus::UnsupportedRoute);
        assert!(f.quote(side, 10 * ONYC).not_enough_liquidity);
        f.update_offer(side, |c| *c = supported);
        f.assert_exact(side, 10 * ONYC);
        f.update_offer(side, |c| c.pricer = 1);
        assert_eq!(f.status(side), VenueStatus::UnsupportedRoute);
        assert!(f.quote(side, 10 * ONYC).not_enough_liquidity);
    }

    // Selling for an asset with more decimals than ONyc.
    let mut f = Fixture::new(Setup::default());
    let mut mint = f.ctx.svm.get_account(&f.asset).unwrap();
    for (decimals, status) in [
        (9, VenueStatus::Active),
        (10, VenueStatus::UnsupportedRoute),
    ] {
        mint.data[44] = decimals;
        f.ctx.svm.set_account(f.asset, mint.clone()).unwrap();
        assert_eq!(f.status(Side::Sell), status);
        assert_eq!(f.status(Side::Buy), VenueStatus::Active);
    }
}

#[test]
fn replaced_components_are_reported_as_stale_then_followed() {
    let mut f = Fixture::new(Setup::default());
    let mut venue = f.venue(Side::Buy);
    let stale = f.swap_ix(Side::Buy, 100 * USD, 1);
    f.create_fee_config(9, 6, 200, 0);
    f.update_offer(Side::Buy, |c| c.fee = 9);
    assert_eq!(
        f.execute(Side::Buy, stale),
        Err(ExpectedFailure::StaleAccounts)
    );

    // The cache only holds the old keys: the refresh fails, then asks for the new one.
    let old_keys = venue.get_required_pubkeys_for_update();
    assert!(matches!(
        f.refresh(&mut venue),
        Err(OnreError::NoAccountFound(_))
    ));
    assert_ne!(venue.get_required_pubkeys_for_update(), old_keys);
    // Older data is not used after a failure.
    assert!(!venue.initialized());
    let request = f.request(Side::Buy, 100 * USD);
    assert!(matches!(
        venue.quote_at(request.clone(), f.now()),
        Err(OnreError::NotInitialized)
    ));
    f.refresh(&mut venue).unwrap();
    assert!(venue.initialized());
    let quote = venue.quote_at(request, f.now()).unwrap();
    assert_eq!(f.assert_exact(Side::Buy, 100 * USD), quote.expected_output);

    // The pressure state must be passed exactly when the offer is linked to it.
    for linked in [false, true] {
        let stale = f.swap_ix(Side::Buy, 100 * USD, 1);
        f.update_offer(Side::Buy, |c| c.linked = linked);
        assert_eq!(
            f.execute(Side::Buy, stale),
            Err(ExpectedFailure::StaleAccounts)
        );
        f.assert_exact(Side::Buy, 100 * USD);
    }
}

/// Serves each batch from the next snapshot, and the last one from then on, like a cache
/// that changes while the venue refreshes.
struct ChangingCache {
    snapshots: Vec<SnapshotCache>,
    next: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl AccountsCache for ChangingCache {
    async fn get_account(&self, key: &Pubkey) -> Result<Option<Account>, OnreError> {
        Ok(self.get_accounts(&[*key]).await?.remove(0))
    }
    async fn get_accounts(&self, keys: &[Pubkey]) -> Result<Vec<Option<Account>>, OnreError> {
        let next = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.snapshots[next.min(self.snapshots.len() - 1)]
            .get_accounts(keys)
            .await
    }
}

#[test]
fn a_change_between_two_batches_is_not_missed() {
    let mut f = Fixture::new(Setup::default());
    let mut venue = f.venue(Side::Buy);
    let mut keys = venue.get_required_pubkeys_for_update();
    keys.extend([fee_config(9), fee_config(10)]);

    // First batch: a new FeeConfig on an enabled offer.
    f.create_fee_config(9, 6, 200, 0);
    f.create_fee_config(10, 6, 300, 0);
    f.update_offer(Side::Buy, |c| c.fee = 9);
    let first = SnapshotCache::from_svm(&f.ctx.svm, &keys);
    // Second batch: that offer was meanwhile disabled and changed once more.
    f.update_offer(Side::Buy, |c| c.fee = 10);
    f.set_enabled("set_offer_config_enabled", f.offer(Side::Buy), false);
    let second = SnapshotCache::from_svm(&f.ctx.svm, &keys);

    let cache = ChangingCache {
        snapshots: vec![first, second],
        next: Default::default(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(venue.update_state(&cache)).unwrap();
    assert_eq!(venue.status().unwrap(), VenueStatus::OfferDisabled);

    // An offer that keeps changing is not loaded from accounts it did not request.
    f.set_enabled("set_offer_config_enabled", f.offer(Side::Buy), true);
    let mut snapshots = vec![];
    for fee in [9, 10, 9] {
        f.update_offer(Side::Buy, |c| c.fee = fee);
        snapshots.push(SnapshotCache::from_svm(&f.ctx.svm, &keys));
    }
    let cache = ChangingCache {
        snapshots,
        next: Default::default(),
    };
    assert!(matches!(
        runtime.block_on(venue.update_state(&cache)),
        Err(OnreError::FailedToFetchMultipleAccounts)
    ));
    assert!(matches!(venue.status(), Err(OnreError::NotInitialized)));
    // The next refresh finds it settled.
    runtime.block_on(venue.update_state(&cache)).unwrap();
    let quote = venue
        .quote_at(f.request(Side::Buy, 100 * USD), f.now())
        .unwrap();
    assert_eq!(f.assert_exact(Side::Buy, 100 * USD), quote.expected_output);
}

#[test]
fn accounts_match_the_idl_order_and_flags() {
    let mut cases = vec![(Side::Sell, buy_setups()[0], None)];
    for setup in buy_setups() {
        cases.push((Side::Buy, setup, setup.1.map(|_| 1_000 * ONYC)));
    }
    for (side, setup, onyc_inventory) in cases {
        let mut f = Fixture::new(Setup {
            asset_2022: true,
            onyc_inventory,
            ..Setup::default()
        });
        set_up_buy(&mut f, setup);
        let (user, onyc) = (f.ctx.user.pubkey(), f.onyc());
        let (input, output) = f.mints(side);
        let buy = matches!(side, Side::Buy);
        let (input_program, output_program) = if buy {
            (TOKEN_22_PROGRAM, TOKEN_PROGRAM)
        } else {
            (TOKEN_PROGRAM, TOKEN_22_PROGRAM)
        };
        let permissionless = pda(&[b"permissionless-1"]);
        let (fee, proceeds) = (vault(0, 0), vault(1, 0));
        let haircut = (!buy).then(|| vault(4, 0));
        let c = f.offers[side as usize];
        let onyc_ata = |seeds: &[&[u8]]| (f.ata(pda(seeds), onyc), true);
        // The program ID, read-only, stands for an omitted account.
        let none = (ONRE_PROGRAM_ID, false);
        let owner = |vault: Option<Pubkey>| vault.map_or(none, |vault| (vault, false));
        let held =
            |vault: Option<Pubkey>, mint| vault.map_or(none, |vault| (f.ata(vault, mint), true));
        // (address, writable), in the order of `take_offer` in the onre-sol IDL.
        let expected = [
            (f.offer(side), false),
            (f.managed_token(), false),
            (f.pricer(), false),
            (quoter(if buy { NAV } else { PROP_AMM }), false),
            (fee_config(c.fee), false),
            (proceeds, false),
            (fee, false),
            (input, true),
            (output, true),
            (f.ata(user, input), true),
            (f.ata(user, output), true),
            held(buy.then_some(proceeds), input),
            (f.ata(fee, input), true),
            (pda(&[b"mint_authority"]), false),
            (pda(&[b"state"]), false),
            (f.managed_buffer(), true),
            (f.pricer(), false),
            (pda(&[b"market_stats"]), true),
            (pda(&[b"market_stats"]), true),
            (f.supply_exclusions(), false),
            onyc_ata(&[b"buffer_reserve", onyc.as_ref()]),
            onyc_ata(&[b"buffer_management", onyc.as_ref()]),
            onyc_ata(&[b"buffer_performance", onyc.as_ref()]),
            none, // no mint multisig
            (pda(&[b"buffer_state"]), true),
            onyc_ata(&[b"reserve_vault_authority"]),
            onyc_ata(&[b"configurable_vault", b"management_fee"]),
            onyc_ata(&[b"configurable_vault", b"performance_fee"]),
            (SYSVAR_INSTRUCTIONS, false),
            (user, true),
            (input_program, false),
            (output_program, false),
            (ASSOCIATED_TOKEN_PROGRAM, false),
            (SYSTEM_PROGRAM, false),
            if c.linked {
                (prop_amm_state(), true)
            } else {
                none
            },
            owner(c.source),
            held(c.source, output),
            owner(c.destination),
            held(c.destination, input),
            owner(haircut),
            held(haircut, input),
            (permissionless, false),
            (f.ata(permissionless, input), true),
            (f.ata(permissionless, output), true),
        ];
        let ix = f.swap_ix(side, 100 * USD, 5);
        let actual: Vec<_> = ix
            .accounts
            .iter()
            .map(|meta| (meta.pubkey, meta.is_writable))
            .collect();
        assert_eq!(actual, expected);
        let signers: Vec<_> = ix.accounts.iter().filter(|meta| meta.is_signer).collect();
        assert_eq!((signers.len(), signers[0].pubkey), (1, user));

        let mut data = vec![128, 156, 242, 207, 237, 192, 103, 240];
        data.extend_from_slice(&(100 * USD).to_le_bytes());
        data.extend_from_slice(&5u64.to_le_bytes());
        data.extend_from_slice(&f.now().to_le_bytes());
        data.push(0);
        assert_eq!(ix.data, data);

        // Without a lookup table the swap alone exceeds the 1,232-byte limit.
        let message = Message::new(std::slice::from_ref(&ix), Some(&user));
        let legacy = 1 + 64 + message.serialize().len();
        assert!(legacy > 1_232);
        f.execute(side, ix).unwrap();
        println!(
            "{side:?} {c:?}: {legacy} bytes without a lookup table, (bytes, accounts) {:?} with",
            f.largest_tx
        );
    }
}

#[test]
fn requests_and_offers_are_validated() {
    let f = Fixture::new(Setup::default());
    let venue = f.venue(Side::Buy);
    let user = f.ctx.user.pubkey();
    let request = f.request(Side::Buy, USD);

    let mut exact_out = request.clone();
    exact_out.swap_type = SwapType::ExactOut;
    assert!(matches!(
        venue.quote(exact_out.clone()),
        Err(OnreError::ExactOutNotSupported)
    ));
    assert!(venue
        .generate_swap_instruction(exact_out, user, 1, u64::MAX)
        .is_err());
    assert!(matches!(
        venue.generate_swap_instruction(request.clone(), user, 0, u64::MAX),
        Err(OnreError::InvalidMinimumOut)
    ));
    // Neither another mint nor the reverse direction.
    let other = Pubkey::new_unique();
    let mut unknown = request.clone();
    unknown.output_mint = other;
    assert!(matches!(venue.quote(unknown), Err(OnreError::InvalidMint(mint)) if mint == other));
    assert!(matches!(
        venue.quote(f.request(Side::Sell, ONYC)),
        Err(OnreError::InvalidMint(_))
    ));
    assert!(matches!(
        f.unloaded_venue(Side::Buy).quote(request.clone()),
        Err(OnreError::NotInitialized)
    ));
    // Same clock as the chain here, so the wall-clock quote is the on-chain one.
    assert_eq!(
        venue.quote(request.clone()).unwrap().expected_output,
        venue.quote_at(request, f.now()).unwrap().expected_output
    );

    // Permissioned (0) and whitelisted (2) offers, and worker execution (1).
    let key = f.offer(Side::Buy);
    let account = f.ctx.svm.get_account(&key).unwrap();
    for (offset, value) in [(8 + 72, 0), (8 + 72, 2), (8 + 73, 1)] {
        let mut account = account.clone();
        account.data[offset] = value;
        assert!(matches!(
            OnreVenue::from_account(&key, &account),
            Err(OnreError::PermissionlessNotAllowed)
        ));
    }
}

/// Both routes through `custody`, with ONyc minted and burned, then with ONyc held in
/// the same custody.
fn assert_parity_with_custody(name: &str, custody: Pubkey, prepare: impl FnOnce(&mut Fixture)) {
    let mut f = Fixture::new(Setup::default());
    prepare(&mut f);
    let (asset, onyc) = (f.asset, f.onyc());
    f.fund(asset, custody, 20_000 * USD);
    create_token_account(&mut f.ctx.svm, &onyc, &custody, 5_000 * ONYC);
    for holds_onyc in [None, Some(custody)] {
        f.update_offer(Side::Buy, |c| {
            (c.source, c.destination) = (holds_onyc, Some(custody))
        });
        f.update_offer(Side::Sell, |c| {
            (c.source, c.destination) = (Some(custody), holds_onyc)
        });
        for (side, amount) in [
            (Side::Buy, 1_000 * USD),
            (Side::Sell, 700 * ONYC),
            (Side::Buy, 3_000 * USD),
            (Side::Sell, 5_000 * ONYC),
        ] {
            println!("{name} {side:?} {amount}");
            f.assert_exact(side, amount);
            f.advance(601);
        }
    }
}

#[test]
fn every_kind_of_custody_is_exact() {
    assert_parity_with_custody("modular liquidity", vault(2, 1), |_| {});

    // A bare signing PDA: the program accepts it although no account exists.
    let custody = pda(&[b"redemption_offer_vault_authority"]);
    assert_parity_with_custody("redemption authority", custody, |f| {
        assert!(f.ctx.svm.get_account(&custody).is_none())
    });

    // onre-sol `ConfigurableVaultKind`, in stored order.
    for (kind, seed) in [
        "offer_fee",
        "management_fee",
        "performance_fee",
        "prop_amm_buy_fee",
        "offer_proceeds",
        "prop_amm_proceeds",
        "permissionless_offer_fee",
        "redemption_fee",
        "prop_amm_sell_fee",
    ]
    .into_iter()
    .enumerate()
    {
        let seed_bytes = seed.as_bytes();
        let custody = pda(&[b"configurable_vault", seed_bytes]);
        assert_parity_with_custody(seed, custody, |f| {
            create_configurable_vault(&mut f.ctx.svm, seed_bytes, kind as u8);
        });
    }
}

#[test]
fn first_time_users_get_exact_quotes_within_the_compute_limit() {
    let mut cases = vec![(Side::Sell, buy_setups()[0])];
    cases.extend(buy_setups().map(|setup| (Side::Buy, setup)));
    // Plain, then with BUFFER fees and separate market stats, then also with the per-mint
    // BUFFER and a mint multisig, which requires it.
    let modes = [(false, false), (true, false), (true, true)];
    for ((side, setup), (full, switched)) in cases
        .into_iter()
        .flat_map(|case| modes.map(|mode| (case, mode)))
    {
        for asset_2022 in [false, true] {
            let mut f = Fixture::new(Setup {
                asset_2022,
                onyc_inventory: setup.1.map(|_| 10_000 * ONYC),
                ..Setup::default()
            });
            set_up_buy(&mut f, setup);
            if full {
                f.set_buffer_fees();
                f.create_market_stats();
            }
            if switched {
                f.advance(1);
                f.switch_buffer();
                f.enable_mint_multisig();
            }
            // The first swap ever: neither the user's output account nor any of the
            // intermediary, fee, proceeds and haircut accounts exist.
            let (input, output) = f.mints(side);
            let user = f.ctx.user.pubkey();
            let permissionless = pda(&[b"permissionless-1"]);
            for (owner, mint) in [
                (user, output),
                (permissionless, input),
                (permissionless, output),
                (vault(0, 0), input),
                (vault(1, 0), input),
                (vault(4, 0), input),
            ] {
                f.remove_token_account(owner, mint);
            }
            let amount = 1_000 * if output == f.onyc() { USD } else { ONYC };
            f.advance(3_600); // the BUFFER accrues
            let out = f.assert_exact(side, amount);
            assert_eq!(f.balance(user, output), out);
            let first = f.most_compute;
            f.most_compute = 0;
            f.advance(3_600);
            f.assert_exact(side, amount);
            println!(
                "{side:?} {full} {switched}: first {first} CU, then {} CU, (bytes, accounts) {:?}",
                f.most_compute, f.largest_tx
            );
            assert!(first.max(f.most_compute) < RECOMMENDED_COMPUTE_UNITS);
        }
    }
}

#[test]
fn a_lagging_local_clock_does_not_change_the_quote() {
    // Without a BUFFER only the pressure epoch bounds the clock from below, with one
    // its last accrual does too.
    for buffer in [false, true] {
        let mut f = Fixture::new(Setup {
            buffer,
            ..Setup::default()
        });
        f.set_cadence_u0_max(1_000);
        for side in SIDES {
            // The first epoch started this very second, when the state was created. The
            // cadence, which only exists inside an epoch, prices these small sells.
            let amount = 10 * if matches!(side, Side::Buy) { USD } else { ONYC };
            for _ in 0..5 {
                f.assert_exact(side, amount);
            }
            let lagging = f
                .venue(side)
                .quote_at(f.request(side, amount), f.now() - 30)
                .unwrap()
                .expected_output;
            assert_eq!(f.assert_exact(side, amount), lagging, "{side:?} {buffer}");
        }
    }
}

#[test]
fn a_time_before_the_buffer_baseline_is_quoted_at_the_baseline_but_not_executable() {
    let mut f = Fixture::new(Setup::default());
    f.advance(3_600);
    f.assert_exact(Side::Buy, 100 * USD);
    let at_baseline = f.quote(Side::Buy, 100 * USD).expected_output;
    f.advance(-1);
    assert_eq!(f.quote(Side::Buy, 100 * USD).expected_output, at_baseline);
    let ix = f.swap_ix(Side::Buy, 100 * USD, 1);
    assert_eq!(f.execute_raw(Side::Buy, ix), Err(INVALID_TIMESTAMP));
}

#[test]
fn a_paused_asset_is_not_quotable() {
    let mut f = Fixture::new(Setup {
        asset_2022: true,
        ..Setup::default()
    });
    f.set_asset_paused(true);
    for side in SIDES {
        let ix = f.swap_ix(side, 10 * ONYC, 1);
        assert_eq!(f.execute_raw(side, ix), Err(MINT_PAUSED));
        assert!(f.quote(side, 10 * ONYC).not_enough_liquidity);
        assert_eq!(f.status(side), VenueStatus::TokenPaused);
    }
    f.set_asset_paused(false);
    f.assert_exact(Side::Buy, 100 * USD);
    f.assert_exact(Side::Sell, 100 * ONYC);
}

#[test]
fn a_frozen_vault_account_is_not_quotable() {
    // Below its refill target, so every buy also deposits into the asset vault.
    let mut f = Fixture::new(Setup {
        liquidity: 10_000 * USD,
        onyc_inventory: Some(5_000 * ONYC),
        ..Setup::default()
    });
    // Each vault is the source of one route and the destination of the other.
    for (owner, mint) in [(liquidity_vault(), f.asset), (onyc_vault(), f.onyc())] {
        f.set_frozen(owner, mint, true);
        for (side, amount) in [(Side::Buy, 100 * USD), (Side::Sell, 100 * ONYC)] {
            let ix = f.swap_ix(side, amount, 1);
            assert_eq!(f.execute_raw(side, ix), Err(ACCOUNT_FROZEN), "{side:?}");
            assert_eq!(f.status(side), VenueStatus::VaultFrozen);
            assert!(f.quote(side, amount).not_enough_liquidity);
        }
        f.set_frozen(owner, mint, false);
    }
    f.assert_exact(Side::Buy, 100 * USD);
    f.assert_exact(Side::Sell, 100 * ONYC);
}

/// Every other token account OnRe's side of a swap uses, in both BUFFER modes.
#[test]
fn only_frozen_accounts_a_swap_uses_stop_its_route() {
    for switched in [false, true] {
        // Below its refill target, so every buy also deposits into the asset vault.
        let mut f = Fixture::new(Setup {
            liquidity: 10_000 * USD,
            ..Setup::default()
        });
        f.set_buffer_fees();
        if switched {
            f.advance(1);
            f.switch_buffer();
        }
        let (asset, onyc) = (f.asset, f.onyc());
        let (buy, sell) = ((Side::Buy, 100 * USD), (Side::Sell, 100 * ONYC));
        // A first swap each way creates all accounts.
        f.assert_exact(buy.0, buy.1);
        f.assert_exact(sell.0, sell.1);
        create_token_account(&mut f.ctx.svm, &onyc, &vault(1, 0), 0);

        let permissionless = pda(&[b"permissionless-1"]);
        let mut cases = vec![
            (permissionless, asset, vec![buy, sell]),
            (permissionless, onyc, vec![buy, sell]),
            (vault(0, 0), asset, vec![buy]),
            (vault(0, 0), onyc, vec![sell]),
            (vault(1, 0), asset, vec![buy]),
            // Sells have no proceeds.
            (vault(1, 0), onyc, vec![]),
            (vault(4, 0), onyc, vec![sell]),
            (liquidity_vault(), asset, vec![buy, sell]),
        ];
        let active = if switched {
            // The legacy vaults no longer receive anything.
            cases.extend(f.legacy_buffer_vaults().map(|v| (v, onyc, vec![])));
            f.managed_buffer_vaults()
        } else {
            f.legacy_buffer_vaults()
        };
        cases.extend(active.map(|vault| (vault, onyc, vec![buy, sell])));

        for (owner, mint, blocked) in cases {
            f.set_frozen(owner, mint, true);
            for (side, amount) in [buy, sell] {
                // The BUFFER only mints once time has passed.
                f.advance(601);
                if blocked.contains(&(side, amount)) {
                    let ix = f.swap_ix(side, amount, 1);
                    let failure = f.execute_raw(side, ix);
                    assert_eq!(failure, Err(ACCOUNT_FROZEN), "{side:?} {owner} {mint}");
                    assert_eq!(f.status(side), VenueStatus::VaultFrozen);
                    assert!(f.quote(side, amount).not_enough_liquidity);
                } else {
                    f.assert_exact(side, amount);
                }
            }
            f.set_frozen(owner, mint, false);
        }
        if switched {
            continue;
        }

        // Without a fee or an accrual, nothing goes to these vaults.
        let [reserve, management, performance] = active;
        f.create_fee_config(9, 6, 0, 0);
        f.update_offer(Side::Buy, |c| c.fee = 9);
        f.admin_legacy_buffer("set_buffer_gross_apr", &0u64.to_le_bytes());
        f.set_frozen(vault(0, 0), asset, true);
        f.set_frozen(reserve, onyc, true);
        f.advance(601);
        f.assert_exact(buy.0, buy.1);
        f.assert_exact(sell.0, sell.1);
        f.set_frozen(reserve, onyc, false);
        f.admin_legacy_buffer("set_buffer_gross_apr", &200_000u64.to_le_bytes());
        f.admin_legacy_buffer("set_buffer_fee_config", &[0; 5]);
        f.set_frozen(management, onyc, true);
        f.set_frozen(performance, onyc, true);
        f.advance(601);
        f.assert_exact(buy.0, buy.1);
        f.assert_exact(sell.0, sell.1);
    }
}

#[test]
fn a_transfer_hook_is_only_supported_without_a_program() {
    let mut f = Fixture::new(Setup {
        asset_2022: true,
        ..Setup::default()
    });
    for side in SIDES {
        // The harness mint has the extension with an authority but no program.
        f.assert_exact(side, 10 * ONYC);
        let mut venue = f.venue(side);
        f.set_asset_transfer_hook(Some(Pubkey::new_unique()));
        f.refresh(&mut venue).unwrap();
        assert_eq!(
            venue.status().unwrap(),
            VenueStatus::TransferHookUnsupported
        );
        assert!(f.quote(side, 10 * ONYC).not_enough_liquidity);
        let ix = f.swap_ix(side, 10 * ONYC, 1);
        let failure = f.send_swap(ix).unwrap_err();
        assert!(
            matches!(
                failure.err,
                TransactionError::InstructionError(1, InstructionError::MissingAccount)
            ),
            "{:?}",
            failure.err
        );
        f.set_asset_transfer_hook(None);
        f.assert_exact(side, 10 * ONYC);
    }
}

#[test]
fn a_transfer_fee_stops_routing_from_its_announcement_until_it_is_out_of_effect() {
    let mut f = Fixture::new(Setup {
        asset_2022: true,
        ..Setup::default()
    });
    let assert_unsupported = |f: &Fixture| {
        for side in SIDES {
            assert_eq!(f.status(side), VenueStatus::TransferFeeUnsupported);
            assert!(f.quote(side, 10 * ONYC).not_enough_liquidity);
        }
    };
    let refused = Err(ExpectedFailure::TransferFeeNotSupported);
    // Token-2022 applies a change two epochs later.
    f.set_asset_transfer_fee(10, 1_000);
    assert_unsupported(&f);
    f.advance_epochs(2);
    assert_unsupported(&f);
    f.set_asset_transfer_fee(0, 0);
    f.advance_epochs(1);
    // The old fee still applies, on chain as well.
    assert_unsupported(&f);
    assert_eq!(f.swap(Side::Buy, 100 * USD, 1), refused);
    f.advance_epochs(1);
    f.assert_exact(Side::Buy, 100 * USD);
    f.assert_exact(Side::Sell, 100 * ONYC);
    // The program also rejects a zero rate with a nonzero maximum.
    f.set_asset_transfer_fee(0, 1);
    assert_unsupported(&f);
    f.advance_epochs(2);
    assert_unsupported(&f);
    assert_eq!(f.swap(Side::Buy, 100 * USD, 1), refused);
}

#[test]
fn buys_are_exact_at_nav_for_every_size_and_setup() {
    for asset_2022 in [false, true] {
        for setup in buy_setups() {
            let (_, source, destination) = setup;
            let mut f = Fixture::new(Setup {
                asset_2022,
                onyc_inventory: source.map(|_| 1_000_000 * ONYC),
                ..Setup::default()
            });
            set_up_buy(&mut f, setup);
            let (asset, onyc) = (f.asset, f.onyc());
            f.fund(asset, f.ctx.user.pubkey(), 10_000_000 * USD);
            // From the smallest amount that pays out to twice the pool's TVL.
            let sizes = [
                USD / 100 + 1,
                USD,
                1_234_567_891,
                50_000 * USD,
                200_000 * USD,
            ];
            // The Pricer steps daily, starting at the current second.
            let start = f.now() as i64;
            for time in [0, DAY - 1, DAY, 5 * DAY / 2] {
                f.advance(start + time - f.now() as i64);
                let (supply, vault) = (f.onyc_supply(), f.balance(liquidity_vault(), asset));
                for size in sizes {
                    let out = f.assert_exact(Side::Buy, size);
                    let first_day = nav_out(size, FIRST_PRICE);
                    if time < DAY {
                        assert_eq!(out, first_day, "{setup:?} {size}");
                    } else {
                        assert!(out < first_day, "{setup:?} {size}");
                    }
                }
                assert!(f.onyc_supply() > supply || source.is_some());
                assert_eq!(
                    f.balance(liquidity_vault(), asset) > vault,
                    destination.is_some(),
                    "{setup:?} {time}"
                );
                f.assert_exact(Side::Sell, 100 * ONYC);
                if time == DAY - 1 {
                    f.switch_buffer();
                }
            }
            for buffer in [
                pda(&[b"reserve_vault_authority"]),
                pda(&[b"buffer_reserve", onyc.as_ref()]),
            ] {
                assert!(f.balance(buffer, onyc) > 0, "BUFFER accrued");
            }
        }
    }
}

#[test]
fn buys_stop_at_the_inventory_and_mint_caps() {
    let amount = 1_000 * USD;
    // One unit short of the output, then exactly the output. No fallback to minting.
    let out = nav_out(amount, FIRST_PRICE);
    for inventory in [out - 1, out] {
        let mut f = Fixture::new(Setup {
            onyc_inventory: Some(inventory),
            ..Setup::default()
        });
        if inventory < out {
            let failure = ExpectedFailure::InsufficientLiquidity;
            assert_refused(&mut f, Side::Buy, amount, failure);
        } else {
            assert_eq!(f.assert_exact(Side::Buy, amount), out);
        }
    }

    // Minting: the per-mint cap, then the maximum supply, which the BUFFER uses first.
    let mut f = Fixture::new(Setup::default());
    let limit = ExpectedFailure::MintLimitExceeded;
    f.assert_exact(Side::Buy, USD); // settles the BUFFER
    f.set_mint_limits(0, out - 1);
    assert_refused(&mut f, Side::Buy, amount, limit);
    f.set_mint_limits(0, out);
    f.assert_exact(Side::Buy, amount);

    // The harness BUFFER accrues at 20%, the Pricer at 10%.
    let accrual = |f: &Fixture| {
        onre_pricing::modular::gross_buffer_accrual(f.onyc_supply(), 200_000, 100_000, 3_600)
            .unwrap()
    };
    for switched in [false, true] {
        if switched {
            f.set_mint_limits(0, 0);
            f.advance(1_800);
            f.switch_buffer();
        }
        let supply = f.onyc_supply() + accrual(&f) + out;
        assert!(supply > f.onyc_supply() + out);
        f.advance(3_600);
        f.set_mint_limits(supply - 1, 0);
        assert_refused(&mut f, Side::Buy, amount, limit);
        f.set_mint_limits(supply, 0);
        f.assert_exact(Side::Buy, amount);
        assert_eq!(f.onyc_supply(), supply);

        // A cap below the accrual alone blocks even a sell, which mints nothing itself.
        let accrued = accrual(&f);
        f.advance(3_600);
        f.set_mint_limits(0, accrued - 1);
        assert_refused(&mut f, Side::Sell, ONYC, limit);
        f.set_mint_limits(0, accrued);
        f.assert_exact(Side::Sell, ONYC);
    }
}

#[test]
fn a_buy_moves_the_sell_quote_only_through_a_linked_pressure_state() {
    let tracker = |f: &Fixture| f.ctx.svm.get_account(&prop_amm_state()).unwrap().data;
    let mut sell_quotes = vec![];
    for linked in [false, true] {
        let mut f = Fixture::new(Setup::default());
        set_up_buy(&mut f, (linked, None, None));
        // Sell pressure for the buy to relieve, enough to move the wall below its target.
        f.assert_exact(Side::Sell, 6_000 * ONYC);
        let state = tracker(&f);
        let out = f.assert_exact(Side::Buy, 2_000 * USD);
        assert_eq!(out, nav_out(2_000 * USD, FIRST_PRICE));
        if linked {
            // `current_buy_volume` and `current_buy_trade_count`
            let after = tracker(&f);
            let volume = u128::from_le_bytes(after[146..162].try_into().unwrap());
            let count = u32::from_le_bytes(after[206..210].try_into().unwrap());
            assert_eq!((volume, count), (1_999 * USD as u128, 1));
        } else {
            assert_eq!(tracker(&f), state);
        }
        // The recorded volume does not price the next buy.
        assert_eq!(f.quote(Side::Buy, 2_000 * USD).expected_output, out);

        sell_quotes.push(f.assert_exact(Side::Sell, 1_000 * ONYC));
        // The buy also rolls a linked tracker into the next epoch.
        f.advance(3 * DAY / 2);
        f.assert_exact(Side::Buy, 500 * USD);
        f.assert_exact(Side::Sell, 1_000 * ONYC);
    }
    assert!(sell_quotes[1] > sell_quotes[0], "{sell_quotes:?}");
}

#[test]
fn a_buy_has_the_monotonicity_a_router_relies_on() {
    // One input unit buys at most 952 output units at this price. The fee and the output
    // are rounded once each, so rates may differ by that much and one unit.
    let rounding = 1_000_000_000_000 / FIRST_PRICE + 1 + 1;
    for minimum_fee in [0, USD / 100] {
        let mut f = Fixture::new(Setup::default());
        f.create_fee_config(9, 6, 5, minimum_fee);
        f.update_offer(Side::Buy, |c| c.fee = 9);
        f.fund(f.asset, f.ctx.user.pubkey(), 10_000_000 * USD);
        // The percentage reaches the minimum fee at 20 USD.
        let threshold = minimum_fee * 10_000 / 5;

        let mut sizes: Vec<u64> = vec![];
        let mut size = minimum_fee + 2;
        while size < 1_000_000 * USD {
            sizes.push(size);
            size += size / 3 + 1;
        }
        // Neighbours, also around the threshold.
        sizes.extend((0..5).map(|i| 1_234_567_890 + i));
        sizes.extend((0..5).map(|i| 20 * USD - 2 + i));
        sizes.sort_unstable();
        sizes.dedup();
        let outputs: Vec<u64> = sizes
            .iter()
            .map(|&size| f.assert_exact(Side::Buy, size))
            .collect();

        for (i, (&a, &out_a)) in sizes.iter().zip(&outputs).enumerate() {
            for (&b, &out_b) in sizes.iter().zip(&outputs).skip(i + 1) {
                assert!(out_b >= out_a, "{a} pays {out_a}, {b} pays {out_b}");
                // out_b / b <= out_a / a, up to rounding.
                if a >= threshold {
                    assert!(
                        out_b as u128 * a as u128 <= (out_a + rounding) as u128 * b as u128,
                        "rate improves from {a} to {b}"
                    );
                }
            }
        }
        // While the minimum fee binds, a larger trade spreads it and gets a better rate.
        if minimum_fee > 0 {
            let mut rate = |size| f.assert_exact(Side::Buy, size) as f64 / size as f64;
            let (one, two, twenty) = (rate(USD), rate(2 * USD), rate(20 * USD));
            assert!(one < two && two < twenty);
        }

        // A mint cap refuses everything above one size and nothing below it.
        f.set_mint_limits(0, 10_000 * ONYC);
        let venue = f.venue(Side::Buy);
        let refused: Vec<bool> = sizes
            .iter()
            .map(|&size| {
                let request = f.request(Side::Buy, size);
                venue
                    .quote_at(request, f.now())
                    .unwrap()
                    .not_enough_liquidity
            })
            .collect();
        assert!(refused.is_sorted() && !refused[0] && refused[sizes.len() - 1]);
    }
}
