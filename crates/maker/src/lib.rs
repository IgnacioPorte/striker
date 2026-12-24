//! A Striker maker: a plain Ark wallet that rests liquidity in offer covenants
//! (`contracts/offer.ark`) and signs quotes on them. It depends on `striker-common`, never on the
//! server crate.
//!
//! - [`wallet`]: the maker's wallet, its offer covenant, funding the offer and signing quotes.
//! - [`service`]: the standalone maker (`striker-maker`): rests offers with Striker over its API
//!   ([`api`]) and keeps their quotes fresh, as configured ([`config`]).
//! - [`store`]: its SQLite store, so a restarted maker resumes its offers.

pub mod api;
pub mod config;
mod reports;
pub mod service;
pub mod store;
mod verified;
pub mod wallet;

use striker_contracts::offer::Side;

/// The side makers quote: they sell the asset for sats (Striker's taker orders spend this leaf).
pub const SIDE: Side = Side::BuyBtc;
