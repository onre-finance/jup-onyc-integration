//! LiteSVM harness for the program V6 modular offers.
//!
//! Starts from the legacy state in `program` and applies OnRe's transition steps
//! (onre-sol `docs/MODULAR_TRANSITION_CHECKLIST.md`) with the program's own admin
//! instructions, so legacy and modular state coexist as they will on mainnet. The
//! instruction under test always comes from `onre_titan`.
mod program;
pub use program::*;

use litesvm::types::{FailedTransactionMetadata, TransactionMetadata};
use onre_titan::constants::*;
use onre_titan::errors::{classify_modular_program_error, ModularFailure};
use onre_titan::trading_venue::{FromAccount, QuoteRequest, QuoteResult, SwapType};
use onre_titan::OnreV6Venue;
use solana_account::Account;
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;
use solana_sdk::clock::Clock;
use solana_sdk::message::{v0, AddressLookupTableAccount, VersionedMessage};
use solana_sdk::signature::Keypair;
use solana_sdk::signer::Signer;
use solana_sdk::transaction::VersionedTransaction;
use spl_associated_token_account::{
    get_associated_token_address_with_program_id,
    instruction::create_associated_token_account_idempotent,
};
use spl_token_2022::extension::{pausable, transfer_fee, ExtensionType, StateWithExtensions};
use spl_token_2022::instruction::AuthorityType;

pub const ONYC: u64 = 1_000_000_000;
pub const USD: u64 = 1_000_000;
pub const DAY: i64 = 86_400;

// Program enum values
const FEE: u8 = 0;
const PROCEEDS: u8 = 1;
const LIQUIDITY: u8 = 2;
const HAIRCUT: u8 = 4;
const NAV: u8 = 0;
const PROP_AMM: u8 = 1;
const PERMISSIONLESS: u8 = 1;
const INSTANT: u8 = 0;

/// Instance ID of both OfferConfigs. Chosen by OnRe, so nothing may assume zero.
const OFFER_INSTANCE: u64 = 7;
/// Instance ID of the NAV OfferConfigs.
const NAV_OFFER_INSTANCE: u64 = 8;

pub fn vault(kind: u8, instance: u64) -> Pubkey {
    pda(&[b"vault", &[kind], &instance.to_le_bytes()])
}
pub fn liquidity_vault() -> Pubkey {
    vault(LIQUIDITY, 0)
}
fn fee_config(instance: u64) -> Pubkey {
    pda(&[b"fee_config", &instance.to_le_bytes()])
}
fn quoter() -> Pubkey {
    pda(&[b"quoter", &[PROP_AMM], &0u64.to_le_bytes()])
}
pub fn nav_quoter() -> Pubkey {
    pda(&[b"quoter", &[NAV], &0u64.to_le_bytes()])
}
pub fn prop_amm_state() -> Pubkey {
    pda(&[b"prop_amm", quoter().as_ref()])
}

#[derive(Copy, Clone)]
pub struct Setup {
    /// Token-2022 asset with a zero transfer fee, which can be paused
    pub asset_2022: bool,
    /// Asset balance of the shared liquidity vault
    pub liquidity: u64,
    pub refill_target_bps: u16,
    pub hard_wall_target_bps: u16,
    pub wall_sensitivity: u32,
    /// Buys pay out of, and sells deposit into, an ONyc vault instead of minting and
    /// burning
    pub onyc_inventory: Option<u64>,
    /// Initialize the legacy BUFFER, as on mainnet
    pub buffer: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            asset_2022: false,
            liquidity: 20_000 * USD,
            refill_target_bps: 1_500,
            hard_wall_target_bps: 1_000,
            wall_sensitivity: 20_000,
            onyc_inventory: None,
            buffer: true,
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub enum Side {
    Buy,
    Sell,
}

/// Custody and pressure link of a NAV offer. Every part is optional for a buy.
#[derive(Copy, Clone, Debug, Default)]
pub struct Nav {
    /// Records its trades in the pair's Prop AMM state
    pub linked: bool,
    pub source: Option<Pubkey>,
    pub destination: Option<Pubkey>,
}

pub struct V6 {
    pub ctx: MintOfferCtx,
    pub asset: Pubkey,
    pub asset_program: Pubkey,
    pub buy_offer: Pubkey,
    pub sell_offer: Pubkey,
    /// Largest transaction sent and its account count, with a lookup table
    pub largest_tx: (usize, usize),
    pub most_compute: u64,
    /// The offers' Pricer; the canonical one unless a test selects another
    offer_pricer: u64,
    /// Which offers, by `Side`, are NAV offers instead of Prop AMM ones
    nav: [Option<Nav>; 2],
    setup: Setup,
}

impl V6 {
    /// NAV starts at 1.05 and grows 10% a year in daily steps; TVL is about 106,000 USD.
    pub fn new(setup: Setup) -> Self {
        let mut ctx = setup_mint_offer_with_pricing(1_050_000_000, 100_000);
        let boss = ctx.payer.insecure_clone();
        ctx.svm
            .airdrop(&boss.pubkey(), 1_000 * INITIAL_LAMPORTS)
            .unwrap();
        let user = ctx.user.pubkey();
        ctx.svm.airdrop(&user, 1_000 * INITIAL_LAMPORTS).unwrap();
        create_token_account(&mut ctx.svm, &ctx.onyc_mint.clone(), &user, 100_000 * ONYC);

        let (asset, asset_program) = (ctx.usdc_mint, TOKEN_PROGRAM);
        let mut f = V6 {
            ctx,
            asset,
            asset_program,
            buy_offer: Pubkey::default(),
            sell_offer: Pubkey::default(),
            largest_tx: (0, 0),
            most_compute: 0,
            offer_pricer: 0,
            nav: [None; 2],
            setup,
        };
        if setup.asset_2022 {
            f.create_asset_2022();
        }
        let asset = f.asset;
        f.buy_offer = f.offer_address(Side::Buy, OFFER_INSTANCE);
        f.sell_offer = f.offer_address(Side::Sell, OFFER_INSTANCE);

        f.transfer_mint_authority();
        if setup.buffer {
            f.initialize_legacy_buffer();
        }
        f.register_onyc();
        f.create_components();
        f.create_offers();
        f.fund(asset, liquidity_vault(), setup.liquidity);
        f.fund(asset, user, 100_000 * USD);
        f
    }

