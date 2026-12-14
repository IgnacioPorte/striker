//! The Rust loader reproduces `contracts/vectors/offer.json`, written by the TypeScript side
//! (`contracts/gen-vectors.ts`), byte for byte.

use bitcoin::secp256k1::Keypair;
use bitcoin::secp256k1::PublicKey;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::secp256k1::SecretKey;
use bitcoin::Network;
use bitcoin::XOnlyPublicKey;
use serde_json::Value as Json;
use std::str::FromStr;
use striker_contracts::offer::encode_quote;
use striker_contracts::offer::quote_digest;
use striker_contracts::offer::quote_tag_hash;
use striker_contracts::offer::sign_quote;
use striker_contracts::offer::Offer;
use striker_contracts::offer::Quote;
use striker_contracts::offer::QuoteTerms;
use striker_contracts::offer::RenewTerms;
use striker_contracts::offer::Side;
use striker_contracts::offer::MAX_FEE;
use striker_contracts::Operator;

fn vectors() -> Json {
    serde_json::from_str(include_str!("../../../contracts/vectors/offer.json"))
        .expect("vectors parse")
}

fn s<'a>(v: &'a Json, path: &str) -> &'a str {
    path.split('.')
        .fold(v, |v, k| &v[k])
        .as_str()
        .unwrap_or_else(|| panic!("vector {path} is not a string"))
}

fn n(v: &Json, path: &str) -> u64 {
    s(v, path)
        .parse()
        .unwrap_or_else(|_| panic!("vector {path} is not a number"))
}

fn offer(v: &Json) -> Offer {
    offer_with(v, s(v, "inputs.asset"), n(v, "inputs.maxFee"))
}

/// The vectors' instance with only the asset and the renewal's fee cap changed.
fn offer_with(v: &Json, asset: &str, max_fee: u64) -> Offer {
    try_offer(v, asset, max_fee).expect("offer instantiates")
}

// A malformed vector panics, as everywhere in this test; the result is `Offer::new`'s alone.
#[allow(clippy::unwrap_in_result)]
fn try_offer(
    v: &Json,
    asset: &str,
    max_fee: u64,
) -> Result<Offer, striker_contracts::loader::Error> {
    let operator = Operator {
        key: XOnlyPublicKey::from_str(s(v, "inputs.operatorKey")).expect("operator key"),
        exit_delay_seconds: n(v, "inputs.exitDelaySeconds") as u32,
    };
    Offer::new(
        QuoteTerms {
            asset: asset.into(),
            ..terms(v)
        },
        RenewTerms {
            striker: PublicKey::from_str(s(v, "inputs.striker")).expect("striker key"),
            renew_window: n(v, "inputs.renewWindow") as i64,
            max_fee,
        },
        operator,
        Network::Regtest,
    )
}

fn terms(v: &Json) -> QuoteTerms {
    QuoteTerms {
        maker: XOnlyPublicKey::from_str(s(v, "inputs.maker")).expect("maker key"),
        epoch: n(v, "inputs.epoch"),
        asset: s(v, "inputs.asset").into(),
    }
}

fn quote(v: &Json, at: &str) -> Quote {
    let f = |field: &str| n(v, &format!("{at}.fields.{field}"));
    Quote {
        side: if f("side") == 0 {
            Side::SellBtc
        } else {
            Side::BuyBtc
        },
        rate_num: f("rateNum"),
        rate_den: f("rateDen"),
        floor: f("floor"),
        min_fill: f("minFill"),
        expiry: f("expiry"),
    }
}

/// Arkade Scripts, leaves in tree order, pkScript and address of `o` against the vectors at `at`
/// (`v` itself or a sub-object such as `highGroupIndex`).
fn check_instance(o: &Offer, at: &Json) {
    let scripts = at["arkadeScripts"].as_object().expect("arkadeScripts");
    assert_eq!(scripts.len(), o.instance.arkade.len());
    for (name, expected) in scripts {
        assert_eq!(
            hex::encode(o.instance.arkade[name].as_bytes()),
            expected.as_str().unwrap_or_default(),
            "{name}"
        );
    }

    let expected: Vec<(String, String)> = at["leaves"]
        .as_array()
        .expect("leaves")
        .iter()
        .map(|l| {
            (
                l["name"].as_str().unwrap_or_default().into(),
                l["script"].as_str().unwrap_or_default().into(),
            )
        })
        .collect();
    let actual: Vec<(String, String)> = o
        .instance
        .leaves
        .iter()
        .map(|(n, s)| (n.clone(), hex::encode(s.as_bytes())))
        .collect();
    assert_eq!(actual, expected);
    for (name, _) in &expected {
        o.instance
            .leaf(name)
            .expect("every leaf has a control block");
    }

    assert_eq!(
        hex::encode(o.instance.script_pubkey().as_bytes()),
        s(at, "pkScript")
    );
    assert_eq!(o.instance.address().encode(), s(at, "address"));
}

