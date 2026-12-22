#![cfg_attr(not(test), no_std)]

pub mod buy;
pub mod constants;
pub mod error;
pub mod hard_wall;
mod hard_wall_math;
mod math_utils;
pub mod modular;
pub mod pricing;
pub mod sell;
pub mod types;

pub use constants::*;
pub use error::PricingError;
pub use pricing::*;
pub use types::{DampeningState, PriceVector};
