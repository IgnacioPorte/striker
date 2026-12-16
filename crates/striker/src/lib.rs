//! Striker: matches takers against makers' resting offers (`contracts/offer.ark`) and settles each
//! round in one Arkade transaction that every taker checks and signs itself (docs/api.md).
//!
//! - [`order`]: order authentication (canonical JSON, BIP340) and validation against arkd.
//! - [`book`]: resting offers and matching (best rate first, fee included).
//! - [`round`]: building, collecting signatures for, and settling one round.
//! - [`api`]: the HTTP + WebSocket API (axum); makers rest offers through it ([`offers`]).
//! - [`events`]: the public log of trades and renewals, stored and replayed by cursor.
//! - [`renew`]: renews resting offer coins before they expire, through arkd batches.
//! - [`rfq`]: the Arkade Intents solver (Taker A) over Nostr ([`nostr`]); funded deposits join the
//!   same rounds.
//! - [`persist`]: what of the state survives a restart, written to Postgres through [`store`].
//!
//! [`ark`], [`indexer`], [`wire`] and [`error`] live in `striker-common`, shared with the maker
//! (`crates/maker`), and are re-exported here under their old paths.

pub mod api;
pub mod book;
pub mod canonical;
pub mod events;
pub mod nostr;
pub mod offers;
pub mod order;
pub mod persist;
pub mod renew;
pub mod rfq;
pub mod round;
pub mod store;

pub use striker_common::ark;
pub use striker_common::error;
pub use striker_common::indexer;
pub use striker_common::wire;
pub use striker_common::Error;
pub use striker_common::Result;