    pub fn onyc(&self) -> Pubkey {
        self.ctx.onyc_mint
    }

    pub fn mints(&self, side: Side) -> (Pubkey, Pubkey) {
        match side {
            Side::Buy => (self.asset, self.onyc()),
            Side::Sell => (self.onyc(), self.asset),
        }
    }

    fn program_of(&self, mint: Pubkey) -> Pubkey {
        if mint == self.asset {
            self.asset_program
        } else {
            TOKEN_PROGRAM
        }
    }

    pub fn ata(&self, owner: Pubkey, mint: Pubkey) -> Pubkey {
        get_associated_token_address_with_program_id(&owner, &mint, &self.program_of(mint))
    }

    pub fn balance(&self, owner: Pubkey, mint: Pubkey) -> u64 {
        self.ctx
            .svm
            .get_account(&self.ata(owner, mint))
            .filter(|account| !account.data.is_empty())
            .map_or(0, |account| {
                StateWithExtensions::<spl_token_2022::state::Account>::unpack(&account.data)
                    .unwrap()
                    .base
                    .amount
            })
    }

    pub fn onyc_supply(&self) -> u64 {
        let mint = self.ctx.svm.get_account(&self.onyc()).unwrap();
        u64::from_le_bytes(mint.data[36..44].try_into().unwrap())
    }

    pub fn now(&self) -> u64 {
        self.ctx.svm.get_sysvar::<Clock>().unix_timestamp as u64
    }

    pub fn advance_epochs(&mut self, epochs: u64) {
        let mut clock = self.ctx.svm.get_sysvar::<Clock>();
        clock.epoch += epochs;
        self.ctx.svm.set_sysvar(&clock);
    }

    pub fn advance(&mut self, seconds: i64) {
        let mut clock = self.ctx.svm.get_sysvar::<Clock>();
        clock.unix_timestamp += seconds;
        clock.slot += 1;
        self.ctx.svm.set_sysvar(&clock);
        self.ctx.svm.expire_blockhash();
    }

    // ---- integrator side ----

    pub fn unloaded_venue(&self) -> OnreV6Venue {
        let account = |key: &Pubkey| self.ctx.svm.get_account(key).unwrap();
        let mut venue = OnreV6Venue::from_account(&self.buy_offer, &account(&self.buy_offer))
            .expect("buy offer");
        venue
            .add_offer(&self.sell_offer, &account(&self.sell_offer))
            .expect("sell offer");
        venue
    }

    pub fn venue(&self) -> OnreV6Venue {
        let mut venue = self.unloaded_venue();
        self.refresh(&mut venue).expect("update_state");
        venue
    }

    /// Updates `venue` with only the accounts it asks for.
    pub fn refresh(&self, venue: &mut OnreV6Venue) -> Result<(), onre_titan::errors::OnreError> {
        let keys = venue.get_required_pubkeys_for_update();
        let cache = SnapshotCache::from_svm(&self.ctx.svm, &keys);
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(venue.update_state(&cache))
    }

    pub fn request(&self, side: Side, amount: u64) -> QuoteRequest {
        let (input_mint, output_mint) = self.mints(side);
        QuoteRequest {
            input_mint,
            output_mint,
            amount,
            swap_type: SwapType::ExactIn,
        }
    }

