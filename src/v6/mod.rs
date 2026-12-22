//! Program V6 modular offers (`take_offer`), next to the v5 path in
//! [`crate::trading_venue`].
//!
//! Each direction of the pair is its own on-chain `OfferConfig`, whose address OnRe
//! provides. [`OnreV6Venue`] combines the two, quotes them off chain and builds the
//! instruction.
pub mod accounts;
mod offer;
mod venue;

pub use offer::{ModularOffer, ModularStatus};
pub use venue::OnreV6Venue;
