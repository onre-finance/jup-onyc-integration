use solana_pubkey::{pubkey, Pubkey};

pub const ONRE_PROGRAM_ID: Pubkey = pubkey!("onreuGhHHgVzMWSkj2oQDLDtvvGvoepBPkqyaubFcwe");
pub const AMM_LABEL: &str = "OnRe";

// Token Programs
pub const TOKEN_PROGRAM: Pubkey = pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
pub const TOKEN_22_PROGRAM: Pubkey = pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
pub const ASSOCIATED_TOKEN_PROGRAM: Pubkey =
    pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
pub const SYSVAR_INSTRUCTIONS: Pubkey = pubkey!("Sysvar1nstructions1111111111111111111111111");
pub const SYSVAR_CLOCK: Pubkey = pubkey!("SysvarC1ock11111111111111111111111111111111");
pub const SYSTEM_PROGRAM: Pubkey = pubkey!("11111111111111111111111111111111");

// PDA Seeds
pub const SEED_STATE: &[u8] = b"state";
pub const SEED_PERMISSIONLESS_AUTHORITY: &[u8] = b"permissionless-1";
pub const SEED_MINT_AUTHORITY: &[u8] = b"mint_authority";

pub const SEED_REDEMPTION_OFFER_VAULT_AUTHORITY: &[u8] = b"redemption_offer_vault_authority";
pub const SEED_CONFIGURABLE_VAULT: &[u8] = b"configurable_vault";
pub const SEED_MANAGEMENT_FEE_VAULT: &[u8] = b"management_fee";
pub const SEED_PERFORMANCE_FEE_VAULT: &[u8] = b"performance_fee";
pub const SEED_BUFFER_STATE: &[u8] = b"buffer_state";
pub const SEED_RESERVE_VAULT_AUTHORITY: &[u8] = b"reserve_vault_authority";
pub const SEED_MARKET_STATS: &[u8] = b"market_stats";

// Account discriminators (from target/idl/onreapp.json)
pub const STATE_ACCOUNT_DISCRIMINATOR: [u8; 8] = [216, 146, 107, 94, 104, 75, 182, 177];

// Modular PDA seeds, from onre-sol `model/seeds.rs`
pub const SEED_MANAGED_TOKEN: &[u8] = b"managed_token";
pub const SEED_PRICER: &[u8] = b"pricer";
pub const SEED_OFFER_CONFIG: &[u8] = b"offer_config";
pub const SEED_SUPPLY_EXCLUSIONS: &[u8] = b"supply_exclusions";
pub const SEED_BUFFER: &[u8] = b"buffer";
pub const SEED_BUFFER_RESERVE: &[u8] = b"buffer_reserve";
pub const SEED_BUFFER_MANAGEMENT: &[u8] = b"buffer_management";
pub const SEED_BUFFER_PERFORMANCE: &[u8] = b"buffer_performance";

// Program V6 discriminators (from target/idl/onreapp.json)
pub const TAKE_OFFER_DISCRIMINATOR: [u8; 8] = [128, 156, 242, 207, 237, 192, 103, 240];
pub const OFFER_CONFIG_ACCOUNT_DISCRIMINATOR: [u8; 8] = [184, 81, 210, 46, 31, 211, 13, 43];
pub const MANAGED_TOKEN_CONFIG_ACCOUNT_DISCRIMINATOR: [u8; 8] =
    [69, 248, 126, 154, 69, 201, 254, 127];
pub const PRICER_ACCOUNT_DISCRIMINATOR: [u8; 8] = [19, 0, 203, 84, 178, 104, 10, 160];
pub const QUOTER_ACCOUNT_DISCRIMINATOR: [u8; 8] = [210, 248, 33, 55, 31, 128, 211, 20];
pub const FEE_CONFIG_ACCOUNT_DISCRIMINATOR: [u8; 8] = [143, 52, 146, 187, 219, 123, 76, 155];
pub const VAULT_CONFIG_ACCOUNT_DISCRIMINATOR: [u8; 8] = [99, 86, 43, 216, 184, 102, 119, 77];
pub const PROP_AMM_STATE_ACCOUNT_DISCRIMINATOR: [u8; 8] = [199, 83, 38, 74, 186, 240, 58, 139];
pub const SUPPLY_EXCLUSIONS_ACCOUNT_DISCRIMINATOR: [u8; 8] = [66, 169, 63, 254, 229, 135, 85, 27];
pub const BUFFER_STATE_ACCOUNT_DISCRIMINATOR: [u8; 8] = [90, 178, 221, 223, 231, 223, 64, 105];
pub const MANAGED_BUFFER_STATE_ACCOUNT_DISCRIMINATOR: [u8; 8] =
    [160, 43, 104, 10, 81, 38, 108, 208];
