//! The Rust Striker as the harness's system under test: meets the launch contract in
//! harness/sut.ts. Striker serves the API (docs/api.md) on localhost; each maker is a
//! `striker-maker` process (crates/maker, next to this binary or `STRIKER_MAKER_BIN`) that rests
//! its offer through that API.
//!
//!   striker-sut '<LaunchConfig JSON>'
//!
//! Built only with the test-only feature `misbehave`, for the `malicious` flag: see [`Malicious`].

use ark_core::ArkAddress;
use bitcoin::key::Keypair;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::secp256k1::SecretKey;
use bitcoin::ScriptBuf;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use sqlx::migrate::MigrateDatabase;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::str::FromStr;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use striker::book::Allocation;
use striker::error::Context;
use striker::indexer::Indexer;
use striker::order::ValidOrder;
use striker::persist::Persister;
use striker::renew::RenewConfig;
use striker::round::lock;
use striker::round::Config;
use striker::round::Misbehave;
use striker::round::Round;
use striker::round::RoundOrder;
use striker::round::State;
use striker::round::Striker;
use striker::store::Store;
use striker::wire::parse_amount;
use striker::Result;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::sync::mpsc;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LaunchConfig {
    ark_url: String,
    /// Nostr relays for the Intents RFQ solver (Taker A).
    relays: Vec<String>,
    striker: StrikerConfig,
    makers: Vec<MakerConfig>,
    /// Test-only: Striker builds its first round with an order maliciously, then behaves.
    #[serde(default)]
    malicious: Option<Malicious>,
    /// Striker's Postgres database, created if missing. A restarted SUT given the same URL and
    /// Striker key resumes from it.
    database_url: String,
}

/// How a malicious Striker shortchanges the first order of its first round with an order. Every
/// mode builds a transaction arkd would settle if the taker signed it; the taker must refuse.
#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
enum Malicious {
    /// The taker receives 10 % fewer asset units than matched (the maker keeps them).
    UnderpayAsset,
    /// The taker's change is 1 000 sats short (they go to Striker's fee output).
    UnderpaySats,
    /// The bought units go to Striker's fee address; the taker keeps its change. Striker pays
    /// the payout's dust from its fee, so the taker sells exactly the order's amount.
    Redirect,
    /// No output for the taker: the bought units go to Striker's fee address, the change sats
    /// to its fee output.
    Drop,
}

/// [`Malicious`] as a [`Misbehave`] hook, armed for one round.
struct Misbehaviour {
    mode: Malicious,
    armed: AtomicBool,
    fee_address: ArkAddress,
    dust: u64,
    /// `Drop`: the taker's output script, removed once the round is built.
    dropped: Mutex<Option<ScriptBuf>>,
}

impl Misbehave for Misbehaviour {
    fn fills(&self, mut fills: Vec<(ValidOrder, Allocation)>) -> Vec<(ValidOrder, Allocation)> {
        let Some((order, alloc)) = fills.first_mut() else {
            return fills;
        };
        if !self.armed.swap(false, Ordering::SeqCst) {
            return fills;
        }
        match self.mode {
            Malicious::UnderpayAsset => alloc.units -= alloc.units / 10,
            Malicious::UnderpaySats => order.want.sats += 1_000,
            Malicious::Redirect => {
                // Payout (dust + units) to Striker, change (all the taker's coins return) as
                // before: the extra dust output comes out of Striker's fee.
                order.payout = self.fee_address;
                order.want.sats = order.want.sats.saturating_sub(self.dust);
            }
            Malicious::Drop => {
                // The bought units to Striker (the maker still sells them: its covenant wants a
                // fill), the taker's change output removed once built.
                *lock(&self.dropped) = Some(order.change.to_p2tr_script_pubkey());
                order.payout = self.fee_address;
            }
        }
        fills
    }

