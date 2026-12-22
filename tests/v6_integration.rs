//! Program V6 `take_offer` through `OnreV6Venue`, against the locally built onre-sol
//! program (see `v5_integration.rs` for how the binary is found).

#[allow(dead_code)]
mod v5_common;
mod v6_common;

use onre_titan::constants::*;
use onre_titan::errors::{ModularFailure, OnreError};
use onre_titan::trading_venue::{AccountsCache, SwapType};
use onre_titan::v6::ModularStatus;
use solana_account::Account;
use solana_pubkey::Pubkey;
use solana_sdk::message::Message;
use solana_sdk::signer::Signer;

use v5_common::{pda, SnapshotCache};
use v6_common::*;

/// Compute limit the README recommends
const RECOMMENDED_COMPUTE_UNITS: u64 = 500_000;

/// Buys and sells of several sizes while pressure, cadence, epochs, daily price steps
/// and BUFFER accrual all move.
fn assert_parity(f: &mut V6) {
    for round in 0..3 {
        for amount in [USD, 1_234_567_891, 5_000 * USD] {
            f.assert_exact(Side::Buy, amount);
            f.advance(601);
        }
        for amount in [ONYC, 512_345_678_901, 2_500 * ONYC] {
            f.assert_exact(Side::Sell, amount);
            f.advance(601);
        }
        // On top of that pressure these may lose their whole output to the haircut,
        // or exceed what earlier rounds left in the vault; quote and program must agree either way.
        for amount in [6_000 * ONYC, 9_000 * ONYC] {
            if f.quote(Side::Sell, amount).not_enough_liquidity {
                let refused = f.swap(Side::Sell, amount, 1);
                assert!(
                    matches!(
                        refused,
                        Err(ModularFailure::AmountNotTradable
                            | ModularFailure::InsufficientLiquidity)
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
    let mut f = V6::new(Setup::default());
    assert_parity(&mut f);
    // The legacy BUFFER minted, so accrual did run without affecting the quotes.
    let reserve = pda(&[b"reserve_vault_authority"]);
    assert!(f.balance(reserve, f.onyc()) > 0);
    // Buys refilled the vault and the sell haircut was retained.
    assert!(f.balance(vault(4, 0), f.onyc()) > 0);
}

#[test]
fn quotes_equal_onchain_output_after_the_buffer_switch_and_cadence_shift() {
    let mut f = V6::new(Setup {
        asset_2022: true,
        ..Setup::default()
    });
    f.set_cadence_u0_max(1_000);
    f.assert_exact(Side::Buy, 1_000 * USD);
    let mut venue = f.venue();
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
fn quotes_equal_onchain_output_with_a_mint_multisig() {
    let mut f = V6::new(Setup::default());
    f.switch_buffer();
    let direct = f.swap_ix(Side::Buy, 100 * USD, 1);
    let multisig = f.enable_mint_multisig();
    // Built before the change; refreshing the venue is enough to follow it.
    let direct = f.execute(Side::Buy, direct);
    assert_eq!(direct, Err(ModularFailure::StaleAccounts));
    assert_eq!(
        f.swap_ix(Side::Buy, 100 * USD, 1).accounts[23].pubkey,
        multisig
    );
    f.advance(3_600);
    f.assert_exact(Side::Buy, 1_000 * USD);
    f.assert_exact(Side::Sell, 1_000 * ONYC);
}

#[test]
fn quotes_equal_onchain_output_with_onyc_inventory() {
    let mut f = V6::new(Setup {
        onyc_inventory: Some(10_000 * ONYC),
        ..Setup::default()
    });
    f.assert_exact(Side::Buy, 2_000 * USD);
    f.assert_exact(Side::Sell, 1_000 * ONYC);

    // Buys stop at the inventory instead of minting.
    let mut f = V6::new(Setup {
        onyc_inventory: Some(1_000 * ONYC),
        ..Setup::default()
    });
    f.assert_exact(Side::Buy, 1_000 * USD);
    assert!(f.quote(Side::Buy, 1_000 * USD).not_enough_liquidity);
    assert_eq!(
        f.swap(Side::Buy, 1_000 * USD, 1),
        Err(ModularFailure::InsufficientLiquidity)
    );
}

#[test]
fn sells_are_quotable_up_to_the_last_unit_of_liquidity() {
    // No TVL target and a flatter wall, so the haircut stays below 100%.
    let mut f = V6::new(Setup {
        refill_target_bps: 0,
        hard_wall_target_bps: 0,
        wall_sensitivity: 10_000,
        ..Setup::default()
    });
    // The largest sell whose NAV value the vault covers.
    let (mut fits, mut exceeds) = (ONYC, 100_000 * ONYC);
    while exceeds - fits > 1 {
        let middle = fits + (exceeds - fits) / 2;
        if f.venue()
            .quote_at(f.request(Side::Sell, middle), f.now())
            .unwrap()
            .not_enough_liquidity
        {
            exceeds = middle;
        } else {
            fits = middle;
        }
    }
    assert!(fits > 19_000 * ONYC);
    assert_eq!(
        f.swap(Side::Sell, exceeds, 1),
        Err(ModularFailure::InsufficientLiquidity)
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
        let mut f = V6::new(Setup::default());
        let out = f.assert_exact(Side::Sell, amount * ONYC);
        let paid_bps = out * 1_000 * 10_000 / (amount * ONYC / 1_000 * 1_050);
        assert!(paid_bps < previous, "{amount}: {paid_bps} bps");
        previous = paid_bps;
    }
    assert!(previous < 2_000);
}

#[test]
fn untradable_amounts_are_not_offered() {
    let mut f = V6::new(Setup::default());
    // Within the vault balance, but so far past the wall that the haircut is 100%.
    let quote = f.quote(Side::Sell, 19_000 * ONYC);
    assert!(quote.not_enough_liquidity);
    assert_eq!(
        f.swap(Side::Sell, 19_000 * ONYC, 1),
        Err(ModularFailure::AmountNotTradable)
    );
    // Below the minimum fee: too small rather than too large.
    for (side, amount) in [(Side::Buy, USD / 100), (Side::Sell, ONYC / 50)] {
        let quote = f.quote(side, amount);
        assert_eq!(
            (quote.expected_output, quote.not_enough_liquidity),
            (0, false)
        );
        assert_eq!(
            f.swap(side, amount, 1),
            Err(ModularFailure::AmountNotTradable)
        );
        f.assert_exact(side, amount * 2);
        let zero = f.quote(side, 0);
        assert_eq!(
            (zero.expected_output, zero.not_enough_liquidity),
            (0, false)
        );
    }
}

#[test]
fn mint_caps_include_the_buffer_accrual() {
    let mut f = V6::new(Setup::default());
    f.assert_exact(Side::Buy, USD); // settles the BUFFER
    f.advance(DAY / 2);
    let out = f.quote(Side::Buy, 1_000 * USD).expected_output;

    // Leaves room for the output but not for the accrual before it.
    f.set_mint_limits(f.onyc_supply() + out, 0);
    assert!(f.quote(Side::Buy, 1_000 * USD).not_enough_liquidity);
    assert_eq!(
        f.swap(Side::Buy, 1_000 * USD, 1),
        Err(ModularFailure::MintLimitExceeded)
    );

    f.set_mint_limits(0, out - 1);
    assert!(f.quote(Side::Buy, 1_000 * USD).not_enough_liquidity);
    assert_eq!(
        f.swap(Side::Buy, 1_000 * USD, 1),
        Err(ModularFailure::MintLimitExceeded)
    );
    f.set_mint_limits(0, out);
    f.assert_exact(Side::Buy, 1_000 * USD);

    // A cap below the accrual alone blocks even a sell, which mints nothing itself.
    f.advance(DAY / 2);
    f.set_mint_limits(0, 1);
    assert!(f.quote(Side::Sell, ONYC).not_enough_liquidity);
    assert_eq!(
        f.swap(Side::Sell, ONYC, 1),
        Err(ModularFailure::MintLimitExceeded)
    );
}

#[test]
fn deadline_is_inclusive_and_enforced() {
    let mut f = V6::new(Setup::default());
    let ix = |f: &V6, deadline| {
        f.venue()
            .generate_swap_instruction(
                f.request(Side::Buy, 10 * USD),
                f.ctx.user.pubkey(),
                1,
                deadline,
            )
            .unwrap()
    };
    let (late, exact) = (ix(&f, f.now() - 1), ix(&f, f.now()));
    assert_eq!(f.execute(Side::Buy, late), Err(ModularFailure::Expired));
    assert!(f.execute(Side::Buy, exact).is_ok());
}

#[test]
fn emergency_states_are_not_quotable_and_classified() {
    let mut f = V6::new(Setup::default());
    let disabled = ModularFailure::ConfigurationDisabled;
    let cases = |f: &V6, side| {
        [
            (
                "set_offer_config_enabled",
                f.offer(side),
                ModularStatus::OfferDisabled,
                disabled,
            ),
            (
                "set_managed_token_enabled",
                f.managed_token(),
                ModularStatus::ManagedTokenDisabled,
                disabled,
            ),
            (
                "set_pricer_enabled",
                f.pricer(),
                ModularStatus::PricerDisabled,
                disabled,
            ),
            (
                "set_quoter_enabled",
                f.quoter(),
                ModularStatus::QuoterDisabled,
                disabled,
            ),
            (
                "set_fee_config_enabled",
                V6::fee_config_of(side),
                ModularStatus::FeeConfigDisabled,
                disabled,
            ),
            (
                "set_kill_switch",
                Pubkey::default(),
                ModularStatus::KillSwitchActive,
                ModularFailure::KillSwitchActivated,
            ),
        ]
    };
    for side in [Side::Buy, Side::Sell] {
        for (instruction, component, status, failure) in cases(&f, side) {
            let toggle = |f: &mut V6, enabled: bool| {
                if status == ModularStatus::KillSwitchActive {
                    f.set_kill_switch(!enabled);
                } else {
                    f.set_enabled(instruction, component, enabled);
                }
            };
            toggle(&mut f, false);
            let (input, output) = f.mints(side);
            assert_eq!(f.venue().status(&input, &output).unwrap(), status);
            let quote = f.quote(side, 10 * ONYC / 1_000);
            assert!(quote.not_enough_liquidity && quote.expected_output == 0);
            assert_eq!(f.swap(side, 100 * USD, 1), Err(failure), "{instruction}");

            toggle(&mut f, true);
            assert_eq!(
                f.venue().status(&input, &output).unwrap(),
                ModularStatus::Active
            );
        }
        f.assert_exact(side, 100 * ONYC / 10);
    }

    // One direction's offer does not stop the other.
    f.set_enabled("set_offer_config_enabled", f.offer(Side::Buy), false);
    f.assert_exact(Side::Sell, 10 * ONYC);
}

#[test]
fn a_transfer_fee_stops_routing_before_it_takes_effect() {
    let mut f = V6::new(Setup {
        asset_2022: true,
        ..Setup::default()
    });
    f.set_asset_transfer_fee(10);
    for side in [Side::Buy, Side::Sell] {
        let (input, output) = f.mints(side);
        assert_eq!(
            f.venue().status(&input, &output).unwrap(),
            ModularStatus::TransferFeeUnsupported
        );
        assert!(f.quote(side, 10 * ONYC).not_enough_liquidity);
    }
}

#[test]
fn replaced_components_are_reported_as_stale_then_followed() {
    let mut f = V6::new(Setup::default());
    let mut venue = f.venue();
    let stale = f.swap_ix(Side::Buy, 100 * USD, 1);
    f.create_fee_config(9, 6, 200, 0);
    f.set_offer_fee(Side::Buy, 9);
    assert_eq!(
        f.execute(Side::Buy, stale),
        Err(ModularFailure::StaleAccounts)
    );

    // The cache only holds the old keys: the refresh fails, then asks for the new one.
    let old_keys = venue.get_required_pubkeys_for_update();
    assert!(matches!(
        f.refresh(&mut venue),
        Err(OnreError::NoAccountFound(_))
    ));
    assert_ne!(venue.get_required_pubkeys_for_update(), old_keys);
    assert!(!venue.initialized());
    f.refresh(&mut venue).unwrap();
    assert!(venue.initialized());
    let quoted = venue
        .quote_at(f.request(Side::Buy, 100 * USD), f.now())
        .unwrap()
        .expected_output;
    assert_eq!(f.assert_exact(Side::Buy, 100 * USD), quoted);
}

#[test]
fn accounts_match_the_idl_order_and_flags() {
    let mut f = V6::new(Setup {
        asset_2022: true,
        ..Setup::default()
    });
    let user = f.ctx.user.pubkey();
    let onyc = f.onyc();
    let permissionless = pda(&[b"permissionless-1"]);
    let none = ONRE_PROGRAM_ID;
    for side in [Side::Buy, Side::Sell] {
        let (input, output) = f.mints(side);
        let (input_program, output_program) = match side {
            Side::Buy => (TOKEN_22_PROGRAM, TOKEN_PROGRAM),
            Side::Sell => (TOKEN_PROGRAM, TOKEN_22_PROGRAM),
        };
        let buy = matches!(side, Side::Buy);
        let (fee, proceeds, haircut) = (vault(0, 0), vault(1, 0), vault(4, 0));
        let liquidity = liquidity_vault();
        let onyc_ata = |seeds: &[&[u8]]| f.ata(pda(seeds), onyc);
        // (address, writable), in the order of `take_offer` in the onre-sol IDL.
        let expected = [
            (f.offer(side), false),
            (f.managed_token(), false),
            (f.pricer(), false),
            (f.quoter(), false),
            (V6::fee_config_of(side), false),
            (proceeds, false),
            (fee, false),
            (input, true),
            (output, true),
            (f.ata(user, input), true),
            (f.ata(user, output), true),
            if buy {
                (f.ata(proceeds, input), true)
            } else {
                (none, false)
            },
            (f.ata(fee, input), true),
            (pda(&[b"mint_authority"]), false),
            (pda(&[b"state"]), false),
            (f.managed_buffer(), true),
            (f.pricer(), false),
            (pda(&[b"market_stats"]), true),
            (pda(&[b"market_stats"]), true),
            (f.supply_exclusions(), false),
            (onyc_ata(&[b"buffer_reserve", onyc.as_ref()]), true),
            (onyc_ata(&[b"buffer_management", onyc.as_ref()]), true),
            (onyc_ata(&[b"buffer_performance", onyc.as_ref()]), true),
            (none, false), // no mint multisig
            (pda(&[b"buffer_state"]), true),
            (onyc_ata(&[b"reserve_vault_authority"]), true),
            (onyc_ata(&[b"configurable_vault", b"management_fee"]), true),
            (onyc_ata(&[b"configurable_vault", b"performance_fee"]), true),
            (SYSVAR_INSTRUCTIONS, false),
            (user, true),
            (input_program, false),
            (output_program, false),
            (ASSOCIATED_TOKEN_PROGRAM, false),
            (SYSTEM_PROGRAM, false),
            (prop_amm_state(), true),
            if buy {
                (none, false)
            } else {
                (liquidity, false)
            },
            if buy {
                (none, false)
            } else {
                (f.ata(liquidity, output), true)
            },
            if buy {
                (liquidity, false)
            } else {
                (none, false)
            },
            if buy {
                (f.ata(liquidity, input), true)
            } else {
                (none, false)
            },
            if buy { (none, false) } else { (haircut, false) },
            if buy {
                (none, false)
            } else {
                (f.ata(haircut, input), true)
            },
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
        let legacy = 1
            + 64
            + Message::new(std::slice::from_ref(&ix), Some(&user))
                .serialize()
                .len();
        assert!(legacy > 1_232);
        f.execute(side, ix).unwrap();
        println!(
            "{side:?}: {legacy} bytes without a lookup table, (bytes, accounts) {:?} with, {} CU",
            f.largest_tx, f.most_compute
        );
    }
}

#[test]
fn requests_and_offers_are_validated() {
    let f = V6::new(Setup::default());
    let venue = f.venue();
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
    let other = Pubkey::new_unique();
    let mut unknown = request.clone();
    unknown.output_mint = other;
    assert!(matches!(venue.quote(unknown), Err(OnreError::InvalidMint(mint)) if mint == other));
    assert!(matches!(
        f.unloaded_venue().quote(request.clone()),
        Err(OnreError::NotInitialized)
    ));
    // Same clock as the chain here, so the wall-clock quote is the on-chain one.
    assert_eq!(
        venue.quote(request.clone()).unwrap().expected_output,
        venue.quote_at(request, f.now()).unwrap().expected_output
    );

    // Permissioned (0) and whitelisted (2) offers, and worker execution (1), are not
    // routable; neither is the same direction twice.
    let account = f.ctx.svm.get_account(&f.buy_offer).unwrap();
    for (offset, value) in [(8 + 72, 0), (8 + 72, 2), (8 + 73, 1)] {
        let mut account = account.clone();
        account.data[offset] = value;
        assert!(matches!(
            <onre_titan::OnreV6Venue as onre_titan::trading_venue::FromAccount>::from_account(
                &f.buy_offer,
                &account
            ),
            Err(OnreError::PermissionlessNotAllowed)
        ));
    }
    assert!(f.venue().add_offer(&f.buy_offer, &account).is_err());
}

#[test]
fn legacy_and_modular_routes_run_side_by_side() {
    use solana_account::Account;
    let mut f = V6::new(Setup::default());
    f.ctx.setup_sell_side_defaults();
    let key = pda(&[b"configurable_vault", b"prop_amm_proceeds"]);
    assert!(f
        .ctx
        .svm
        .get_account(&key)
        .is_none_or(|a: Account| a.data.is_empty()));
    v5_common::create_configurable_vault(&mut f.ctx.svm, SEED_PROP_AMM_PROCEEDS_VAULT, 5);
    v5_common::create_configurable_vault(&mut f.ctx.svm, SEED_PROP_AMM_BUY_FEE_VAULT, 3);

    f.assert_exact(Side::Buy, 100 * USD);
    let v5 = f.ctx.load_venue();
    let request = f.request(Side::Buy, 100 * USD);
    let quote = v5.quote(request.clone()).unwrap();
    let user = f.ctx.user.insecure_clone();
    let before = f.balance(user.pubkey(), f.onyc());
    let ix = v5
        .generate_swap_instruction_v2(request, user.pubkey())
        .unwrap();
    f.ctx.send_ixs(&[ix], &[&user]).expect("open_swap_buy");
    assert_eq!(
        f.balance(user.pubkey(), f.onyc()) - before,
        quote.expected_output
    );
    f.assert_exact(Side::Buy, 100 * USD);
}

/// Both directions through `custody`, with ONyc minted and burned, then with ONyc held
/// in the same custody.
fn assert_parity_with_custody(name: &str, custody: Pubkey, prepare: impl FnOnce(&mut V6)) {
    let mut f = V6::new(Setup::default());
    prepare(&mut f);
    let (asset, onyc) = (f.asset, f.onyc());
    f.fund(asset, custody, 20_000 * USD);
    v5_common::create_token_account(&mut f.ctx.svm, &onyc, &custody, 5_000 * ONYC);
    let mut venue = f.venue();
    for onyc_vault in [None, Some(custody)] {
        for side in [Side::Buy, Side::Sell] {
            f.set_offer_custody(side, custody, onyc_vault);
        }
        // The new vault's keys are only listed once the changed offers were read.
        if f.refresh(&mut venue).is_err() {
            f.refresh(&mut venue)
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        }
        for (side, amount) in [
            (Side::Buy, 1_000 * USD),
            (Side::Sell, 700 * ONYC),
            (Side::Buy, 3_000 * USD),
            (Side::Sell, 5_000 * ONYC),
        ] {
            f.refresh(&mut venue).unwrap();
            let quote = venue.quote_at(f.request(side, amount), f.now()).unwrap();
            assert_eq!(
                f.assert_exact(side, amount),
                quote.expected_output,
                "{name} {side:?}"
            );
            f.advance(601);
        }
    }
}

#[test]
fn redemption_authority_custody_is_exact() {
    // A bare signing PDA: the program accepts it although no account exists.
    let custody = pda(&[b"redemption_offer_vault_authority"]);
    assert!(V6::new(Setup::default())
        .ctx
        .svm
        .get_account(&custody)
        .is_none());
    assert_parity_with_custody("redemption authority", custody, |_| {});
}

#[test]
fn configured_vault_custody_is_exact() {
    assert_parity_with_custody("modular liquidity", vault(2, 1), |_| {});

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
            v5_common::create_configurable_vault(&mut f.ctx.svm, seed_bytes, kind as u8);
        });
    }
}

#[test]
fn a_failed_refresh_leaves_no_direction_on_older_data() {
    let mut f = V6::new(Setup::default());
    let mut venue = f.venue();
    let (input, output) = f.mints(Side::Sell);
    let sell = f.request(Side::Sell, 100 * ONYC);
    assert!(
        venue
            .quote_at(sell.clone(), f.now())
            .unwrap()
            .expected_output
            > 0
    );

    // The cache lacks the buy offer's new FeeConfig, but it does have the kill switch.
    f.create_fee_config(9, 6, 200, 0);
    f.set_offer_fee(Side::Buy, 9);
    f.set_kill_switch(true);
    assert!(f.refresh(&mut venue).is_err());
    assert!(venue.quote_at(f.request(Side::Buy, USD), f.now()).is_err());
    // The sell offer loaded from this very refresh.
    assert_eq!(
        venue.status(&input, &output).unwrap(),
        ModularStatus::KillSwitchActive
    );
    assert!(
        venue
            .quote_at(sell.clone(), f.now())
            .unwrap()
            .not_enough_liquidity
    );

    // Nothing could be read: neither direction may keep quoting.
    f.set_kill_switch(false);
    f.refresh(&mut venue).unwrap();
    assert!(venue.initialized());
    let empty = v5_common::SnapshotCache::from_svm(&f.ctx.svm, &[]);
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(venue.update_state(&empty))
        .unwrap_err();
    for side in [Side::Buy, Side::Sell] {
        assert!(matches!(
            venue.quote_at(f.request(side, USD), f.now()),
            Err(OnreError::NotInitialized)
        ));
    }
}

#[test]
fn first_time_users_get_exact_quotes_within_the_compute_limit() {
    let mut most_compute = 0;
    for asset_2022 in [false, true] {
        for side in [Side::Buy, Side::Sell] {
            let mut f = V6::new(Setup {
                asset_2022,
                ..Setup::default()
            });
            // The first swap ever: neither the user's output account nor any of the
            // intermediary, fee, proceeds and haircut accounts exist.
            let (input, output) = f.mints(side);
            let user = f.ctx.user.pubkey();
            let permissionless = pda(&[b"permissionless-1"]);
            f.remove_token_account(user, output);
            for (owner, mint) in [
                (permissionless, input),
                (permissionless, output),
                (vault(0, 0), input),
                (vault(1, 0), input),
                (vault(4, 0), input),
            ] {
                f.remove_token_account(owner, mint);
            }
            let out = f.assert_exact(side, 1_000 * if output == f.onyc() { USD } else { ONYC });
            assert_eq!(f.balance(user, output), out);
            most_compute = most_compute.max(f.most_compute);
        }
    }
    println!("first-time swaps: up to {most_compute} CU");
    assert!(most_compute < RECOMMENDED_COMPUTE_UNITS);
}

#[test]
fn a_lagging_local_clock_does_not_change_the_quote() {
    // Without a BUFFER only the pressure epoch bounds the clock from below, with one
    // its last accrual does too.
    for buffer in [false, true] {
        let mut f = V6::new(Setup {
            buffer,
            ..Setup::default()
        });
        f.set_cadence_u0_max(1_000);
        for (side, amount) in [(Side::Buy, 10 * USD), (Side::Sell, 10 * ONYC)] {
            // The first epoch started this very second, when the state was created. The
            // cadence, which only exists inside an epoch, prices these small trades.
            for _ in 0..5 {
                f.assert_exact(side, amount);
            }
            let lagging = f
                .venue()
                .quote_at(f.request(side, amount), f.now() - 30)
                .unwrap()
                .expected_output;
            assert_eq!(f.assert_exact(side, amount), lagging, "{side:?} {buffer}");
        }
    }
}

/// OnRe's InvalidTimestamp
const INVALID_TIMESTAMP: u32 = 6_125;
/// Token program error codes, not OnRe's
const ACCOUNT_FROZEN: u32 = 17;
const MINT_PAUSED: u32 = 67;

#[test]
fn a_paused_asset_is_not_quotable() {
    let mut f = V6::new(Setup {
        asset_2022: true,
        ..Setup::default()
    });
    f.set_asset_paused(true);
    for side in [Side::Buy, Side::Sell] {
        let (input, output) = f.mints(side);
        let ix = f.swap_ix(side, 10 * ONYC, 1);
        assert_eq!(f.execute_raw(side, ix), Err(MINT_PAUSED));
        assert!(f.quote(side, 10 * ONYC).not_enough_liquidity);
        assert_eq!(
            f.venue().status(&input, &output).unwrap(),
            ModularStatus::TokenPaused
        );
    }
    f.set_asset_paused(false);
    f.assert_exact(Side::Buy, 100 * USD);
    f.assert_exact(Side::Sell, 100 * ONYC);
}

#[test]
fn a_frozen_vault_account_is_not_quotable() {
    // Below its refill target, so every buy also deposits into the asset vault.
    let mut f = V6::new(Setup {
        liquidity: 10_000 * USD,
        onyc_inventory: Some(5_000 * ONYC),
        ..Setup::default()
    });
    let (asset, onyc) = (f.asset, f.onyc());
    let inventory = vault(2, 1);
    let assert_blocked = |f: &mut V6, side, amount| {
        let (input, output) = f.mints(side);
        let ix = f.swap_ix(side, amount, 1);
        assert_eq!(f.execute_raw(side, ix), Err(ACCOUNT_FROZEN), "{side:?}");
        assert_eq!(
            f.venue().status(&input, &output).unwrap(),
            ModularStatus::VaultFrozen
        );
        assert!(f.quote(side, amount).not_enough_liquidity);
    };

    f.set_frozen(liquidity_vault(), asset, true);
    assert_blocked(&mut f, Side::Buy, 100 * USD);
    assert_blocked(&mut f, Side::Sell, 100 * ONYC);
    f.set_frozen(liquidity_vault(), asset, false);

    f.set_frozen(inventory, onyc, true);
    assert_blocked(&mut f, Side::Buy, 100 * USD);
    f.set_frozen(inventory, onyc, false);

    f.assert_exact(Side::Buy, 100 * USD);
    f.assert_exact(Side::Sell, 100 * ONYC);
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
    let mut f = V6::new(Setup::default());
    let mut venue = f.venue();
    let (input, output) = f.mints(Side::Buy);
    let fee = |instance: u64| pda(&[b"fee_config", &instance.to_le_bytes()]);
    let mut keys = venue.get_required_pubkeys_for_update();
    keys.extend([fee(9), fee(10)]);

    // First batch: a new FeeConfig on an enabled offer.
    f.create_fee_config(9, 6, 200, 0);
    f.create_fee_config(10, 6, 300, 0);
    f.set_offer_fee(Side::Buy, 9);
    let first = SnapshotCache::from_svm(&f.ctx.svm, &keys);
    // Second batch: that offer was meanwhile disabled and changed once more.
    f.set_offer_fee(Side::Buy, 10);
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
    assert_eq!(
        venue.status(&input, &output).unwrap(),
        ModularStatus::OfferDisabled
    );
    assert!(
        venue
            .quote_at(f.request(Side::Buy, 100 * USD), f.now())
            .unwrap()
            .not_enough_liquidity
    );
    assert_eq!(
        f.swap(Side::Buy, 100 * USD, 1),
        Err(ModularFailure::ConfigurationDisabled)
    );

    // The rest of the last batch counts too.
    f.set_enabled("set_offer_config_enabled", f.offer(Side::Buy), true);
    f.refresh(&mut venue).unwrap();
    let quote = venue
        .quote_at(f.request(Side::Buy, 100 * USD), f.now())
        .unwrap();
    assert_eq!(f.assert_exact(Side::Buy, 100 * USD), quote.expected_output);

    // An offer that keeps changing is not loaded from accounts it did not request.
    let mut snapshots = vec![];
    for fee in [9, 10, 9] {
        f.set_offer_fee(Side::Buy, fee);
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
    assert!(matches!(
        venue.status(&input, &output),
        Err(OnreError::NotInitialized)
    ));
    // The next refresh finds it settled.
    runtime.block_on(venue.update_state(&cache)).unwrap();
    f.assert_exact(Side::Buy, 100 * USD);
}

#[test]
fn a_retired_transfer_fee_allows_routing_once_it_is_out_of_effect() {
    let mut f = V6::new(Setup {
        asset_2022: true,
        ..Setup::default()
    });
    let assert_refused = |f: &V6| {
        for side in [Side::Buy, Side::Sell] {
            let (input, output) = f.mints(side);
            assert_eq!(
                f.venue().status(&input, &output).unwrap(),
                ModularStatus::TransferFeeUnsupported
            );
        }
    };
    // Token-2022 applies a change two epochs later.
    f.set_asset_transfer_fee(10);
    f.advance_epochs(2);
    assert_refused(&f);
    f.set_asset_transfer_fee_and_maximum(0, 0);
    f.advance_epochs(1);
    // The old fee still applies, on chain as well.
    assert_refused(&f);
    assert_eq!(
        f.swap(Side::Buy, 100 * USD, 1),
        Err(ModularFailure::TransferFeeNotSupported)
    );
    f.advance_epochs(1);
    f.assert_exact(Side::Buy, 100 * USD);
    f.assert_exact(Side::Sell, 100 * ONYC);
    // The program also rejects a zero rate with a nonzero maximum.
    f.set_asset_transfer_fee_and_maximum(0, 1);
    assert_refused(&f);
    f.advance_epochs(2);
    assert_refused(&f);
    assert_eq!(
        f.swap(Side::Buy, 100 * USD, 1),
        Err(ModularFailure::TransferFeeNotSupported)
    );
}

#[test]
fn a_separate_pricer_is_exact_across_epoch_and_step_boundaries() {
    const STEP: i64 = 5_000;
    let mut f = V6::new(Setup::default());
    // The pressure epoch and the canonical daily step both started in this second.
    let start = f.now() as i64;
    // Canonical: 1.05 at 10% a year in daily steps.
    f.use_separate_pricer(1_300_000_000, 900_000, STEP as u64);
    let both = |f: &mut V6| {
        f.assert_exact(Side::Buy, 300 * USD);
        f.assert_exact(Side::Sell, 900 * ONYC);
        f.assert_exact(Side::Sell, 700 * ONYC);
    };
    both(&mut f);
    // The offer Pricer's step, then the end of the epoch, then two epochs later.
    for boundary in [STEP, DAY, 3 * DAY] {
        f.advance(start + boundary - 1 - f.now() as i64);
        both(&mut f);
        let before = f.quote(Side::Sell, 900 * ONYC).expected_output;
        f.advance(1);
        assert_eq!(f.now() as i64, start + boundary);
        let at = f.quote(Side::Sell, 900 * ONYC).expected_output;
        assert_ne!(before, at, "{boundary}");
        both(&mut f);
    }

    // BUFFER accrual, which counts against the mint cap, uses the canonical APR.
    let supply = f.onyc_supply();
    f.advance(3_600);
    let accrual =
        onre_pricing::modular::gross_buffer_accrual(supply, 200_000, 100_000, 3_600).unwrap();
    f.set_mint_limits(0, accrual - 1);
    assert!(f.quote(Side::Sell, 10 * ONYC).not_enough_liquidity);
    assert_eq!(
        f.swap(Side::Sell, 10 * ONYC, 1),
        Err(ModularFailure::MintLimitExceeded)
    );
    f.set_mint_limits(0, accrual);
    f.assert_exact(Side::Sell, 10 * ONYC);
}

#[test]
fn a_disabled_canonical_pricer_is_reported_after_a_refresh() {
    let mut f = V6::new(Setup::default());
    f.use_separate_pricer(1_300_000_000, 900_000, 5_000);
    f.set_enabled("set_pricer_enabled", f.pricer(), false);
    for side in [Side::Buy, Side::Sell] {
        // The error reads as stale accounts, but a rebuilt swap fails the same way.
        assert_eq!(
            f.swap(side, 100 * USD, 1),
            Err(ModularFailure::StaleAccounts)
        );
        let (input, output) = f.mints(side);
        assert_eq!(
            f.venue().status(&input, &output).unwrap(),
            ModularStatus::PricerDisabled
        );
        assert!(f.quote(side, 100 * USD).not_enough_liquidity);
    }
}

#[test]
fn a_time_before_the_buffer_baseline_is_quoted_at_the_baseline_but_not_executable() {
    let mut f = V6::new(Setup::default());
    f.advance(3_600);
    f.assert_exact(Side::Buy, 100 * USD);
    let at_baseline = f.quote(Side::Buy, 100 * USD).expected_output;
    f.advance(-1);
    assert_eq!(f.quote(Side::Buy, 100 * USD).expected_output, at_baseline);
    let ix = f.swap_ix(Side::Buy, 100 * USD, 1);
    assert_eq!(f.execute_raw(Side::Buy, ix), Err(INVALID_TIMESTAMP));
}
