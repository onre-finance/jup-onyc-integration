# OnRe Titan Integration

Titan integration primitives for OnRe's ONyc/USDG liquidity layer.

## Overview

This crate builds the v5 instructions Titan needs to route users in both
directions: USDG → ONyc through the Prop AMM buy path and ONyc -> USDG
through the atomic Prop AMM sell path.

It also supports the modular `take_offer` of program V6 (`OnreV6Venue`), which runs
next to the v5 instructions and will replace them. See [V6 flow](#v6-flow-take_offer)
and [What a partner needs to switch to V6](#what-a-partner-needs-to-switch-to-v6). V6
is not live until OnRe upgrades the program and publishes the offer addresses.

The local `TradingVenue` interface is an integration scaffold, not Titan's
published production trait. The final adapter still needs to connect Titan's
quote simulator/return-data boundary to the state deserialization and parameter
extraction in `prop_amm.rs`.

## Features

- **Bidirectional primitives**: USDG → ONyc minting and atomic ONyc → USDG sells
- **Time-based pricing**: APR-based daily-compounded interval pricing model
- **Liquidity-aware sells**: Quotes reflect redemption-vault liquidity, dampening curves, and Prop AMM controls
- **Protected execution**: Sells recompute on chain and enforce `minimum_out`
- **Prop AMM buy/sell**: Uses `open_swap_buy` and `open_swap_sell`

## Key Components

### OnreVenue

Main struct implementing the Titan integration:

```rust
use onre_titan::OnreVenue;
use onre_titan::trading_venue::{FromAccount, QuoteRequest, SwapType};

// Load from offer account
let venue = OnreVenue::from_account(&offer_pubkey, &account)?;

// Update state from cache
venue.update_state(&cache).await?;

// Get quote
let quote = venue.quote(QuoteRequest {
    input_mint: usdg_mint,
    output_mint: onyc_mint,
    amount: 100_000_000, // 100 USDG
    swap_type: SwapType::ExactIn,
})?;

// Generate swap instruction
let ix = venue.generate_swap_instruction_v2(request, user_pubkey)?;
```

## Pricing Model

OnRe uses APR-based daily-compounded pricing with discrete interval snapping:

```
Step snapping:
  interval = floor((current_time - base_time) / price_fix_duration)
  step_end_time = (interval + 1) * price_fix_duration

Daily-compounded price at step_end_time:
  daily_factor = 1 + apr / (APR_SCALE * 365)
  full_day_price = base_price * daily_factor ^ floor(elapsed / 86400)
  price = full_day_price + daily_delta * (elapsed % 86400) / 86400
```

Where `daily_delta = next_day_price - full_day_price` provides linear
interpolation for sub-day precision.

### APR Scale

- `APR_SCALE = 1,000,000` represents 100%
- 1% APR = 10,000
- 5% APR = 50,000
- 36.5% APR = 365,000

## `onre-pricing` crate

The workspace includes `onre-pricing` (`crates/onre-pricing`), a zero-dependency
`#![no_std]` pricing math library (v0.2.0, Rust 1.87+).

v0.2.0 keeps the sell and buy quotes of v0.1.0 for the legacy instructions
(`open_swap_buy`, `open_swap_sell`), whose volume epochs are anchored to trades, for
every configuration the program accepts. It differs only on a dust-sized sell whose
utilization rounds to zero: with a zero curve exponent the peg haircut now applies,
and an invalid curve or cadence configuration is now an error, as on-chain. It
adds `onre_pricing::hard_wall`, the building blocks the on-chain program calls, with
the fixed-boundary epochs of the modular Prop AMM (`take_offer`): there an ended
epoch's net decays from the scheduled boundary instead of counting in full until the
next trade. The two rules agree inside the stored epoch and once it has expired.

| Module | Purpose |
|--------|---------|
| `buy` | Buy-side amount calculation (`calculate_amount_out`) |
| `sell` | Sell-side amount calculation with liquidity dampening and hard wall mechanics |
| `pricing` | Vector selection, step price calculation, daily-compounded price growth, fee math |
| `types` | `PriceVector`, `DampeningState`, `LiquidityParams` |
| `hard_wall` | Public hard-wall building blocks: effective volume with fixed epoch boundaries, wall position, curve and cadence haircuts, cadence start shift |
| `modular` | Program V6 `take_offer` quote: input fee, NAV conversion, TVL target, curve and cadence for both directions, BUFFER accrual |
| `hard_wall_math` (private) | Dynamic wall position, redemption haircut, Q40 fixed-point exponentiation |
| `constants` | `APR_SCALE`, `PRICE_DECIMALS`, `MAX_VECTORS`, `MAX_BASIS_POINTS`, `SECONDS_IN_DAY` |
| `error` | `PricingError` enum |

`cadence_start_shift_scaled` and `cadence_haircut_shifted_scaled` were added after
the `onre-pricing-v0.2.0` tag and require revision `afab159` or later.

Used by `onre-titan` for both buy quotes (`onre_pricing::buy::calculate_amount_out`)
and sell quotes (`onre_pricing::sell::calculate_amount_out`).

## Program Info

| Property | Value |
|----------|-------|
| Program ID | `onreuGhHHgVzMWSkj2oQDLDtvvGvoepBPkqyaubFcwe` |
| Legacy mint (deprecated) | `take_offer_permissionless` `[37, 190, 224, 77, 197, 39, 203, 230]` |
| Buy (v5) | `open_swap_buy` `[143, 202, 194, 184, 129, 189, 219, 139]` |
| Sell (v5) | `open_swap_sell` `[93, 206, 188, 72, 45, 138, 181, 71]` |
| Buy and sell (V6) | `take_offer` `[128, 156, 242, 207, 237, 192, 103, 240]` |

## v5 Flows

### Buy ONyc (`open_swap_buy`)

`OnreVenue::generate_swap_instruction_v2` builds the v5 Prop AMM buy
instruction with a 34-account list: offer and pair state PDAs, redemption offer,
state, vault authorities, offer/redemption vault ATAs, mint accounts, user ATAs,
Prop AMM proceeds and buy-fee configurable vaults, permissionless authority + ATAs,
mint authority, buffer accrual accounts (buffer state, reserve/management/performance
fee vault ATAs), `market_stats`, circulating-supply excluded balance PDA, and
`state.main_offer`.

Instruction data: `discriminator(8) + amount(u64) + minimum_out(u64)` = 24 bytes.

### Sell ONyc (`open_swap_sell`)

Sell instructions are generated by the same `generate_swap_instruction_v2` method
when the input mint is ONyc and the output mint is the asset (USDG). The sell
path builds a 31-account instruction using Prop AMM proceeds and sell-fee vaults
instead of buy-fee vaults, and includes the offer vault ONyc ATA as a trailing
read-only account.

Titan's quote simulator handles the on-chain quote side. Off-chain,
`OnreVenue::quote()` provides quotes via `onre_pricing::sell::calculate_amount_out`,
which factors in redemption-vault liquidity, dampening curves, and hard wall
mechanics.

Never replace the quote's `minimum_out` with zero. Execution recalculates
price, liquidity and fees on chain, and reverts if the protected output
cannot be met.

### Async redemption (separate from router swaps)

The async redemption flow is protocol-side and not exposed as instruction
builders through this crate. The crate provides:

- `RedemptionOffer::load` — deserializes the redemption offer account
- `RedemptionOffer::is_disabled` — checks the v5 disabled flag

The redemption offer feeds sell-side pricing parameters:
`fee_basis_points_prop_amm_sell` (the sell fee rate) and `vault_target_bps`
(the liquidity cap target for the redemption vault).

Async redemption locks ONyc and waits for protocol-side fulfillment. It is
not an atomic swap and must not be exposed as Titan's sell route.

### Emergency states

`OnreVenue::status()` reports `Active | KillSwitchActive | OfferDisabled`;
`quote()` returns `not_enough_liquidity` for both emergency states. On-chain
failures classify via `classify_program_error` (6024 kill switch, 6112 offer
disabled, 6113 redemption offer disabled, 6025 permissionless not allowed)
so integrators can surface them as expected states instead of generic errors.

## V6 flow (`take_offer`)

Program V6 replaces the pair-level v5 instructions with one instruction for both
directions. Each direction is an on-chain `OfferConfig` that references a Pricer, a
Quoter with its pressure state, a FeeConfig and vaults. OnRe can replace any of these
without changing the offer's address.

```rust
use onre_titan::OnreV6Venue;
use onre_titan::trading_venue::FromAccount;

// The two OfferConfig addresses come from OnRe.
let mut venue = OnreV6Venue::from_account(&buy_offer, &buy_account)?;
venue.add_offer(&sell_offer, &sell_account)?;
venue.update_state(&cache).await?;

let quote = venue.quote(request.clone())?;
// Apply your slippage to the quote, and expire the transaction in 60 seconds.
let ix = venue.generate_swap_instruction(request, user, minimum_amount_out, now + 60)?;
```

`OnreVenue` (v5) is unchanged. Create both venues to route through both systems. Each
has its own pressure, and its own liquidity unless OnRe selects a legacy vault, such as
the v5 redemption vault, as the V6 custody. Both then draw on the same balance.

### Instruction

Data is 33 bytes: `discriminator(8) + gross_input_amount(u64) + minimum_amount_out(u64)
+ deadline(u64) + approval_message(0)`.

- **`minimum_amount_out`** is checked against the exact amount the user receives. The
  builder rejects zero.
- **`deadline`** is a unix time in seconds, compared with the cluster clock. The swap
  still executes in that second and fails with `Expired` (6007) after it. `u64::MAX`
  disables it.
- **`approval_message`** is always `None`. Only permissioned offers use approvals, and
  a permissionless offer rejects one (6145). No Ed25519 instruction is needed, so the
  swap also works through CPI. The venue refuses permissioned, whitelisted and worker
  offers with `PermissionlessNotAllowed`.

There are always 44 accounts and no remaining accounts. `user` (30) is the only signer.
It is writable because it pays rent for any missing token account, including OnRe's
own on first use. `W` marks writable accounts; an omitted account is the read-only
program ID.

| # | Account | |
|---|---------|---|
| 1-7 | `offer_config`, `managed_token`, `pricer`, `quoter`, `fee_config`, `proceeds_vault`, `fee_vault` | |
| 8-9 | `token_in_mint`, `token_out_mint` | W |
| 10-11 | `user_token_in`, `user_token_out` | W |
| 12 | `proceeds_token_in`: buys only, omitted for sells | W |
| 13 | `fee_token_in` | W |
| 14-15 | `mint_authority`, `state` | |
| 16 | `buffer_state` (per mint) | W |
| 17 | `buffer_pricer`: the canonical USD Pricer | |
| 18-19 | `market_stats`, `legacy_market_stats` | W |
| 20 | `supply_exclusions` | |
| 21-23 | per-mint BUFFER reserve, management and performance ATAs | W |
| 24 | `mint_multisig`: omitted unless configured | |
| 25-28 | `legacy_buffer_state` and its reserve, management and performance ATAs | W |
| 29 | `instructions_sysvar` | |
| 30 | `user` | W, signer |
| 31-34 | input token program, output token program, ATA program, system program | |
| 35 | `prop_amm_state` | W |
| 36-37 | `source_vault`, `source_token_out` (W): sells, and buys paid from inventory | |
| 38-39 | `destination_vault`, `destination_token_in` (W): buys, and sells kept in custody | |
| 40-41 | `haircut_vault`, `haircut_token_in` (W): sells without a destination | |
| 42 | `permissionless_authority` | |
| 43-44 | `permissionless_token_in`, `permissionless_token_out` | W |

### Quotes

`quote()` prices with the local clock, `quote_at()` with a time you supply, such as the
cluster clock. The result equals the on-chain output to the last unit if the swap executes
at that cluster time and nothing changed the watched accounts since the last update.

- The payout also moves between price steps, because the pressure of the
  previous epoch decays. A local clock ahead of the chain can therefore quote too much.
  The largest change measured in one second was 0.001%, or 8,023 units on a 1,000 ONyc
  sell, just after an epoch with heavy selling ended. `minimum_amount_out` protects the
  user, so leave some slippage below the quote.
- A time before the start of the volume epoch or the last BUFFER accrual is moved forward
  to it, since the cluster clock has already passed both. A swap that did execute before
  the last accrual would fail with 6125 (`InvalidTimestamp`).

- `not_enough_liquidity` is set when the direction is not `Active`, and when the amount
  exceeds the vault, the point where the haircut reaches 100%, or OnRe's mint caps.
- A positive amount that quotes zero without the flag is too small to pay out, since
  fees have a minimum. Sending it fails.

### Emergency states

`status(&input_mint, &output_mint)` returns a `ModularStatus` for that direction: kill
switch, a disabled offer, managed token, Pricer, Quoter or FeeConfig, a paused
Token-2022 mint, a frozen vault account, or a setup the program would reject. Only
`Active` is quotable. `classify_modular_program_error` maps on-chain failures to a
`ModularFailure`. For `StaleAccounts`, refresh the venue, check `status()` again and
rebuild the instruction only if it is `Active`: a disabled canonical Pricer also fails
with 6140 (`StaleAccounts`), and rebuilding does not help then. `classify_program_error`
keeps its v5 meaning.

The venue watches only the vault accounts that determine the quote. It cannot see a
frozen account of the user, or of OnRe's fee, proceeds, haircut, intermediary or
sell-destination vaults. Such a swap still quotes and then fails on chain with the token
program's error 17 (`AccountFrozen`), which is not an OnRe code. A mint paused after the
last refresh fails with 67 (`MintPaused`).

## What a partner needs to switch to V6

1. **Offer addresses.** Get the buy and sell `OfferConfig` addresses from OnRe. Their
   instance IDs are OnRe's choice, so they cannot be derived from the mints alone.
2. **Instruction.** Use `OnreV6Venue` and `take_offer` for both directions, with a
   minimum output and a deadline.
3. **Accounts to watch.** Subscribe to `get_required_pubkeys_for_update()` and call
   `update_state` when any of them changes. Ask for the keys again after every update:
   if OnRe replaced a component that the cache does not hold, the update fails with
   `NoAccountFound` once and the new keys are then listed. A failed update never leaves
   older data in use: directions it could not load return `NotInitialized`. The list
   includes the Clock sysvar, which tells whether a removed Token-2022 transfer fee has
   stopped applying. It changes every slot and need not trigger an update by itself; a
   missing or old value only keeps such a mint disabled for longer.
4. **Lookup table.** A versioned transaction with an address lookup table is required.
   The swap alone is about 1,400 bytes without one, above the 1,232-byte limit, and
   about 360 bytes with every account except the user in a table. Only the user's two
   token accounts change per user; the rest can be in one static table per direction.
   The tests use up to 40 account locks (of 64).
5. **Compute.** Set a limit of 500,000 units for the swap. Measured over 480 test
   setups, a swap used 156,000 to 259,000 units once its token accounts existed, and
   223,000 to 386,000 when it had to create them, such as for a first-time user. The
   cost varies with the mints, since it includes address derivations.
6. **Quote differences from v5.**
   - Buys now take the curve and cadence haircut too, so large or repeated buys get a
     worse price than NAV. In v5 only sells did.
   - Buys need asset liquidity: the net input may not exceed the balance of the
     offer's destination vault, and an empty vault stops buys.
   - Volume epochs have fixed boundaries and are tracked per direction.
   - Fees are the larger of a percentage and a minimum, in the input token.
   - v5 and V6 prices can differ while both are live.
7. **OnRe's switch from the legacy BUFFER** needs nothing from you: the instruction
   always carries both account sets, and `update_state` follows the change. If OnRe
   later mints ONyc through a multisig, there is a gap: the venue passes
   `mint_multisig` only once it is configured on chain, so a swap built before that
   change and landing after it fails with 6147 (`StaleAccounts`) until the venue
   refreshes. This deviates from steps 12 and 28 of OnRe's transition checklist, which
   want clients to pass the multisig in advance. OnRe has yet to decide on it.

Before the route is live, OnRe must upgrade the program, register ONyc with its Pricer,
supply exclusions and market stats, make the program the mint authority, create
permissionless instant Prop AMM offers for both directions, enable them and fund the
liquidity vault. `ModularStatus::Active` and a nonzero quote in both directions confirm
most of this; finish with a small swap each way.

## Fees and liquidity

- The OnRe contract charges 20 bps for the RFQ liquidity layer.
- Titan adds 5 bps at the router/partner layer, for 25 bps total to the user.
- Partner-fee accounting is router-side; this crate does not invent an
  asset-specific Titan fee instruction.
- A deployed program is not the same as an active route. Routing must remain
  disabled until the ONyc/USDG pair is enabled and the redemption vault is
  funded. Planned initial liquidity is approximately 40 million USDG.

## Testing

Run tests:

```bash
cargo test
```

The LiteSVM integration tests run against a locally built onre-sol program:

| Tests | onre-sol build |
|-------|----------------|
| `tests/v6_integration.rs` | The program V6 line, currently branch `fix/program-v6-ottersec`. `master` does not work: its `take_offer` is a different, older instruction |
| `tests/v5_integration.rs` | The same build, or `master` |

Build once from the V6 branch to run everything:

```bash
cd ../onre-sol && git checkout fix/program-v6-ottersec && anchor build
```

On a machine with several `rustup` installations, `anchor build` can fail on the
toolchain name; put `~/.cargo/bin` first in `PATH`.

The binary is loaded from `../onre-sol/target/deploy/onreapp.so` by default;
override with `ONREAPP_SO_PATH`. LiteSVM 0.18 loads both SBPF v3 (current builds)
and SBPF v0 (the mainnet v5 binary). The adapter uses the Solana 4 crates of
Titan's integration template (Rust 1.89+); the tests need Rust 1.97.1+ for LiteSVM.

## Titan Requirements

The current scaffold covers these known Titan requirements:

- ✅ Zero-input quote handling (required for boundary search)
- ✅ Strict sell return-data origin, length and request binding
- ✅ Exact v5 instruction discriminators and account ordering
- ✅ Returns `QuoteResult` with `not_enough_liquidity` flag
- ✅ Generates Prop AMM buy (`open_swap_buy`) and sell (`open_swap_sell`) instructions

Still required before production enablement: wire Titan's real adapter to its
simulation/return-data API, run the same suite against the funded deployment,
and confirm the 5 bps partner accounting path end to end.

## License

MIT