    pub fn quote(&self, side: Side, amount: u64) -> QuoteResult {
        self.venue()
            .quote_at(self.request(side, amount), self.now())
            .expect("quote")
    }

    pub fn swap_ix(&self, side: Side, amount: u64, minimum: u64) -> Instruction {
        self.venue()
            .generate_swap_instruction(
                self.request(side, amount),
                self.ctx.user.pubkey(),
                minimum,
                self.now(),
            )
            .expect("instruction")
    }

    /// Sends one instruction as the user and returns the output balance change.
    pub fn execute(&mut self, side: Side, ix: Instruction) -> Result<u64, ModularFailure> {
        self.execute_raw(side, ix).map_err(|code| {
            classify_modular_program_error(code).unwrap_or_else(|| panic!("unclassified {code}"))
        })
    }

    /// `execute` with the raw custom error code, for errors of the token programs.
    pub fn execute_raw(&mut self, side: Side, ix: Instruction) -> Result<u64, u32> {
        let output = self.mints(side).1;
        let user = self.ctx.user.pubkey();
        let before = self.balance(user, output);
        match self.send_swap(ix) {
            Ok(meta) => {
                self.most_compute = self.most_compute.max(meta.compute_units_consumed);
                Ok(self.balance(user, output) - before)
            }
            Err(failure) => Err(custom_error_code(&failure)
                .unwrap_or_else(|| panic!("{:?} {:#?}", failure.err, failure.meta.logs))),
        }
    }

    /// Removes `owner`'s token account, as if it had never been created.
    pub fn remove_token_account(&mut self, owner: Pubkey, mint: Pubkey) {
        let key = self.ata(owner, mint);
        self.ctx.svm.set_account(key, Account::default()).unwrap();
    }

    /// Freezes or thaws `owner`'s SPL token account. The boss is freeze authority.
    pub fn set_frozen(&mut self, owner: Pubkey, mint: Pubkey, frozen: bool) {
        let build = if frozen {
            spl_token_2022::instruction::freeze_account
        } else {
            spl_token_2022::instruction::thaw_account
        };
        let program = self.program_of(mint);
        let boss = self.ctx.payer.pubkey();
        let ix = build(&program, &self.ata(owner, mint), &mint, &boss, &[]).unwrap();
        self.send_admin(&[ix], "freeze or thaw");
    }

    /// Pauses or resumes the Token-2022 asset.
    pub fn set_asset_paused(&mut self, paused: bool) {
        let build = if paused {
            pausable::instruction::pause
        } else {
            pausable::instruction::resume
        };
        let boss = self.ctx.payer.pubkey();
        let ix = build(&TOKEN_22_PROGRAM, &self.asset, &boss, &[]).unwrap();
        self.send_admin(&[ix], "pause or resume");
    }

    pub fn swap(&mut self, side: Side, amount: u64, min: u64) -> Result<u64, ModularFailure> {
        let ix = self.swap_ix(side, amount, min);
        self.execute(side, ix)
    }

    /// Quotes, then proves the quote is exact: one unit more as the minimum reverts,
    /// the quote itself executes and pays exactly that.
    pub fn assert_exact(&mut self, side: Side, amount: u64) -> u64 {
        let quote = self.quote(side, amount);
        assert!(
            !quote.not_enough_liquidity,
            "{side:?} {amount} not quotable"
        );
        let expected = quote.expected_output;
        assert!(expected > 0, "{side:?} {amount} quoted zero");
        assert_eq!(
            self.swap(side, amount, expected + 1),
            Err(ModularFailure::MinimumOutNotMet),
            "{side:?} {amount}"
        );
        assert_eq!(
            self.swap(side, amount, expected),
            Ok(expected),
            "{side:?} {amount}"
        );
        expected
    }