#[test]
fn arkade_scripts_leaves_pk_script_and_address() {
    let v = vectors();
    check_instance(&offer(&v), &v);
}

/// Group index 0x8000 needs a three-byte script number: both loaders must push it the same way.
#[test]
fn asset_group_index_at_the_script_number_sign_boundary() {
    let v = vectors();
    let high = &v["highGroupIndex"];
    let asset = s(high, "asset");
    assert!(asset.ends_with("0080"), "group index 0x8000 (u16 LE)");
    let o = offer_with(&v, asset, n(&v, "inputs.maxFee"));
    check_instance(&o, high);
    let t = QuoteTerms {
        asset: asset.into(),
        ..terms(&v)
    };
    assert_eq!(
        hex::encode(quote_tag_hash(&t, Side::SellBtc).expect("tag")),
        s(high, "quoteTagHash.sellBtc")
    );
    assert_eq!(
        hex::encode(quote_tag_hash(&t, Side::BuyBtc).expect("tag")),
        s(high, "quoteTagHash.buyBtc")
    );
}

/// A non-zero `maxFee` is pushed into the renew script; only that script, the tree and the
/// address change.
#[test]
fn renewal_fee_cap() {
    let v = vectors();
    let capped = &v["nonZeroMaxFee"];
    let max_fee = n(capped, "maxFee");
    assert!(max_fee > 0);
    let o = offer_with(&v, s(&v, "inputs.asset"), max_fee);
    check_instance(&o, capped);
    assert_ne!(
        s(capped, "arkadeScripts.renew"),
        s(&v, "arkadeScripts.renew")
    );
    assert_eq!(
        s(capped, "arkadeScripts.sellBtc"),
        s(&v, "arkadeScripts.sellBtc")
    );
}

/// `maxFee` is range-checked like the other fields: at most Bitcoin's supply in sats.
#[test]
fn max_fee_out_of_range_is_refused() {
    let v = vectors();
    let asset = s(&v, "inputs.asset");
    for bad in [MAX_FEE + 1, u64::MAX] {
        assert!(try_offer(&v, asset, bad).is_err(), "max fee {bad} accepted");
    }
    assert!(try_offer(&v, asset, MAX_FEE).is_ok());
}

#[test]
fn quote_tags() {
    let v = vectors();
    let t = terms(&v);
    assert_eq!(
        hex::encode(quote_tag_hash(&t, Side::SellBtc).expect("tag")),
        s(&v, "quoteTagHash.sellBtc")
    );
    assert_eq!(
        hex::encode(quote_tag_hash(&t, Side::BuyBtc).expect("tag")),
        s(&v, "quoteTagHash.buyBtc")
    );
}

/// The quote at `at` (`quote`: sell the asset, `quoteSellBtc`): encoding, digest, signature and
/// fill witness.
fn check_quote(v: &Json, at: &str, side: Side) {
    let t = terms(v);
    let q = quote(v, at);
    assert_eq!(q.side, side, "{at} is a quote for {side:?}");
    let message = encode_quote(&q).expect("quote encodes");
    assert_eq!(hex::encode(&message), s(v, &format!("{at}.encoded")));
    assert_eq!(
        hex::encode(quote_digest(&t, q.side, &message).expect("digest")),
        s(v, &format!("{at}.digest"))
    );

    let secret = SecretKey::from_str(s(v, &format!("{at}.makerSecret"))).expect("maker secret");
    let maker = Keypair::from_secret_key(&Secp256k1::new(), &secret);
    let (signed, signature) = sign_quote(&t, &q, &maker, &[0; 32]).expect("signs");
    assert_eq!(signed, message);
    assert_eq!(
        hex::encode(signature.serialize()),
        s(v, &format!("{at}.signatureAuxZero"))
    );

    let witness: Vec<String> = offer(v)
        .fill_witness(q.side, &message, &signature)
        .expect("witness")
        .iter()
        .map(hex::encode)
        .collect();
    let expected: Vec<String> = v[at]["fillWitness"]
        .as_array()
        .expect("fillWitness")
        .iter()
        .map(|w| w.as_str().unwrap_or_default().into())
        .collect();
    assert_eq!(witness, expected);
}

#[test]
fn buy_btc_quote_digest_signature_and_witness() {
    check_quote(&vectors(), "quote", Side::BuyBtc);
}

#[test]
fn sell_btc_quote_digest_signature_and_witness() {
    check_quote(&vectors(), "quoteSellBtc", Side::SellBtc);
}

#[test]
fn the_embedded_artifact_is_the_checked_in_one() {
    let on_disk = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/offer.json"
    ))
    .expect("read");
    assert_eq!(striker_contracts::OFFER_ARTIFACT, on_disk);
}
