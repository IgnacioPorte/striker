//! Striker's covenants, shared with TypeScript: both load the same `arkadec` artifacts from
//! `contracts/` and must reproduce `contracts/vectors/` byte for byte.

pub mod deposit;
pub mod loader;
pub mod offer;

pub use loader::Artifact;
pub use loader::Instance;
pub use loader::Operator;
pub use loader::Value;

/// `contracts/offer.json`, compiled from `contracts/offer.ark` by arkadec 0.2.0.
pub const OFFER_ARTIFACT: &str = include_str!("../../../contracts/offer.json");