    /// v0 transaction with every non-signer account in one lookup table, as a router
    /// would send it. Checks the wire size and account-lock limits.
    #[allow(clippy::result_large_err)]
    fn send_swap(
        &mut self,
        ix: Instruction,
    ) -> Result<TransactionMetadata, FailedTransactionMetadata> {
        let mut addresses: Vec<Pubkey> = ix
            .accounts
            .iter()
            .filter(|meta| !meta.is_signer)
            .map(|meta| meta.pubkey)
            .collect();
        addresses.sort_unstable();
        addresses.dedup();
        let table = AddressLookupTableAccount {
            key: Pubkey::new_unique(),
            addresses,
        };
        // ProgramState::LookupTable: active, extended in slot zero, then the addresses.
        let mut data = vec![0u8; 56];
        data[..4].copy_from_slice(&1u32.to_le_bytes());
        data[4..12].copy_from_slice(&u64::MAX.to_le_bytes());
        for address in &table.addresses {
            data.extend_from_slice(address.as_ref());
        }
        self.ctx
            .svm
            .set_account(
                table.key,
                Account {
                    lamports: INITIAL_LAMPORTS,
                    data,
                    owner: solana_pubkey::pubkey!("AddressLookupTab1e1111111111111111111111111"),
                    executable: false,
                    rent_epoch: 0,
                },
            )
            .unwrap();
        self.advance(0);

        let mut limit = vec![2u8]; // SetComputeUnitLimit
        limit.extend_from_slice(&1_400_000u32.to_le_bytes());
        let limit = Instruction {
            program_id: COMPUTE_BUDGET_PROGRAM_ID,
            accounts: vec![],
            data: limit,
        };
        let user = self.ctx.user.insecure_clone();
        let message = v0::Message::try_compile(
            &user.pubkey(),
            &[limit, ix],
            &[table],
            self.ctx.svm.latest_blockhash(),
        )
        .unwrap();
        let accounts = message.account_keys.len()
            + message
                .address_table_lookups
                .iter()
                .map(|table| table.writable_indexes.len() + table.readonly_indexes.len())
                .sum::<usize>();
        let message = VersionedMessage::V0(message);
        let size = 1 + 64 + message.serialize().len();
        assert!(size <= 1_232, "transaction is {size} bytes");
        assert!(accounts <= 64, "transaction locks {accounts} accounts");
        self.largest_tx = self.largest_tx.max((size, accounts));
        self.ctx
            .svm
            .send_transaction(VersionedTransaction::try_new(message, &[&user]).unwrap())
    }

    // ---- OnRe admin side ----

    pub fn admin(&mut self, name: &str, args: &[u8], accounts: Vec<AccountMeta>) {
        let mut data = ix_discriminator(name).to_vec();
        data.extend_from_slice(args);
        let ix = Instruction {
            program_id: ONRE_PROGRAM_ID,
            accounts,
            data,
        };
        self.send_admin(&[ix], name);
    }

    fn send_admin(&mut self, ixs: &[Instruction], what: &str) {
        self.advance(0);
        let boss = self.ctx.payer.insecure_clone();
        self.ctx
            .send_ixs(ixs, &[&boss])
            .unwrap_or_else(|e| panic!("{what}: {:?} {:#?}", e.err, e.meta.logs));
    }

    fn boss(&self) -> AccountMeta {
        AccountMeta::new(self.ctx.payer.pubkey(), true)
    }

    /// `[state, boss]`, the tail of the enable and update instructions.
    fn signed_by_boss(&self, mut accounts: Vec<AccountMeta>) -> Vec<AccountMeta> {
        accounts.extend([r(pda(&[b"state"])), self.boss()]);
        accounts
    }

    /// `[state, boss, system_program]`, the tail of the create instructions.
    fn paid_by_boss(&self, accounts: Vec<AccountMeta>) -> Vec<AccountMeta> {
        let mut accounts = self.signed_by_boss(accounts);
        accounts.push(r(SYSTEM_PROGRAM));
        accounts
    }

    pub fn managed_token(&self) -> Pubkey {
        pda(&[b"managed_token", self.onyc().as_ref()])
    }
    pub fn pricer(&self) -> Pubkey {
        self.pricer_instance(0)
    }
    fn pricer_instance(&self, instance: u64) -> Pubkey {
        let onyc = self.onyc();
        pda(&[b"pricer", onyc.as_ref(), &[0], &instance.to_le_bytes()])
    }
    pub fn supply_exclusions(&self) -> Pubkey {
        pda(&[b"supply_exclusions", self.onyc().as_ref()])
    }
    pub fn fee_config_of(side: Side) -> Pubkey {
        fee_config(side as u64)
    }
    pub fn quoter(&self) -> Pubkey {
        quoter()
    }
    pub fn managed_buffer(&self) -> Pubkey {
        pda(&[b"buffer", self.onyc().as_ref()])
    }
    fn managed_buffer_vaults(&self) -> [Pubkey; 3] {
        ["buffer_reserve", "buffer_management", "buffer_performance"]
            .map(|seed| pda(&[seed.as_bytes(), self.onyc().as_ref()]))
    }
    fn legacy_buffer_vaults(&self) -> [Pubkey; 3] {
        [
            pda(&[b"reserve_vault_authority"]),
            pda(&[b"configurable_vault", b"management_fee"]),
            pda(&[b"configurable_vault", b"performance_fee"]),
        ]
    }
    fn onyc_atas(&self, owners: [Pubkey; 3]) -> [AccountMeta; 3] {
        owners.map(|owner| w(self.ata(owner, self.onyc())))
    }

