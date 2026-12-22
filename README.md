# OnRe Titan Integration

Titan adapter for ONyc on OnRe's program V6. It serves two routes, both through the
program's `take_offer` instruction:

| Route | Offer | Price |
|-------|-------|-------|
| Sell ONyc → USDG | Permissionless Prop AMM offer | NAV less a haircut that grows with size and recent sell pressure |
| Buy USDG → ONyc | Permissionless NAV offer | NAV, independent of size |

Deploy the adapter once OnRe has upgraded the program to V6 and configured both offers.

## Usage

Each route is an on-chain `OfferConfig`. OnRe supplies the two addresses: they contain an
instance ID that OnRe chooses, so they cannot be derived from the mints. Create one
venue per address. A venue trades only in its offer's direction.

```rust
use onre_titan::OnreVenue;
use onre_titan::trading_venue::{FromAccount, QuoteRequest, SwapType};

let mut venue = OnreVenue::from_account(&offer, &offer_account)?;
venue.update_state(&cache).await?;

let request = QuoteRequest {
    input_mint: usdg_mint,
    output_mint: onyc_mint,
    amount: 100_000_000, // 100 USDG
    swap_type: SwapType::ExactIn,
};
let quote = venue.quote(request.clone())?;
// Apply your slippage to the quote, and expire the transaction in 60 seconds.
let ix = venue.generate_swap_instruction(request, user, minimum_amount_out, now + 60)?;
```

1. **Accounts to watch.** Subscribe to `get_required_pubkeys_for_update()` and call
   `update_state` when any of them changes. OnRe can replace an offer's Pricer, Quoter,
   FeeConfig, pressure state and vaults, so ask for the keys again after every update. If
   the cache does not hold a replaced component yet, the update fails with
   `NoAccountFound` and the new keys are then listed. The first update of a new venue does
   the same if the cache holds only the listed accounts, because the fee vault's address is
   stored in the FeeConfig. Just update again with the new keys. After a failed update the
   venue returns `NotInitialized` instead of using older data.
   The list includes the Clock sysvar, which tells whether a removed Token-2022 transfer
   fee has stopped applying. It changes every slot and need not trigger an update by
   itself; an old value only keeps such a mint disabled for longer.
