//! NIP-01 events and NIP-44 v2 agree with nostr-tools, the implementation the Intents client uses
//! (`tests/fixtures/nostr.json`, from `tests/fixtures/gen-nostr.mjs`).

use bitcoin::secp256k1::Keypair;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::secp256k1::SecretKey;
use bitcoin::XOnlyPublicKey;
use serde_json::Value as Json;
use std::str::FromStr;
use striker::nostr::nip44;
use striker::nostr::Event;

fn fixture() -> Json {
    serde_json::from_str(include_str!("fixtures/nostr.json")).expect("fixture parses")
}

fn s<'a>(v: &'a Json, k: &str) -> &'a str {
    v[k].as_str()
        .unwrap_or_else(|| panic!("{k} is not a string"))
}

fn secret(v: &Json, k: &str) -> SecretKey {
    SecretKey::from_str(s(v, k)).expect("secret")
}

#[test]
fn conversation_key_is_symmetric_and_matches() {
    let v = fixture();
    let a = secret(&v, "secretA");
    let b = secret(&v, "secretB");
    let pa = XOnlyPublicKey::from_str(s(&v, "pubkeyA")).expect("pubkey");
    let pb = XOnlyPublicKey::from_str(s(&v, "pubkeyB")).expect("pubkey");
    let ab = nip44::conversation_key(&a, &pb);
    assert_eq!(hex::encode(ab), s(&v, "conversationKey"));
    assert_eq!(nip44::conversation_key(&b, &pa), ab);
}

#[test]
fn payloads_match_both_ways() {
    let v = fixture();
    let conv: [u8; 32] = hex::decode(s(&v, "conversationKey"))
        .expect("hex")
        .try_into()
        .expect("32");
    let nonce: [u8; 32] = hex::decode(s(&v, "nonce"))
        .expect("hex")
        .try_into()
        .expect("32");
    for p in v["payloads"].as_array().expect("payloads") {
        let (plain, payload) = (s(p, "plaintext"), s(p, "payload"));
        assert_eq!(
            nip44::encrypt_with_nonce(&conv, plain, &nonce).expect("encrypt"),
            payload
        );
        assert_eq!(nip44::decrypt(&conv, payload).expect("decrypt"), plain);
        let ours = nip44::encrypt(&conv, plain).expect("encrypt");
        assert_eq!(nip44::decrypt(&conv, &ours).expect("decrypt"), plain);
    }
    for pair in v["paddedLengths"].as_array().expect("lengths") {
        let n = pair[0].as_u64().expect("n") as usize;
        assert_eq!(
            nip44::padded_len(n) as u64,
            pair[1].as_u64().expect("len"),
            "padded_len({n})"
        );
    }
}

#[test]
fn tampered_payloads_are_refused() {
    let v = fixture();
    let conv: [u8; 32] = hex::decode(s(&v, "conversationKey"))
        .expect("hex")
        .try_into()
        .expect("32");
    let payload = s(&v["payloads"][1], "payload");
    let mut chars: Vec<char> = payload.chars().collect();
    let i = chars.len() / 2;
    chars[i] = if chars[i] == 'A' { 'B' } else { 'A' };
    let tampered: String = chars.into_iter().collect();
    assert!(nip44::decrypt(&conv, &tampered).is_err());
    let mut other = conv;
    other[0] ^= 1;
    assert!(nip44::decrypt(&other, payload).is_err());
}

#[test]
fn events_match_nostr_tools() {
    let v = fixture();
    let theirs: Event = serde_json::from_value(v["event"].clone()).expect("event");
    assert!(theirs.verify());
    // Same id for the same fields (the signature differs: BIP340 aux randomness).
    let keypair = Keypair::from_secret_key(&Secp256k1::new(), &secret(&v, "secretA"));
    let ours = Event::sign(
        &keypair,
        theirs.kind,
        theirs.created_at,
        theirs.tags.clone(),
        theirs.content.clone(),
    )
    .expect("sign");
    assert_eq!(ours.id, theirs.id);
    assert_eq!(ours.pubkey, theirs.pubkey);
    assert!(ours.verify());
    assert_eq!(
        theirs.tag_values("p").collect::<Vec<_>>(),
        vec![s(&v, "pubkeyB")]
    );

    let mut forged = theirs;
    forged.content.push('x');
    assert!(!forged.verify());
    let mut resigned = ours;
    resigned.pubkey = s(&v, "pubkeyB").into();
    assert!(!resigned.verify());
}