    fn create_asset_2022(&mut self) {
        let mint = Keypair::new();
        let boss = self.ctx.payer.pubkey();
        let len = ExtensionType::try_calculate_account_len::<spl_token_2022::state::Mint>(&[
            ExtensionType::TransferFeeConfig,
            ExtensionType::Pausable,
        ])
        .unwrap();
        self.ctx
            .svm
            .set_account(
                mint.pubkey(),
                Account {
                    lamports: INITIAL_LAMPORTS,
                    data: vec![0; len],
                    owner: TOKEN_22_PROGRAM,
                    executable: false,
                    rent_epoch: 0,
                },
            )
            .unwrap();
        self.asset = mint.pubkey();
        self.asset_program = TOKEN_22_PROGRAM;
        let ixs = [
            transfer_fee::instruction::initialize_transfer_fee_config(
                &TOKEN_22_PROGRAM,
                &self.asset,
                Some(&boss),
                Some(&boss),
                0,
                0,
            )
            .unwrap(),
            pausable::instruction::initialize(&TOKEN_22_PROGRAM, &self.asset, &boss).unwrap(),
            spl_token_2022::instruction::initialize_mint2(
                &TOKEN_22_PROGRAM,
                &self.asset,
                &boss,
                None,
                6,
            )
            .unwrap(),
        ];
        self.send_admin(&ixs, "create Token-2022 asset");
    }

    /// Schedules a transfer fee on the Token-2022 asset.
    pub fn set_asset_transfer_fee(&mut self, bps: u16) {
        self.set_asset_transfer_fee_and_maximum(bps, 1_000);
    }

    pub fn set_asset_transfer_fee_and_maximum(&mut self, bps: u16, maximum: u64) {
        let ix = transfer_fee::instruction::set_transfer_fee(
            &TOKEN_22_PROGRAM,
            &self.asset,
            &self.ctx.payer.pubkey(),
            &[],
            bps,
            maximum,
        )
        .unwrap();
        self.send_admin(&[ix], "set_transfer_fee");
    }

    /// Mints the asset into `owner`'s ATA, creating it if needed.
    pub fn fund(&mut self, mint: Pubkey, owner: Pubkey, amount: u64) {
        let boss = self.ctx.payer.pubkey();
        let program = self.program_of(mint);
        let ixs = [
            create_associated_token_account_idempotent(&boss, &owner, &mint, &program),
            spl_token_2022::instruction::mint_to(
                &program,
                &mint,
                &self.ata(owner, mint),
                &boss,
                &[],
                amount,
            )
            .unwrap(),
        ];
        self.send_admin(&ixs, "fund");
    }

    fn transfer_mint_authority(&mut self) {
        // Fund inventory while the boss can still mint.
        if let Some(inventory) = self.setup.onyc_inventory {
            self.fund(self.onyc(), vault(LIQUIDITY, 1), inventory);
        }
        let accounts = vec![
            self.boss(),
            r(pda(&[b"state"])),
            w(self.onyc()),
            r(pda(&[b"mint_authority"])),
            r(TOKEN_PROGRAM),
        ];
        self.admin("transfer_mint_authority_to_program", &[], accounts);
    }

    /// The live legacy BUFFER, accruing 10 points above NAV growth.
    fn initialize_legacy_buffer(&mut self) {
        let onyc = self.onyc();
        let vaults = self.legacy_buffer_vaults();
        let mut accounts = vec![w(pda(&[b"state"])), w(pda(&[b"buffer_state"]))];
        accounts.extend(vaults.map(w));
        accounts.extend([self.boss(), w(onyc), r(self.ctx.offer_pda)]);
        accounts.extend(self.onyc_atas(vaults));
        accounts.extend([
            r(TOKEN_PROGRAM),
            r(ASSOCIATED_TOKEN_PROGRAM),
            r(SYSTEM_PROGRAM),
        ]);
        self.admin("initialize_buffer", &[], accounts);

        let mut accounts = self.signed_by_boss(vec![]);
        accounts.extend([
            r(self.ctx.offer_pda),
            w(onyc),
            r(pda(&[b"offer_vault_authority"])),
            r(pda(&[b"mint_authority"])),
            w(pda(&[b"buffer_state"])),
        ]);
        accounts.extend(self.onyc_atas(vaults));
        accounts.extend([
            r(TOKEN_PROGRAM),
            r(SYSTEM_PROGRAM),
            w(pda(&[b"market_stats"])),
            r(pda(&[b"circ_supply_excl_balance"])),
        ]);
        self.admin("set_buffer_gross_apr", &200_000u64.to_le_bytes(), accounts);
    }

