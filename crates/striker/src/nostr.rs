//! Just enough Nostr for the RFQ solver: NIP-01 events signed with BIP340, NIP-44 v2 encryption,
//! and a reconnecting relay pool. `tests/nostr.rs` checks both against nostr-tools.

use crate::error::Context;
use crate::Result;
use bitcoin::base64::engine::general_purpose::STANDARD as BASE64;
use bitcoin::base64::Engine;
use bitcoin::hashes::hmac;
use bitcoin::hashes::sha256;
use bitcoin::hashes::Hash;
use bitcoin::hashes::HashEngine;
use bitcoin::secp256k1::ecdh;
use bitcoin::secp256k1::schnorr;
use bitcoin::secp256k1::Keypair;
use bitcoin::secp256k1::Message;
use bitcoin::secp256k1::Parity;
use bitcoin::secp256k1::PublicKey;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::secp256k1::SecretKey;
use bitcoin::XOnlyPublicKey;
use futures::SinkExt;
use futures::StreamExt;
use serde::Deserialize;
use serde::Serialize;
use std::str::FromStr;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::sync::mpsc;

/// A NIP-01 event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Event {
    pub id: String,
    pub pubkey: String,
    pub created_at: u64,
    pub kind: u32,
    pub tags: Vec<Vec<String>>,
    pub content: String,
    pub sig: String,
}

/// SHA256 of `[0, pubkey, created_at, kind, tags, content]` (NIP-01).
fn event_id(
    pubkey: &str,
    created_at: u64,
    kind: u32,
    tags: &[Vec<String>],
    content: &str,
) -> Result<[u8; 32]> {
    let canonical = serde_json::to_string(&(0, pubkey, created_at, kind, tags, content))
        .context("event json")?;
    Ok(sha256::Hash::hash(canonical.as_bytes()).to_byte_array())
}

impl Event {
    pub fn sign(
        keypair: &Keypair,
        kind: u32,
        created_at: u64,
        tags: Vec<Vec<String>>,
        content: String,
    ) -> Result<Self> {
        let pubkey = keypair.x_only_public_key().0.to_string();
        let id = event_id(&pubkey, created_at, kind, &tags, &content)?;
        let sig = Secp256k1::new().sign_schnorr(&Message::from_digest(id), keypair);
        Ok(Self {
            id: hex::encode(id),
            pubkey,
            created_at,
            kind,
            tags,
            content,
            sig: sig.to_string(),
        })
    }

    /// The id commits to the content and the signature is the author's.
    pub fn verify(&self) -> bool {
        let check = || -> Result<()> {
            let id = event_id(
                &self.pubkey,
                self.created_at,
                self.kind,
                &self.tags,
                &self.content,
            )?;
            if hex::encode(id) != self.id {
                return Err(crate::Error::msg("id mismatch"));
            }
            let key = XOnlyPublicKey::from_str(&self.pubkey).context("pubkey")?;
            let sig = schnorr::Signature::from_str(&self.sig).context("sig")?;
            Secp256k1::verification_only()
                .verify_schnorr(&sig, &Message::from_digest(id), &key)
                .context("signature")
        };
        check().is_ok()
    }

    pub fn author(&self) -> Result<XOnlyPublicKey> {
        XOnlyPublicKey::from_str(&self.pubkey).context("event pubkey")
    }

    /// Values of the tags named `name` (their first value).
    pub fn tag_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.tags
            .iter()
            .filter(move |t| t.first().map(String::as_str) == Some(name))
            .filter_map(|t| t.get(1).map(String::as_str))
    }
}

/// NIP-44 version 2: ECDH → HKDF-SHA256 → ChaCha20 + HMAC-SHA256, padded, base64.
pub mod nip44 {
    use super::*;
    use chacha20::cipher::KeyIvInit;
    use chacha20::cipher::StreamCipher;
    use chacha20::ChaCha20;

    const SALT: &[u8] = b"nip44-v2";
    const VERSION: u8 = 2;
    pub const MAX_PLAINTEXT: usize = 65_535;

    fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
        let mut engine = hmac::HmacEngine::<sha256::Hash>::new(key);
        for p in parts {
            engine.input(p);
        }
        hmac::Hmac::<sha256::Hash>::from_engine(engine).to_byte_array()
    }

    /// HKDF-extract(salt = "nip44-v2", ikm = the shared point's x coordinate).
    pub fn conversation_key(secret: &SecretKey, peer: &XOnlyPublicKey) -> [u8; 32] {
        let point = ecdh::shared_secret_point(
            &PublicKey::from_x_only_public_key(*peer, Parity::Even),
            secret,
        );
        hmac_sha256(SALT, &[&point[..32]])
    }

    /// HKDF-expand(conversation key, info = nonce, 76): ChaCha key, ChaCha nonce, HMAC key.
    fn message_keys(conversation: &[u8; 32], nonce: &[u8; 32]) -> ([u8; 32], [u8; 12], [u8; 32]) {
        let mut okm = Vec::with_capacity(96);
        let mut t: Vec<u8> = vec![];
        for i in 1u8..=3 {
            t = hmac_sha256(conversation, &[&t, nonce, &[i]]).to_vec();
            okm.extend_from_slice(&t);
        }
        let mut key = [0u8; 32];
        let mut iv = [0u8; 12];
        let mut mac = [0u8; 32];
        key.copy_from_slice(&okm[0..32]);
        iv.copy_from_slice(&okm[32..44]);
        mac.copy_from_slice(&okm[44..76]);
        (key, iv, mac)
    }

    pub fn padded_len(len: usize) -> usize {
        if len <= 32 {
            return 32;
        }
        let next_power = 1usize << (usize::BITS - (len - 1).leading_zeros());
        let chunk = if next_power <= 256 {
            32
        } else {
            next_power / 8
        };
        chunk * ((len - 1) / chunk + 1)
    }

    fn chacha(key: &[u8; 32], iv: &[u8; 12], data: &mut [u8]) {
        let mut cipher = ChaCha20::new(key.into(), iv.into());
        cipher.apply_keystream(data);
    }

    /// Encrypts with an explicit nonce (random in production, fixed in tests).
    pub fn encrypt_with_nonce(
        conversation: &[u8; 32],
        plaintext: &str,
        nonce: &[u8; 32],
    ) -> Result<String> {
        let bytes = plaintext.as_bytes();
        if bytes.is_empty() || bytes.len() > MAX_PLAINTEXT {
            return Err(crate::Error::msg("nip44: plaintext length out of range"));
        }
        let (key, iv, mac_key) = message_keys(conversation, nonce);
        let mut padded = vec![0u8; 2 + padded_len(bytes.len())];
        padded[..2].copy_from_slice(&(bytes.len() as u16).to_be_bytes());
        padded[2..2 + bytes.len()].copy_from_slice(bytes);
        chacha(&key, &iv, &mut padded);
        let mac = hmac_sha256(&mac_key, &[nonce, &padded]);
        let mut payload = vec![VERSION];
        payload.extend_from_slice(nonce);
        payload.extend_from_slice(&padded);
        payload.extend_from_slice(&mac);
        Ok(BASE64.encode(payload))
    }

    pub fn encrypt(conversation: &[u8; 32], plaintext: &str) -> Result<String> {
        use bitcoin::secp256k1::rand::RngCore;
        let mut nonce = [0u8; 32];
        bitcoin::secp256k1::rand::thread_rng().fill_bytes(&mut nonce);
        encrypt_with_nonce(conversation, plaintext, &nonce)
    }

    pub fn decrypt(conversation: &[u8; 32], payload: &str) -> Result<String> {
        if payload.is_empty() || payload.starts_with('#') {
            return Err(crate::Error::msg("nip44: unknown encoding"));
        }
        if payload.len() < 132 || payload.len() > 87_472 {
            return Err(crate::Error::msg("nip44: invalid payload size"));
        }
        let data = BASE64.decode(payload).context("nip44 base64")?;
        if data.len() < 99 || data.len() > 65_603 || data[0] != VERSION {
            return Err(crate::Error::msg("nip44: invalid payload"));
        }
        let mut nonce = [0u8; 32];
        nonce.copy_from_slice(&data[1..33]);
        let (ciphertext, mac) = data[33..].split_at(data.len() - 33 - 32);
        let (key, iv, mac_key) = message_keys(conversation, &nonce);
        let expected = hmac_sha256(&mac_key, &[&nonce, ciphertext]);
        // Constant time: fold every byte's difference.
        if expected
            .iter()
            .zip(mac)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            != 0
        {
            return Err(crate::Error::msg("nip44: invalid MAC"));
        }
        let mut padded = ciphertext.to_vec();
        chacha(&key, &iv, &mut padded);
        let len = usize::from(u16::from_be_bytes([padded[0], padded[1]]));
        if len == 0 || padded.len() != 2 + padded_len(len) {
            return Err(crate::Error::msg("nip44: invalid padding"));
        }
        String::from_utf8(padded[2..2 + len].to_vec()).context("nip44 utf-8")
    }
}