    fn round(&self, mut round: Round) -> Result<Round> {
        let Some(script) = lock(&self.dropped).take() else {
            return Ok(round);
        };
        let tx = &mut round.ark_tx;
        let fee_script = self.fee_address.to_p2tr_script_pubkey();
        let at = tx
            .unsigned_tx
            .output
            .iter()
            .position(|o| o.script_pubkey == script)
            .context("drop: no taker output")?;
        // Only outputs after the taker's change shift, and none of them may carry assets (the
        // packet points at outputs by index): one order whose coins hold sats only, and no
        // deposits (Striker signed those over the original outputs).
        let sats_only = |o: &RoundOrder| o.order.coins.iter().all(|c| c.assets.is_empty());
        if round.orders.len() != 1
            || !round.orders.iter().all(sats_only)
            || !round.deposits.is_empty()
        {
            return Err(striker::Error::msg("drop: only a round of one order"));
        }
        let out = tx.unsigned_tx.output.remove(at);
        tx.outputs.remove(at);
        // The fee is the last output to Striker (the redirected payout is an earlier one).
        let fee = tx
            .unsigned_tx
            .output
            .iter_mut()
            .rfind(|o| o.script_pubkey == fee_script)
            .context("drop: no fee output")?;
        fee.value += out.value;
        Ok(round)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StrikerConfig {
    secret_hex: String,
    fee_sats: String,
    fee_address: String,
    /// Striker renews offers only when the test asks for it, so no other test sees an offer leave
    /// the book for a renewal (regtest coins may expire within the default window).
    #[serde(default)]
    renew: Option<RenewLaunch>,
}

/// The test's renewal settings (seconds).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenewLaunch {
    window_secs: String,
    #[serde(default)]
    reserve_secs: Option<String>,
}

impl RenewLaunch {
    fn config(r: Option<&Self>) -> Result<RenewConfig> {
        let mut c = RenewConfig {
            // Fast enough for a test to see the offer leave the book and come back.
            poll: Duration::from_secs(1),
            ..RenewConfig::default()
        };
        let Some(r) = r else {
            c.enabled = false;
            return Ok(c);
        };
        c.window_secs = i64::try_from(amount(&r.window_secs, "renew.windowSecs")?)
            .context("renew.windowSecs")?;
        if let Some(s) = &r.reserve_secs {
            c.reserve = Duration::from_secs(amount(s, "renew.reserveSecs")?);
        }
        Ok(c)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MakerConfig {
    secret_hex: String,
    asset_id: String,
    rate: RateConfig,
    offer: OfferConfig,
    min_fill: String,
    /// Seconds the maker's signed quote stands from when it rests (default an hour).
    #[serde(default)]
    quote_ttl_secs: Option<String>,
    /// The offer's cap on a renewal's fee, in sats (default: the maker's, 1000).
    #[serde(default)]
    max_fee: Option<String>,
}

#[derive(Deserialize)]
struct RateConfig {
    num: String,
    den: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OfferConfig {
    sats: String,
    asset_units: String,
}

/// One JSON event per stdout line: the launch contract's only channel.
fn emit(event: &str, body: Value) {
    let mut line = json!({ "event": event });
    if let (Some(l), Value::Object(b)) = (line.as_object_mut(), body) {
        l.extend(b);
    }
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn keypair(secret_hex: &str) -> Result<Keypair> {
    let sk = SecretKey::from_str(secret_hex).context("secret key")?;
    Ok(Keypair::from_secret_key(&Secp256k1::new(), &sk))
}

fn amount(s: &str, what: &str) -> Result<u64> {
    parse_amount(s).context(format!("{what}: not an amount"))
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        emit("error", json!({ "name": "Error", "message": e.0 }));
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let arg = std::env::args()
        .nth(1)
        .context("usage: striker-sut '<LaunchConfig JSON>'")?;
    let cfg: LaunchConfig = serde_json::from_str(&arg).context("launch config")?;

    let (client, info) = striker::ark::connect(&cfg.ark_url).await?;
    // The harness names a fresh database per launch; a real deployment creates its own.
    if !sqlx::Postgres::database_exists(&cfg.database_url)
        .await
        .context("database")?
    {
        sqlx::Postgres::create_database(&cfg.database_url)
            .await
            .context("create database")?;
    }
    let store = Store::connect(&cfg.database_url).await?;
    let striker_key = keypair(&cfg.striker.secret_hex)?;
    let indexer = Indexer::new(client.clone());

    let fee_address = ArkAddress::decode(&cfg.striker.fee_address).context("feeAddress")?;
    let (replies_tx, replies_rx) = mpsc::unbounded_channel();
    let log_lock = Mutex::new(());
    let striker = Arc::new(Striker {
        client: client.clone(),
        indexer,
        info: info.clone(),
        keypair: striker_key,
        config: Config {
            ark_url: cfg.ark_url.clone(),
            fee_sats: amount(&cfg.striker.fee_sats, "feeSats")?,
            fee_address,
            window: Duration::from_secs(2),
            sign_timeout: Duration::from_secs(5),
            min_order: 10_000,
            renew: RenewLaunch::config(cfg.striker.renew.as_ref())?,
            misbehave: cfg.malicious.map(|mode| -> Box<dyn Misbehave> {
                Box::new(Misbehaviour {
                    mode,
                    armed: AtomicBool::new(true),
                    fee_address,
                    dust: info.dust.to_sat(),
                    dropped: Mutex::new(None),
                })
            }),
        },
        state: Mutex::new(State::default()),
        hub: Default::default(),
        replies: replies_tx,
        log: Box::new(move |line| {
            let _guard = log_lock.lock();
            emit("log", json!({ "line": line }));
        }),
        persist: Persister::new(store),
        events: Default::default(),
    });
    // The state from an earlier run with this database, reconciled with the indexer, before
    // anything is served.
    striker.restore().await?;
    tokio::spawn(striker.clone().write_events());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("bind")?;
    let api = format!("http://{}", listener.local_addr().context("local addr")?);
    let app = striker::api::router(striker.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    tokio::spawn(striker.clone().run(replies_rx));
    tokio::spawn(striker.clone().watch(Duration::from_millis(250)));
    tokio::spawn(striker.clone().serve_rfq(cfg.relays.clone()));
    tokio::spawn(striker.clone().renew_offers());
    tokio::spawn(striker.clone().persist(Duration::from_millis(200)));

    // Makers are `striker-maker` processes resting their offers through the API.
    let dir = std::env::temp_dir().join(format!("striker-sut-{}", std::process::id()));
    let _cleanup = RemoveOnDrop(dir.clone());
    let mut makers = vec![];
    for (i, m) in cfg.makers.iter().enumerate() {
        makers.push(MakerProcess::spawn(i, m, &cfg.ark_url, &api, &dir)?);
    }
    let mut wallets = vec![];
    for m in &mut makers {
        wallets.push(json!({ "address": m.next("wallet").await?["address"] }));
    }
    emit("wallets", json!({ "makers": wallets }));
    let mut resting = vec![];
    for m in &mut makers {
        let r = m.next("resting").await?;
        resting.push(json!({
            "pubkey": r["pubkey"],
            "epoch": r["epoch"],
            "striker": r["striker"],
            "renewWindow": r["renewWindow"],
            "maxFee": r["maxFee"],
            "offerAddress": r["offerAddress"],
        }));
    }

    emit(
        "ready",
        json!({
            "solverPubkey": striker_key.x_only_public_key().0.to_string(),
            "api": api,
            "makers": resting,
        }),
    );

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("SIGTERM handler")?;
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    striker.flush().await
}

/// A `striker-maker` child process, killed when dropped.
struct MakerProcess {
    _child: tokio::process::Child,
    events: mpsc::UnboundedReceiver<Value>,
    label: String,
}

impl MakerProcess {
    /// Writes the maker's config (it holds the key: owner-only) and starts it.
    fn spawn(i: usize, m: &MakerConfig, ark_url: &str, api: &str, dir: &Path) -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .context("maker dir")?;
        let mut offer = json!({
            "assetId": m.asset_id,
            "rate": { "num": m.rate.num, "den": m.rate.den },
            "minFill": m.min_fill,
            "sats": m.offer.sats,
            "units": m.offer.asset_units,
        });
        if let (Some(f), Some(o)) = (&m.max_fee, offer.as_object_mut()) {
            o.insert("maxFee".into(), json!(f));
        }
        let config = json!({
            "arkUrl": ark_url,
            "strikerUrl": api,
            "secretHex": m.secret_hex,
            "db": format!("maker-{i}.sqlite"),
            // A test's `quoteTtlSecs` is a quote that lapses: the maker does not refresh it.
            "quoteTtlSecs": match &m.quote_ttl_secs {
                Some(t) => amount(t, "quoteTtlSecs")?,
                None => 3_600,
            },
            "refreshQuotes": m.quote_ttl_secs.is_none(),
            "offers": [offer],
        });
        let path = dir.join(format!("maker-{i}.json"));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .context("maker config")?;
        f.write_all(config.to_string().as_bytes())
            .context("maker config")?;
        let bin = match std::env::var_os("STRIKER_MAKER_BIN") {
            Some(b) => PathBuf::from(b),
            None => std::env::current_exe()
                .context("current exe")?
                .with_file_name("striker-maker"),
        };
        let mut child = tokio::process::Command::new(&bin)
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context(format!("start {}", bin.display()))?;
        let stdout = child.stdout.take().context("maker stdout")?;
        let label = format!("maker{i}");
        let (tx, events) = mpsc::unbounded_channel();
        let prefix = label.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(e) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if e["event"] == "log" {
                    let text = e["line"].as_str().unwrap_or_default();
                    emit("log", json!({ "line": format!("{prefix}: {text}") }));
                } else if tx.send(e).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            _child: child,
            events,
            label,
        })
    }

    /// The maker's next event, which must be `name`.
    async fn next(&mut self, name: &str) -> Result<Value> {
        let e = self
            .events
            .recv()
            .await
            .context(format!("{} exited before \"{name}\"", self.label))?;
        if e["event"] == name {
            return Ok(e);
        }
        Err(striker::Error(format!(
            "{}: {} {}",
            self.label,
            e["event"].as_str().unwrap_or_default(),
            e["message"].as_str().unwrap_or_default()
        )))
    }
}

/// Removes a directory when dropped (best effort).
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