    fn register_onyc(&mut self) {
        let (onyc, managed, pricer) = (self.onyc(), self.managed_token(), self.pricer());
        let accounts = self.paid_by_boss(vec![r(onyc), w(managed)]);
        self.admin("register_managed_token", &[], accounts);

        let mut args = 0u64.to_le_bytes().to_vec();
        args.push(0); // USD
        let accounts = self.paid_by_boss(vec![r(managed), w(pricer)]);
        self.admin("create_pricer", &args, accounts);
        let accounts = self.signed_by_boss(vec![w(pricer), r(self.ctx.offer_pda)]);
        self.admin("sync_onyc_pricer_from_main_offer", &[], accounts);

        // Exclude the legacy offer vault's ONyc from circulating supply.
        let mut accounts = self.paid_by_boss(vec![
            r(managed),
            r(onyc),
            w(self.supply_exclusions()),
            w(pda(&[b"circ_supply_excl_balance"])),
        ]);
        accounts.push(r(self.ata(pda(&[b"offer_vault_authority"]), onyc)));
        self.admin("set_managed_token_supply_exclusions", &[], accounts);

        let accounts = self.signed_by_boss(vec![w(managed), r(pda(&[b"market_stats"]))]);
        self.admin("set_managed_token_market_stats", &[], accounts);

        let mut accounts = vec![r(managed), r(onyc), r(pricer), w(self.managed_buffer())];
        accounts.extend(self.managed_buffer_vaults().map(w));
        let accounts = self.paid_by_boss(accounts);
        self.admin("initialize_managed_token_buffer", &[], accounts);
    }

    fn create_components(&mut self) {
        let mut args = vec![PROP_AMM];
        args.extend_from_slice(&0u64.to_le_bytes());
        let accounts = self.paid_by_boss(vec![w(quoter())]);
        self.admin("create_quoter", &args, accounts);

        let mut args = (DAY as u64).to_le_bytes().to_vec();
        for value in [25_000, 20, 10_000, self.setup.wall_sensitivity] {
            args.extend_from_slice(&value.to_le_bytes());
        }
        args.extend_from_slice(&700u16.to_le_bytes());
        let accounts = self.paid_by_boss(vec![
            r(quoter()),
            r(self.managed_token()),
            r(self.asset),
            w(prop_amm_state()),
        ]);
        self.admin("create_prop_amm_state", &args, accounts);

        let targets = (
            self.setup.refill_target_bps,
            self.setup.hard_wall_target_bps,
        );
        for (kind, instance, refill, share, hard_wall) in [
            (FEE, 0, 0, 0, 0),
            (PROCEEDS, 0, 0, 0, 0),
            (HAIRCUT, 0, 0, 0, 0),
            (LIQUIDITY, 0, targets.0, 5_000, targets.1),
            (LIQUIDITY, 1, 0, 0, 0),
        ] {
            let mut args = vec![kind];
            args.extend_from_slice(&u64::to_le_bytes(instance));
            args.extend_from_slice(self.ctx.payer.pubkey().as_ref());
            for bps in [refill, share, hard_wall] {
                args.extend_from_slice(&u16::to_le_bytes(bps));
            }
            let accounts = self.paid_by_boss(vec![w(vault(kind, instance))]);
            self.admin("create_vault_config", &args, accounts);
        }
        // Buy: 5 bps, at least 0.01 USD. Sell: 10 bps, at least 0.02 ONyc.
        self.create_fee_config(Side::Buy as u64, 6, 5, USD / 100);
        self.create_fee_config(Side::Sell as u64, 9, 10, ONYC / 50);
    }

    pub fn create_fee_config(&mut self, instance: u64, decimals: u8, bps: u16, minimum: u64) {
        let mut args = instance.to_le_bytes().to_vec();
        args.push(decimals);
        args.extend_from_slice(&bps.to_le_bytes());
        args.extend_from_slice(&minimum.to_le_bytes());
        let accounts = self.paid_by_boss(vec![r(vault(FEE, 0)), w(fee_config(instance))]);
        self.admin("create_fee_config", &args, accounts);
    }

    /// Pricer, quoter, pressure, fee, proceeds and custody references of an offer.
    fn component_accounts(&self, side: Side, fee_instance: u64) -> Vec<AccountMeta> {
        if let Some(nav) = self.nav[side as usize] {
            let optional = |key: Option<Pubkey>| r(key.unwrap_or(ONRE_PROGRAM_ID));
            return vec![
                r(self.pricer_instance(self.offer_pricer)),
                r(nav_quoter()),
                optional(nav.linked.then(prop_amm_state)),
                r(fee_config(fee_instance)),
                r(vault(PROCEEDS, 0)),
                optional(nav.source),
                optional(nav.destination),
                optional(None), // only Prop AMM sells retain a haircut
            ];
        }
        let inventory = self.setup.onyc_inventory.map(|_| vault(LIQUIDITY, 1));
        self.components_with_custody(side, fee_instance, liquidity_vault(), inventory)
    }

