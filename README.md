# OnRe ONyc router integrations

Router integrations for OnRe's ONyc/USDG venue (the OnRe prop AMM). ONyc is OnRe's yield-bearing
token, priced by an APR-compounded schedule; the venue lets routers swap USDG -> ONyc through
`open_swap_buy` and ONyc -> USDG through `open_swap_sell`. Program id
`onreuGhHHgVzMWSkj2oQDLDtvvGvoepBPkqyaubFcwe` (mainnet); the code builds the v5 instructions.

| Crate | Purpose |
|-------|---------|
| `crates/onre-pricing` | Pure `no_std` pricing math shared by all adapters |
| `crates/onre-jupiter` | Jupiter `Amm` implementation, parity-tested with `jupiter-amm-test-kit` |
| `.` (`onre-titan`) | Titan `TradingVenue` integration |

## Program info

| Property | Value |
|----------|-------|
| Program ID | `onreuGhHHgVzMWSkj2oQDLDtvvGvoepBPkqyaubFcwe` |
| Legacy mint (deprecated) | `take_offer_permissionless` `[37, 190, 224, 77, 197, 39, 203, 230]` |
| Buy (v5) | `open_swap_buy` `[143, 202, 194, 184, 129, 189, 219, 139]` |
| Sell (v5) | `open_swap_sell` `[93, 206, 188, 72, 45, 138, 181, 71]` |

Buy instruction data: `discriminator(8) + amount(u64) + minimum_out(u64)` = 24 bytes.

## Jupiter integration (`crates/onre-jupiter`)

`crates/onre-jupiter` implements Jupiter's `Amm` trait (`jupiter-amm-interface` 0.7) for the
mainnet ONyc/USDG venue, reusing `onre-pricing` for all math. The pool key is the ONyc/USDG
offer (`8w1BAUUn6RbAtU3BuCUNXzHR7cxNyNga9pJLQYgpXJU`); it targets the program as deployed
today (v5 `open_swap_buy` / `open_swap_sell`) and returns `Swap::Placeholder` with a
direction byte (`0` buy, `1` sell) plus the exact on-chain account metas. Exact-in only. The
quote is computed at `AmmContext::clock_ref`.

`jupiter-amm-interface` 0.7.0 is not on crates.io, so both it and `jupiter-amm-test-kit` are
pinned by git revision. The workspace `Cargo.lock` is committed because LiteSVM 0.14 only
builds with the lockfile Jupiter ships; do not `cargo update` it blindly.

Constraints and notes for Jupiter:

- **User token accounts**: the program only accepts the signer's canonical ATAs (the
  `token_transfer_authority`) and creates the output ATA itself, with the signer paying the
  rent. `get_swap_and_account_metas` therefore errors if the passed source/destination are not
  those ATAs (instead of silently substituting them, which would spend from an account the
  router did not fund).
- **Address lookup table**: 32 of the account metas are static (offer, pair state, redemption
  offer, state, main offer `E88z…`, the offer / redemption / proceeds / fee / permissionless /
  mint-authority / reserve / management-fee / performance-fee vault authorities and their ATAs,
  buffer state, market stats, excluded-balance PDA, both mints and token programs, the
  instructions sysvar, the ATA and system programs). Only the signer and its two ATAs vary, so
  a route through this venue only fits in a transaction with an ALT holding those static
  accounts. No ALT has been created on chain.
- **`minimum_out`**: `encode_swap_data` takes it as a parameter; Jupiter passes `0` because it
  checks slippage at the end of the route.
- **Account count**: buys use 34 accounts and sells 31; `get_accounts_len` returns the max (34).
- **Not quotable (quote error / `is_active` false)**: program killed, offer disabled,
  `allow_permissionless` off, pair state disabled, or the *redemption* offer disabled. The last
  also closes buys; that is deliberately conservative. Zero-output quotes are errors. Buys are
  also rejected above `max_mint_amount` / `max_supply` (0 = unlimited) when the program mints
  ONyc.
- **Main offer**: the sell's hard-wall TVL is priced on `state.main_offer`, which is pinned to
  `E88z…`; `update` errors if `state.main_offer` ever changes.

Fixtures contain the mainnet program binary (`onre.so`) and 32 account snapshots
(`accounts/<offer>/*.bin`).

Update failures: if `update` fails (e.g. the `state.main_offer` check above), the adapter clears
its live state, so `is_active()` is false and quotes error until a later `update` succeeds
(`failed_update_invalidates_quotes_until_next_good_update`).

Not covered: the v6 / buffer-state switch (the adapter targets the program as deployed today),
exact-out, and a real CPI from a Jupiter route (parity runs the instruction directly in LiteSVM).

Parity tests (quote == on-chain output, executed in LiteSVM against the mainnet program):

```bash
cargo test -p onre-jupiter --test parity
```

Fixtures live in `crates/onre-jupiter/tests/fixtures/` (`onre.so` plus
`accounts/<offer>/*.bin`). The quote depends on live state (epoch volumes, vault liquidity,
clock), so refresh them from mainnet when needed or before changing the swap sizes:

```bash
REFRESH=1 RPC=https://api.mainnet-beta.solana.com \
  cargo test -p onre-jupiter --test parity
```

Delete `tests/fixtures/onre.so` first to re-dump the program as well. Sell sizes in the tests
were chosen for the current vault; after a refresh adjust them if the wall moved (see the
comments in `tests/parity.rs`).

## Pricing model (shared)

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

### APR scale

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
| `hard_wall` | Public hard-wall building blocks: effective volume with fixed epoch boundaries, wall position, curve and cadence haircuts |
| `hard_wall_math` (private) | Dynamic wall position, redemption haircut, Q40 fixed-point exponentiation |
| `constants` | `APR_SCALE`, `PRICE_DECIMALS`, `MAX_VECTORS`, `MAX_BASIS_POINTS`, `SECONDS_IN_DAY` |
| `error` | `PricingError` enum |

Used by `onre-titan` and `onre-jupiter` for buy (`onre_pricing::buy::calculate_amount_out`) and
sell (`onre_pricing::sell::calculate_amount_out`) quotes.

## Titan integration (`onre-titan`, repo root)

Builds the v5 instructions Titan needs to route both directions: USDG -> ONyc via the Prop AMM
buy path and ONyc -> USDG via the atomic Prop AMM sell path. Quotes use `onre-pricing` (liquidity
dampening, hard wall, Prop AMM controls); sells recompute on chain and enforce `minimum_out`.

The local `TradingVenue` interface is an integration scaffold, not Titan's published production
trait. The final adapter still needs to connect Titan's quote simulator/return-data boundary to
the state deserialization and parameter extraction in `prop_amm.rs`.

### `OnreVenue`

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

### v5 flows

#### Buy ONyc (`open_swap_buy`)

`OnreVenue::generate_swap_instruction_v2` builds the v5 Prop AMM buy
instruction with a 34-account list: offer and pair state PDAs, redemption offer,
state, vault authorities, offer/redemption vault ATAs, mint accounts, user ATAs,
Prop AMM proceeds and buy-fee configurable vaults, permissionless authority + ATAs,
mint authority, buffer accrual accounts (buffer state, reserve/management/performance
fee vault ATAs), `market_stats`, circulating-supply excluded balance PDA, and
`state.main_offer`.

#### Sell ONyc (`open_swap_sell`)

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

#### Async redemption (separate from router swaps)

The async redemption flow is protocol-side and not exposed as instruction
builders through this crate. The crate provides:

- `RedemptionOffer::load` — deserializes the redemption offer account
- `RedemptionOffer::is_disabled` — checks the v5 disabled flag

The redemption offer feeds sell-side pricing parameters:
`fee_basis_points_prop_amm_sell` (the sell fee rate) and `vault_target_bps`
(the liquidity cap target for the redemption vault).

Async redemption locks ONyc and waits for protocol-side fulfillment. It is
not an atomic swap and must not be exposed as Titan's sell route.

#### Emergency states

`OnreVenue::status()` reports `Active | KillSwitchActive | OfferDisabled`;
`quote()` returns `not_enough_liquidity` for both emergency states. On-chain
failures classify via `classify_program_error` (6024 kill switch, 6112 offer
disabled, 6113 redemption offer disabled, 6025 permissionless not allowed)
so integrators can surface them as expected states instead of generic errors.

### Fees and liquidity

- The OnRe contract charges 20 bps for the RFQ liquidity layer.
- Titan adds 5 bps at the router/partner layer, for 25 bps total to the user.
- Partner-fee accounting is router-side; this crate does not invent an
  asset-specific Titan fee instruction.
- A deployed program is not the same as an active route. Routing must remain
  disabled until the ONyc/USDG pair is enabled and the redemption vault is
  funded. Planned initial liquidity is approximately 40 million USDG.

### Titan requirements

The current scaffold covers these known Titan requirements:

- ✅ Zero-input quote handling (required for boundary search)
- ✅ Strict sell return-data origin, length and request binding
- ✅ Exact v5 instruction discriminators and account ordering
- ✅ Returns `QuoteResult` with `not_enough_liquidity` flag
- ✅ Generates Prop AMM buy (`open_swap_buy`) and sell (`open_swap_sell`) instructions

Still required before production enablement: wire Titan's real adapter to its
simulation/return-data API, run the same suite against the funded deployment,
and confirm the 5 bps partner accounting path end to end.

## Build and test

Needs a recent rustup toolchain (`onre-jupiter` is edition 2024, Rust 1.89+; `onre-pricing` 1.87+).
Keep the committed `Cargo.lock` (`--locked`).

```bash
cargo test -p onre-jupiter -p onre-pricing --locked
```

`onre-titan`'s LiteSVM tests (`tests/v5_integration.rs`) need the v5 program binary, built with
`cd ../onre-sol && git checkout master && anchor build` and loaded from
`../onre-sol/target/deploy/onreapp.so` (override with `ONREAPP_SO_PATH`). Without it, run only
the two crates above.

## License

MIT