2. **Lookup table.** A versioned transaction with an address lookup table is required.
   See [Size and compute](#size-and-compute).
3. **Compute limit.** Set 500,000 units for the swap.

## Quotes

`quote()` prices with the local clock, `quote_at()` with a time you supply, such as the
cluster clock. The result equals the on-chain output to the last unit if the swap executes
at that cluster time and nothing changed the watched accounts since the last update.

`not_enough_liquidity` is set when the venue is not `Active` and when the amount exceeds
what the offer can pay. A positive amount that quotes zero without the flag is too small
to pay out, because fees have a minimum. Sending it fails.

NAV comes from ONyc's Pricer: a base price that compounds daily at an APR and changes in
steps (`price_fix_duration`). Every step is priced at its end.

### Buys

```
fee    = max(ceil(amount * fee_bps / 10,000), minimum fee)
output = floor((amount - fee) / NAV), adjusted for decimals
```

The price does not depend on size, earlier trades or liquidity. Only these make the output
non-linear:

- **Minimum fee.** Below `minimum fee * 10,000 / fee_bps` the minimum applies, so the
  average rate improves with size up to that amount. With 5 bps and at least 0.01 USDG,
  that is 20 USDG. An input that does not exceed the minimum fee pays nothing.
- **Rounding.** Above that amount the average rate is constant except for rounding the fee
  up to one USDG unit and the output down to one ONyc unit.
- **Caps.** OnRe can limit a single mint and the total ONyc supply. ONyc that the program
  mints to its BUFFER just before the trade counts first. An offer can also pay from an
  ONyc vault, whose balance is then the limit; it never falls back to minting. Amounts
  above a cap are refused, not reduced.

The output never decreases with size, up to the cap.

NAV rises in steps, so a buy that is quoted just before a step and executes after it pays
less than quoted. Leave some slippage below the quote, or set the `deadline` before the
next step.

### Sells

The NAV value of the ONyc, less the fee, may not exceed the asset balance of the offer's
source vault. A haircut then applies, which grows with the trade's share of a "wall". The
wall shrinks with recent net selling and with the trade itself, so:

- The average rate generally gets worse with size, once the minimum fee no longer applies.
- **The output itself falls beyond some size.** In the test setup, with 20,000 USD of
  liquidity, a sell of 14,000 ONyc pays 10,136 USD, one of 18,000 ONyc pays 2,640, and one of
  19,000 is refused because the haircut reaches 100%. The program does pay these amounts.
  A router that searches for the best size must not assume that more input pays more.
- The payout moves with time, because the pressure of the previous epoch decays. A local
  clock ahead of the chain can quote too much. The largest change measured in one second
  was 0.001%, just after an epoch with heavy selling. Leave some slippage below the quote.

If OnRe links the buy offer to the same pressure state, buys relieve sell pressure and
improve the next sell quote. They never change the price of buys. The venue follows either
setup.

## Status and errors

`status()` tells why an offer cannot be routed: the kill switch, a disabled offer, managed
token, Pricer, Quoter or FeeConfig, a Token-2022 mint that is paused, has a current or
scheduled transfer fee or a transfer hook program, a frozen OnRe token account, or a setup
the adapter or the program does not support. Only `Active` is quotable. `UnsupportedRoute`
covers Prop AMM buys, NAV sells, offers with a Pricer other than ONyc's canonical one, and
sells for an asset with more than ONyc's 9 decimals.

A transfer hook extension without a program, as on USDG, is fine. With a program set, every
swap would fail, because `take_offer` does not pass the hook's accounts.

`VaultFrozen` covers every OnRe token account the route can go through: the source and
destination vaults, the intermediary, the fee vault if there is a fee, the proceeds vault of
a buy, the haircut vault of a sell, and the vaults the active BUFFER mints to. It is
conservative where the amount decides: a swap that would move nothing through the frozen
account still executes on chain, such as a buy that needs no refill or a second swap in the
same second, before the BUFFER accrues.

`classify_program_error` maps on-chain failures to an `ExpectedFailure`. For
`StaleAccounts`, refresh the venue, check `status()` and rebuild the instruction.

- The venue does not watch the user's token accounts. If one is frozen, or an OnRe account
  was frozen after the last refresh, the swap fails with the token program's error 17
  (`AccountFrozen`), which is not an OnRe code. A mint paused after the last refresh fails
  with 67 (`MintPaused`).
- If OnRe moves ONyc's mint authority to a multisig, a swap built before the change fails
  with 6147 (`StaleAccounts`) until the venue refreshes, since the venue passes
  `mint_multisig` only once it is configured on chain. Steps 12 and 28 of OnRe's transition
  checklist want clients to pass it in advance. OnRe has yet to decide on this.

## Instruction

`take_offer` on program `onreuGhHHgVzMWSkj2oQDLDtvvGvoepBPkqyaubFcwe`. Data is 33 bytes:
`discriminator [128, 156, 242, 207, 237, 192, 103, 240] + gross_input_amount(u64) +
minimum_amount_out(u64) + deadline(u64) + approval_message(0)`.

- **`minimum_amount_out`** is checked against the exact amount the user receives. The
  builder rejects zero.
- **`deadline`** is a unix time in seconds, compared with the cluster clock. The swap
  still executes in that second and fails with `Expired` (6007) after it. `u64::MAX`
  disables it.
- **`approval_message`** is always `None`: only permissioned offers use approvals. The
  venue refuses permissioned, whitelisted and worker offers with
  `PermissionlessNotAllowed`.

There are always 44 accounts and no remaining accounts. `user` (30) is the only signer.
It is writable because it pays rent for any missing token account, including OnRe's
own on first use. `W` marks writable accounts. An omitted account is the read-only
program ID. The order is the same for both routes.

| # | Account | | Sell | Buy |
|---|---------|---|------|-----|
| 1-3 | `offer_config`, `managed_token`, `pricer` | | ✓ | ✓ |
| 4 | `quoter` | | Prop AMM | NAV |
| 5-7 | `fee_config`, `proceeds_vault`, `fee_vault` | | ✓ | ✓ |
| 8-9 | `token_in_mint`, `token_out_mint` | W | ✓ | ✓ |
| 10-11 | `user_token_in`, `user_token_out` | W | ✓ | ✓ |
| 12 | `proceeds_token_in` | W | omitted | ✓ |
| 13 | `fee_token_in` | W | ✓ | ✓ |
| 14-15 | `mint_authority`, `state` | | ✓ | ✓ |
| 16 | `buffer_state` (per mint) | W | ✓ | ✓ |
| 17 | `buffer_pricer`: the canonical USD Pricer | | ✓ | ✓ |
| 18-19 | `market_stats`, `legacy_market_stats` | W | ✓ | ✓ |
| 20 | `supply_exclusions` | | ✓ | ✓ |
| 21-23 | per-mint BUFFER reserve, management and performance ATAs | W | ✓ | ✓ |
| 24 | `mint_multisig` | | if configured | if configured |
| 25-28 | `legacy_buffer_state` and its reserve, management and performance ATAs | W | ✓ | ✓ |
| 29 | `instructions_sysvar` | | ✓ | ✓ |
| 30 | `user` | W, signer | ✓ | ✓ |
| 31-34 | input token program, output token program, ATA program, system program | | ✓ | ✓ |
| 35 | `prop_amm_state` | W | ✓ | if linked |
| 36-37 | `source_vault`, `source_token_out` (W) | | ✓ | if it pays from a vault |
| 38-39 | `destination_vault`, `destination_token_in` (W) | | if ONyc is kept | if configured |
| 40-41 | `haircut_vault`, `haircut_token_in` (W) | | without a destination | omitted |
| 42 | `permissionless_authority` | | ✓ | ✓ |
| 43-44 | `permissionless_token_in`, `permissionless_token_out` | W | ✓ | ✓ |

Accounts 16 and 21-23 serve the per-mint BUFFER, 25-28 the legacy one. Both sets are always
passed, so OnRe's switch between them needs no change from you.

### Size and compute

| | Sell | Buy |
|---|------|-----|
| Transaction without a lookup table (limit 1,232 bytes) | 1,430 bytes or more | 1,300 bytes or more |
| With every account except the user in a table | 358 to 361 bytes | 354 to 360 bytes |
| Account locks (limit 64) | 39 to 42 | 35 to 41 |
| Compute once the token accounts exist | 167,000 to 265,000 | 108,000 to 257,000 |
| Compute when the swap creates them | 254,000 to 387,000 | 199,000 to 366,000 |

The ranges cover setups with and without BUFFER fees, separate market stats and a mint
multisig.
The sizes include a compute limit instruction where a table is used, and only the swap
where it is not. Compute varies with the mints, since it includes address derivations. Only
the user's two token accounts change per user; the rest can be in one static table per route.

## `onre-pricing` crate

`crates/onre-pricing` is a zero-dependency `#![no_std]` library (Rust 1.87+) that the
on-chain program also uses. The adapter takes all quote arithmetic from it.

| Module | Purpose |
|--------|---------|
| `modular` | The two `take_offer` quotes and the BUFFER accrual, composed from the modules below as the program composes them |
| `pricing` | Vector selection, step price, daily-compounded growth, fee |
| `buy` | Asset to ONyc conversion |
| `sell` | ONyc to asset conversion, TVL cap, cadence wave, and the legacy Prop AMM sell |
| `hard_wall` | Effective volume with fixed epoch boundaries, wall position, curve and cadence haircuts, cadence start shift |
| `types`, `constants`, `error` | `PriceVector`, `DampeningState`, `LiquidityParams`, scales and `PricingError` |

`APR_SCALE` is 1,000,000 for 100%, so 1% is 10,000. Prices have 9 decimals.

## Testing

```bash
cargo test --workspace
```

The LiteSVM tests execute every quote against a locally built onre-sol program. Build it
from the program V6 line, currently branch `fix/program-v6-ottersec`; `master` has an
older, incompatible `take_offer`.

```bash
cd ../onre-sol && git checkout fix/program-v6-ottersec && anchor build
```

The binary is loaded from `../onre-sol/target/deploy/onreapp.so`; override it with
`ONREAPP_SO_PATH`. If `anchor build` fails on the toolchain name because of several `rustup`
installations, put `~/.cargo/bin` first in `PATH`. The adapter uses the Solana 4 crates of
Titan's integration template (Rust 1.89+); the tests need Rust 1.97.1+ for LiteSVM.

## Status of the integration

The adapter covers exact quotes, zero-input quotes, the `not_enough_liquidity` flag, account
updates and the swap instruction for both routes.

Still required before production:

- **Titan's trait.** `trading_venue` is a scaffold modelled on Titan's interface, not
  its published trait. The adapter must be connected to the real trait and account cache.
- **Live program.** Everything is tested against a local build. Run the same checks
  against the deployed V6 program and the real offers, then do a small swap each way.
- **Titan's fee.** Titan's own router fee is handled on Titan's side and is not part of this
  crate. Confirm that accounting end to end. OnRe's fee is in the on-chain FeeConfig and
  already included in quotes.

## License

MIT