    fn components_with_custody(
        &self,
        side: Side,
        fee_instance: u64,
        asset_vault: Pubkey,
        onyc_vault: Option<Pubkey>,
    ) -> Vec<AccountMeta> {
        let (source, destination) = match side {
            Side::Buy => (onyc_vault, Some(asset_vault)),
            Side::Sell => (Some(asset_vault), onyc_vault),
        };
        let haircut = matches!(side, Side::Sell) && destination.is_none();
        let optional = |key: Option<Pubkey>| r(key.unwrap_or(ONRE_PROGRAM_ID));
        vec![
            r(self.pricer_instance(self.offer_pricer)),
            r(quoter()),
            r(prop_amm_state()),
            r(fee_config(fee_instance)),
            r(vault(PROCEEDS, 0)),
            optional(source),
            optional(destination),
            optional(haircut.then(|| vault(HAIRCUT, 0))),
        ]
    }

    fn create_offers(&mut self) {
        for side in [Side::Buy, Side::Sell] {
            self.create_offer(side, OFFER_INSTANCE);
        }
    }

    fn create_offer(&mut self, side: Side, instance: u64) {
        let (input, output) = self.mints(side);
        let mut accounts = vec![
            r(input),
            r(output),
            r(self.managed_token()),
            r(pda(&[b"managed_token", self.asset.as_ref()])),
        ];
        accounts.extend(self.component_accounts(side, side as u64));
        accounts.push(w(self.offer(side)));
        let mut args = instance.to_le_bytes().to_vec();
        args.extend([PERMISSIONLESS, INSTANT]);
        let accounts = self.paid_by_boss(accounts);
        self.admin("create_offer_config", &args, accounts);
    }

    fn offer_address(&self, side: Side, instance: u64) -> Pubkey {
        let (input, output) = self.mints(side);
        pda(&[
            b"offer_config",
            input.as_ref(),
            output.as_ref(),
            &instance.to_le_bytes(),
        ])
    }

    fn create_nav_quoter(&mut self) {
        if self.ctx.svm.get_account(&nav_quoter()).is_none() {
            let mut args = vec![NAV];
            args.extend_from_slice(&0u64.to_le_bytes());
            let accounts = self.paid_by_boss(vec![w(nav_quoter())]);
            self.admin("create_quoter", &args, accounts);
        }
    }

    /// Creates a permissionless NAV offer and routes `side` through it. The Prop AMM
    /// offer of that side stays on chain, unused.
    pub fn use_nav_offer(&mut self, side: Side, nav: Nav) {
        self.create_nav_quoter();
        self.nav[side as usize] = Some(nav);
        let offer = self.offer_address(side, NAV_OFFER_INSTANCE);
        match side {
            Side::Buy => self.buy_offer = offer,
            Side::Sell => self.sell_offer = offer,
        }
        self.create_offer(side, NAV_OFFER_INSTANCE);
    }

    /// OnRe turns the current offer of `side` into a NAV offer, or changes its custody.
    pub fn set_offer_nav(&mut self, side: Side, nav: Nav) {
        self.create_nav_quoter();
        self.nav[side as usize] = Some(nav);
        self.set_offer_fee(side, side as u64);
    }

    /// OnRe attaches or detaches a NAV offer's pressure state.
    pub fn set_nav_link(&mut self, side: Side, linked: bool) {
        self.nav[side as usize]
            .as_mut()
            .expect("a NAV offer")
            .linked = linked;
        let state = if linked {
            prop_amm_state()
        } else {
            ONRE_PROGRAM_ID
        };
        let accounts = self.signed_by_boss(vec![w(self.offer(side)), r(nav_quoter()), r(state)]);
        self.admin("set_offer_pressure_state", &[], accounts);
    }

    pub fn offer(&self, side: Side) -> Pubkey {
        match side {
            Side::Buy => self.buy_offer,
            Side::Sell => self.sell_offer,
        }
    }

    /// OnRe replaces an offer's FeeConfig.
    pub fn set_offer_fee(&mut self, side: Side, fee_instance: u64) {
        let mut accounts = vec![w(self.offer(side))];
        accounts.extend(self.component_accounts(side, fee_instance));
        let accounts = self.signed_by_boss(accounts);
        self.admin("update_offer_config", &[], accounts);
    }

    /// Points both offers at a new Pricer starting now, separate from the canonical one.
    pub fn use_separate_pricer(&mut self, price: u64, apr: u64, step: u64) {
        self.offer_pricer = 3;
        let pricer = self.pricer_instance(3);
        let mut args = 3u64.to_le_bytes().to_vec();
        args.push(0); // USD
        let accounts = self.paid_by_boss(vec![r(self.managed_token()), w(pricer)]);
        self.admin("create_pricer", &args, accounts);
        let now = self.now();
        let vector = [now, now, price, apr, step];
        let args: Vec<u8> = vector.iter().flat_map(|v| v.to_le_bytes()).collect();
        let accounts = self.signed_by_boss(vec![w(pricer)]);
        self.admin("add_pricer_vector", &args, accounts);
        for side in [Side::Buy, Side::Sell] {
            self.set_offer_fee(side, side as u64);
        }
    }