/// Subscribes to one filter on every relay and publishes to all of them; reconnects on its own.
/// Events arrive once per relay that has them: deduplicate by id.
pub struct Relays {
    outbox: broadcast::Sender<String>,
}

impl Relays {
    /// `filter` is a NIP-01 filter; `since` is refreshed on every (re)connect so a relay does not
    /// replay what an earlier connection already delivered.
    pub fn connect(
        urls: &[String],
        filter: serde_json::Value,
        inbox: mpsc::UnboundedSender<Event>,
        log: impl Fn(String) + Send + Sync + Clone + 'static,
    ) -> Self {
        let (outbox, _) = broadcast::channel(256);
        for url in urls {
            let url = url.clone();
            let filter = filter.clone();
            let inbox = inbox.clone();
            let outbox = outbox.subscribe();
            let log = log.clone();
            tokio::spawn(relay_task(url, filter, inbox, outbox, log));
        }
        Self { outbox }
    }

    pub fn publish(&self, event: &Event) -> Result<()> {
        let text = serde_json::to_string(&("EVENT", event)).context("event json")?;
        // No receivers means no relay is configured; nothing to do.
        let _ = self.outbox.send(text);
        Ok(())
    }
}

async fn relay_task(
    url: String,
    filter: serde_json::Value,
    inbox: mpsc::UnboundedSender<Event>,
    mut outbox: broadcast::Receiver<String>,
    log: impl Fn(String),
) {
    let mut backoff = Duration::from_millis(250);
    let mut since: Option<u64> = None;
    loop {
        match session(&url, &filter, since, &inbox, &mut outbox).await {
            Ok(()) => return, // the solver stopped
            Err(e) => log(format!("relay {url}: {e}; reconnecting")),
        }
        since = Some(crate::ark::now_ms() / 1000);
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

/// One connection: REQ, then relay events in and our events out until either side closes.
async fn session(
    url: &str,
    filter: &serde_json::Value,
    since: Option<u64>,
    inbox: &mpsc::UnboundedSender<Event>,
    outbox: &mut broadcast::Receiver<String>,
) -> Result<()> {
    use tokio_tungstenite::tungstenite::Message as Ws;
    let (mut ws, _) = tokio_tungstenite::connect_async(url)
        .await
        .context("connect")?;
    let mut filter = filter.clone();
    if let (Some(s), Some(f)) = (since, filter.as_object_mut()) {
        f.insert("since".into(), s.into());
    }
    let req = serde_json::to_string(&("REQ", "striker", filter)).context("REQ json")?;
    ws.send(Ws::text(req)).await.context("send REQ")?;
    loop {
        tokio::select! {
            m = ws.next() => {
                let Some(m) = m else { return Err(crate::Error::msg("closed")) };
                let text = match m.context("read")? {
                    Ws::Text(t) => t.to_string(),
                    Ws::Ping(p) => { ws.send(Ws::Pong(p)).await.context("pong")?; continue }
                    Ws::Close(_) => return Err(crate::Error::msg("closed by relay")),
                    Ws::Binary(_) | Ws::Pong(_) | Ws::Frame(_) => continue,
                };
                // ["EVENT", <sub>, <event>]; NOTICE, EOSE, OK and CLOSED need no action.
                if let Ok((kind, _, event)) = serde_json::from_str::<(String, String, Event)>(&text) {
                    if kind == "EVENT" && inbox.send(event).is_err() {
                        return Ok(());
                    }
                }
            }
            out = outbox.recv() => match out {
                Ok(text) => ws.send(Ws::text(text)).await.context("publish")?,
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
        }
    }
}
