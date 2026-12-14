//! What Striker (`crates/striker`) and its makers (`crates/maker`) share, so neither depends on
//! the other:
//!
//! - [`ark`]: arkd over gRPC (connect, submit and finalize, PSBT signing helpers).
//! - [`indexer`]: arkd's indexer.
//! - [`wire`]: the Striker API's wire types (docs/api.md), for the server and its clients.
//! - [`error`]: the error type both use.

pub mod ark;
pub mod error;
pub mod indexer;
pub mod wire;

/// Seconds before an offer coin's expiry from which Striker may renew it: the `renewWindow` of
/// every offer Striker accepts (`contracts/offer.ark`).
pub const RENEW_WINDOW: i64 = 43_200;

pub use error::Error;
pub use error::Result;