    /// OnRe replaces an offer's custody: `asset_vault` is a buy's destination and a
    /// sell's source, `onyc_vault` the opposite role.
    pub fn set_offer_custody(
        &mut self,
        side: Side,
        asset_vault: Pubkey,
        onyc_vault: Option<Pubkey>,
    ) {
        let mut accounts = vec![w(self.offer(side))];
        accounts.extend(self.components_with_custody(side, side as u64, asset_vault, onyc_vault));
        let accounts = self.signed_by_boss(accounts);
        self.admin("update_offer_config", &[], accounts);
    }

    /// `set_<component>_enabled`, all of which take `[component, state, boss]`.
    pub fn set_enabled(&mut self, instruction: &str, component: Pubkey, enabled: bool) {
        let accounts = self.signed_by_boss(vec![w(component)]);
        self.admin(instruction, &[enabled as u8], accounts);
    }

    pub fn set_kill_switch(&mut self, enabled: bool) {
        let ix = build_set_kill_switch_ix(&self.ctx.payer.pubkey(), enabled);
        self.send_admin(&[ix], "set_kill_switch");
    }

    pub fn set_mint_limits(&mut self, max_supply: u64, max_mint: u64) {
        let mut args = max_supply.to_le_bytes().to_vec();
        args.extend_from_slice(&max_mint.to_le_bytes());
        let accounts = self.signed_by_boss(vec![w(self.managed_token()), r(self.onyc())]);
        self.admin("set_managed_token_mint_limits", &args, accounts);
    }

    pub fn set_cadence_u0_max(&mut self, scaled: u32) {
        let accounts = self.signed_by_boss(vec![w(prop_amm_state())]);
        self.admin(
            "set_prop_amm_cadence_u0_max",
            &scaled.to_le_bytes(),
            accounts,
        );
    }

    /// The one-way switch from the legacy BUFFER to ONyc's per-mint BUFFER.
    pub fn switch_buffer(&mut self) {
        let onyc = self.onyc();
        let mut accounts = vec![
            w(pda(&[b"state"])),
            self.boss(),
            r(self.managed_token()),
            w(onyc),
            r(pda(&[b"mint_authority"])),
            r(ONRE_PROGRAM_ID), // no multisig
            r(TOKEN_PROGRAM),
            r(self.pricer()),
            w(pda(&[b"buffer_state"])),
        ];
        accounts.extend(self.onyc_atas(self.legacy_buffer_vaults()));
        accounts.push(w(self.managed_buffer()));
        accounts.extend(self.managed_buffer_vaults().map(r));
        accounts.extend(self.onyc_atas(self.managed_buffer_vaults()));
        accounts.extend([r(ASSOCIATED_TOKEN_PROGRAM), r(SYSTEM_PROGRAM)]);
        self.admin("switch_onyc_buffer_to_per_mint", &[], accounts);
    }

    /// Hands ONyc's mint authority to a 1-of-2 SPL multisig that includes the program.
    pub fn enable_mint_multisig(&mut self) -> Pubkey {
        let (onyc, boss) = (self.onyc(), self.ctx.payer.pubkey());
        let authority = pda(&[b"mint_authority"]);
        let multisig = Pubkey::new_unique();
        self.ctx
            .svm
            .set_account(
                multisig,
                Account {
                    lamports: INITIAL_LAMPORTS,
                    data: vec![0; 355],
                    owner: TOKEN_PROGRAM,
                    executable: false,
                    rent_epoch: 0,
                },
            )
            .unwrap();
        let ix = spl_token_2022::instruction::initialize_multisig2(
            &TOKEN_PROGRAM,
            &multisig,
            &[&authority, &Pubkey::new_unique()],
            1,
        )
        .unwrap();
        self.send_admin(&[ix], "initialize_multisig2");

        let accounts = vec![
            self.boss(),
            r(pda(&[b"state"])),
            w(onyc),
            r(authority),
            r(TOKEN_PROGRAM),
        ];
        self.admin("transfer_mint_authority_to_boss", &[], accounts);
        let ix = spl_token_2022::instruction::set_authority(
            &TOKEN_PROGRAM,
            &onyc,
            Some(&multisig),
            AuthorityType::MintTokens,
            &boss,
            &[],
        )
        .unwrap();
        self.send_admin(&[ix], "set_authority");
        let mut accounts = self.signed_by_boss(vec![
            w(self.managed_token()),
            w(onyc),
            r(authority),
            r(multisig),
        ]);
        accounts.push(r(TOKEN_PROGRAM));
        self.admin("enable_managed_token_mint_multisig", &[], accounts);
        multisig
    }
}

fn r(key: Pubkey) -> AccountMeta {
    AccountMeta::new_readonly(key, false)
}
fn w(key: Pubkey) -> AccountMeta {
    AccountMeta::new(key, false)
}
