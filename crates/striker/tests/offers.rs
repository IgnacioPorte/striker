//! `POST /v1/offers` checks (docs/api.md §3.1), offline: a maker's submission is accepted only
//! with its own quote signature and Striker's renew terms.

use bitcoin::key::Keypair;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::secp256k1::SecretKey;
use bitcoin::Network;
use striker::offers::verify_submission;
use striker::wire;
use striker_contracts::offer::sign_quote;
use striker_contracts::offer::Quote;
use striker_contracts::offer::QuoteTerms;
use striker_contracts::offer::Side;
use striker_contracts::Operator;

const ASSET: &str = "8c8922a605959c4f4d07ee903a52bc6e2dd2eb3315644c3d2bcd2b8743847c030000";
const NOW: u64 = 1_800_000_000;

fn key(b: u8) -> Keypair {
    let sk = SecretKey::from_slice(&[b; 32]).expect("valid key");
    Keypair::from_secret_key(&Secp256k1::new(), &sk)
}

fn operator() -> Operator {
    Operator {
        key: key(9).x_only_public_key().0,
        exit_delay_seconds: 1024,
    }
}

fn submission(maker: &Keypair, striker: &Keypair, expiry: u64) -> wire::OfferSubmission {
    let terms = QuoteTerms {
        maker: maker.x_only_public_key().0,
        epoch: 0,
        asset: ASSET.into(),
    };
    let quote = Quote {
        side: Side::BuyBtc,
        rate_num: 1,
        rate_den: 100_000,
        floor: 0,
        min_fill: 1,
        expiry,
    };
    let (message, sig) = sign_quote(&terms, &quote, maker, &[7; 32]).expect("signs");
    wire::OfferSubmission {
        maker: terms.maker.to_string(),
        epoch: "0".into(),
        asset: ASSET.into(),
        renew: wire::BookRenew {
            striker: striker.public_key().to_string(),
            window: "43200".into(),
            max_fee: "1000".into(),
        },
        quote: wire::BookQuote {
            side: "buyBtc".into(),
            rate: wire::Rate {
                num: "1".into(),
                den: "100000".into(),
            },
            floor: "0".into(),
            min_fill: "1".into(),
            expiry: expiry.to_string(),
            message: hex::encode(message),
            signature: hex::encode(sig.serialize()),
        },
    }
}

fn verify(sub: &wire::OfferSubmission, striker: &Keypair) -> Result<(), &'static str> {
    verify_submission(
        sub,
        &striker.public_key(),
        striker_common::RENEW_WINDOW,
        operator(),
        Network::Regtest,
        NOW,
    )
    .map(|_| ())
    .map_err(|r| r.code)
}

#[test]
fn accepts_a_maker_signed_quote_on_strikers_terms() {
    let (maker, striker) = (key(1), key(2));
    let v = verify_submission(
        &submission(&maker, &striker, NOW + 600),
        &striker.public_key(),
        striker_common::RENEW_WINDOW,
        operator(),
        Network::Regtest,
        NOW,
    )
    .expect("accepted");
    assert_eq!(v.quote.expiry, NOW + 600);
    assert_eq!(v.offer.quote_terms.maker, maker.x_only_public_key().0);
    assert_eq!(v.offer.renew_terms.max_fee, 1000);
}

#[test]
fn refuses_tampered_or_foreign_submissions() {
    let (maker, striker) = (key(1), key(2));
    let good = submission(&maker, &striker, NOW + 600);

    let mut s = good.clone();
    s.quote.rate.den = "200000".into();
    assert_eq!(
        verify(&s, &striker),
        Err("invalid_offer"),
        "fields differ from the message"
    );

    let mut s = submission(&maker, &striker, NOW + 600);
    s.maker = key(3).x_only_public_key().0.to_string();
    assert_eq!(
        verify(&s, &striker),
        Err("unauthorized"),
        "signed by someone else"
    );

    assert_eq!(
        verify(&good, &key(4)),
        Err("invalid_offer"),
        "renewable by another Striker"
    );

    let mut s = good.clone();
    s.renew.window = "60".into();
    assert_eq!(
        verify(&s, &striker),
        Err("invalid_offer"),
        "another renew window"
    );

    for bad in ["", "-1", "01", "2100000000000001"] {
        let mut s = good.clone();
        s.renew.max_fee = bad.into();
        assert_eq!(
            verify(&s, &striker),
            Err("invalid_offer"),
            "renew.maxFee {bad:?}"
        );
    }

    let s = submission(&maker, &striker, NOW + 30);
    assert_eq!(verify(&s, &striker), Err("quote_expired"));

    let mut s = good;
    s.quote.side = "sellBtc".into();
    assert_eq!(verify(&s, &striker), Err("unsupported"));
}
