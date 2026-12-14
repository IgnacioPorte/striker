//! The maker's configuration: one JSON file (crates/maker/README.md). The maker re-reads it while
//! it runs, so a new price takes effect without a restart.

use ark_core::asset::AssetId;
use bitcoin::key::Keypair;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::secp256k1::SecretKey;
use serde::Deserialize;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use striker_common::error::Context;
use striker_common::wire::parse_amount;
use striker_common::wire::Rate;
use striker_common::Error;
use striker_common::Result;

/// Default lifetime of a signed quote, in seconds.
pub const QUOTE_TTL_SECS: u64 = 600;
/// Default interval between checks of the quotes, the book and the config file, in seconds.
pub const POLL_SECS: u64 = 5;
/// Default cap, in sats, on what a renewal of the offer may pay arkd as intent fee: Ark Labs'
/// wallet uses the same for its delegated renewals.
pub const MAX_FEE: u64 = 1000;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct File {
    /// arkd's gRPC URL.
    pub ark_url: String,
    /// Striker's API base URL (`http://host:port`; TLS terminates in a proxy in front of it).
    pub striker_url: String,
    /// The maker key, 32 bytes hex.
    pub secret_hex: String,
    /// The SQLite store; created if missing. A relative path is relative to the config file.
    pub db: PathBuf,
    pub quote_ttl_secs: Option<u64>,
    /// Re-sign quotes at half their lifetime (default true). False: a quote stands until it
    /// expires and the offer then leaves Striker's book; a price change still re-signs.
    pub refresh_quotes: Option<bool>,
    pub poll_secs: Option<u64>,
    pub offers: Vec<OfferFile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OfferFile {
    pub asset_id: String,
    /// At least `num/den` sats per asset base unit sold.
    pub rate: Rate,
    /// Smallest fill, in asset base units.
    pub min_fill: String,
    /// Liquidity moved into the offer when it is first rested.
    pub sats: String,
    pub units: String,
    /// The most sats a renewal may take from the offer's coin as arkd's fee (default 1000).
    pub max_fee: Option<String>,
}

/// A parsed, checked configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub ark_url: String,
    pub striker_url: String,
    pub keypair: Keypair,
    pub db: PathBuf,
    pub quote_ttl_secs: u64,
    pub refresh_quotes: bool,
    pub poll_secs: u64,
    pub offers: Vec<OfferConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferConfig {
    pub asset: AssetId,
    pub price: Price,
    pub sats: u64,
    pub units: u64,
    pub max_fee: u64,
}

/// What a quote says about price; a change re-signs the quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Price {
    pub rate_num: u64,
    pub rate_den: u64,
    pub min_fill: u64,
}

fn amount(s: &str, what: &str) -> Result<u64> {
    parse_amount(s).context(format!("{what}: not an amount"))
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).context(format!("read {}", path.display()))?;
        let mut c = Self::parse(&text)?;
        if c.db.is_relative() {
            if let Some(dir) = path.parent() {
                c.db = dir.join(&c.db);
            }
        }
        Ok(c)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let f: File = serde_json::from_str(text).context("maker config")?;
        let sk = SecretKey::from_str(&f.secret_hex).context("secretHex")?;
        let quote_ttl_secs = f.quote_ttl_secs.unwrap_or(QUOTE_TTL_SECS);
        let refresh_quotes = f.refresh_quotes.unwrap_or(true);
        // Striker matches only quotes that outlive the round by a minute; renewing at half the TTL
        // needs at least that much left. A quote that is never renewed still has to outlive an
        // RFQ's validity (30 s) plus that minute to be quoted at all.
        let min_ttl = if refresh_quotes { 180 } else { 120 };
        if quote_ttl_secs < min_ttl {
            return Err(Error(format!("quoteTtlSecs must be at least {min_ttl}")));
        }
        let mut offers: Vec<OfferConfig> = vec![];
        for (i, o) in f.offers.iter().enumerate() {
            let what = |field: &str| format!("offers[{i}].{field}");
            let offer = OfferConfig {
                asset: AssetId::from_str(&o.asset_id).context(what("assetId"))?,
                price: Price {
                    rate_num: amount(&o.rate.num, &what("rate.num"))?,
                    rate_den: amount(&o.rate.den, &what("rate.den"))?,
                    min_fill: amount(&o.min_fill, &what("minFill"))?,
                },
                sats: amount(&o.sats, &what("sats"))?,
                units: amount(&o.units, &what("units"))?,
                max_fee: match &o.max_fee {
                    Some(f) => amount(f, &what("maxFee"))?,
                    None => MAX_FEE,
                },
            };
            let p = offer.price;
            if p.rate_num == 0 || p.rate_den == 0 || p.min_fill == 0 {
                return Err(Error(format!(
                    "{}: rate and minFill must be positive",
                    what("")
                )));
            }
            if offer.max_fee > striker_contracts::offer::MAX_FEE {
                return Err(Error(format!("{}: out of range", what("maxFee"))));
            }
            if offers.iter().any(|x| x.asset == offer.asset) {
                return Err(Error(format!("{}: one offer per asset", what("assetId"))));
            }
            offers.push(offer);
        }
        Ok(Self {
            ark_url: f.ark_url,
            striker_url: f.striker_url,
            keypair: Keypair::from_secret_key(&Secp256k1::new(), &sk),
            db: f.db,
            quote_ttl_secs,
            refresh_quotes,
            poll_secs: f.poll_secs.unwrap_or(POLL_SECS).max(1),
            offers,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASSET: &str = "0000000000000000000000000000000000000000000000000000000000000001\
                         0000";

    fn config(extra: &str) -> String {
        format!(
            r#"{{"arkUrl":"http://a","strikerUrl":"http://s","secretHex":"{}","db":"m.sqlite",{extra}
            "offers":[{{"assetId":"{ASSET}","rate":{{"num":"1","den":"100000"}},
            "minFill":"1","sats":"100000","units":"5"}}]}}"#,
            "01".repeat(32)
        )
    }

    #[test]
    fn parses_a_config_with_defaults() {
        let c = Config::parse(&config("")).expect("parses");
        assert_eq!(c.quote_ttl_secs, QUOTE_TTL_SECS);
        assert_eq!(c.offers[0].price.rate_den, 100_000);
        assert_eq!(c.offers[0].units, 5);
        assert_eq!(c.offers[0].max_fee, MAX_FEE);
    }

    #[test]
    fn reads_a_max_fee_per_offer() {
        let with = |fee: &str| {
            config("").replace(
                r#""units":"5""#,
                &format!(r#""units":"5","maxFee":"{fee}""#),
            )
        };
        let c = Config::parse(&with("0")).expect("parses");
        assert_eq!(c.offers[0].max_fee, 0);
        assert!(Config::parse(&with("-1")).is_err());
        assert!(Config::parse(&with("2100000000000001")).is_err());
    }

    #[test]
    fn refuses_unknown_fields_and_short_ttls() {
        assert!(Config::parse(&config(r#""typo":1,"#)).is_err());
        assert!(Config::parse(&config(r#""quoteTtlSecs":60,"#)).is_err());
    }
}
