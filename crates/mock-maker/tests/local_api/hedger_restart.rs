use super::Mock;
use super::DEADLINE;
use hyper::Method;
use serde_json::json;
use serde_json::Value;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::ConnectOptions;
use std::collections::HashMap;
use std::path::Path;
use striker_hedger::value_gas;
use striker_hedger::BidInput;
use striker_hedger::FakeBaseVenue;
use striker_hedger::Hedger;
use striker_hedger::Result;
use striker_hedger::SellCbBtc;
use tokio::sync::oneshot;

/// Owned by the fixture, not the hedger. Log *every* submit call (no venue-side deduplication).
struct Base {
    sales: Vec<SellCbBtc>,
    receipts: HashMap<String, String>,
    lookups: Vec<String>,
    output_usdc_raw: u64,
    accepted: Option<oneshot::Sender<(SellCbBtc, String)>>,
}

impl FakeBaseVenue for Base {
    async fn sell_cb_btc(&mut self, sale: &SellCbBtc) -> Result<String> {
        self.sales.push(sale.clone());
        if self.output_usdc_raw < sale.min_output_usdc_raw {
            return Err("fake Base proceeds below the sale's minimum output".into());
        }
        let receipt = format!("fake-base-sale-{}", self.sales.len());
        self.receipts
            .insert(sale.attempt_id.clone(), receipt.clone());
        if let Some(accepted) = self.accepted.take() {
            accepted
                .send((sale.clone(), receipt.clone()))
                .expect("notify driver after acceptance");
            // The first accepted receipt cannot reach the hedger before the driver kills it.
            std::future::pending::<()>().await;
        }
        Ok(receipt)
    }

    fn receipt(&mut self, attempt_id: &str) -> Result<Option<String>> {
        self.lookups.push(attempt_id.into());
        Ok(self.receipts.get(attempt_id).cloned())
    }
}

// Inspect committed state through an independent read-only connection, not a client cache.
async fn journal(
    path: &Path,
    maker: &str,
    event: &Value,
) -> (SellCbBtc, Option<String>, Option<String>) {
    let mut db = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .connect()
        .await
        .expect("open journal");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM hedge")
        .fetch_one(&mut db)
        .await
        .expect("count hedges");
    assert_eq!(count, 1);
    let (fill, attempt_id, units, min_output, receipt, checkpoint): (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT fill, attempt_id, sell_cbbtc_units, min_output_usdc_raw, receipt, checkpoint FROM hedge
            WHERE maker = ? AND trade_id = ?",
    )
    .bind(maker)
    .bind(event["tradeId"].as_str().expect("trade ID"))
    .fetch_one(&mut db)
    .await
    .expect("one hedge for maker/trade identity");
    assert_eq!(
        serde_json::from_str::<Value>(&fill).expect("journaled event"),
        *event
    );
    assert!(!attempt_id.is_empty());
    (
        SellCbBtc {
            attempt_id,
            units: units.parse().expect("cbBTC units"),
            min_output_usdc_raw: min_output.parse().expect("minimum USDC output"),
        },
        receipt,
        checkpoint,
    )
}

async fn quote_and_fill(mock: &Mock, path: &Path) -> (Hedger, Value) {
    let inventory = mock.ok(Method::GET, "/v1/inventory", None).await;
    let offer = inventory["offers"][0]["offerId"]
        .as_str()
        .expect("offer id");
    let addr = mock.addr.parse().expect("mock socket address");
    // Net quote of 28 raw USDC: floor(28 * 0.96) = 26 minimum output, less 2 gas
    // and ceil(28 * 0.04) = 2 margin. Pay (26 - 2 - 2) * 100 = 2,200 asset units.
    let gas = value_gas(500_000_000, 3_000_000_000, 3_100_000_000).expect("value fake gas");
    let bid = BidInput {
        quantity_sats: 21,
        proceeds_usdc_raw: 28,
        gas_usdc_raw: gas,
        slippage_bps: 400,
        margin_bps: 400,
    }
    .price()
    .expect("price the synthetic bid");
    let client = Hedger::open(addr, offer, path, Some(bid))
        .await
        .expect("quote and subscribe");
    let quote = client.quote();
    assert_eq!(quote["rate"], json!({"num":"21", "den":"2200"}));
    assert_eq!(quote["minFill"], "2200");
    assert_eq!(quote["floor"], "997800");
    let event = mock
        .ok(
            Method::POST,
            "/mock/fill",
            Some(json!({
                "tradeId":"arkade-fill-a", "offerId":offer, "quoteId":quote["quoteId"],
                "sats":"21", "units":"2200",
            })),
        )
        .await;
    assert_eq!(event["state"], "verified");
    assert_eq!(event["offerId"], offer);
    assert_eq!(&event["quote"], quote);
    (client, event)
}

#[tokio::test]
async fn accepted_base_sale_is_reconciled_after_hedger_restart() {
    tokio::time::timeout(DEADLINE, async {
        let mock = Mock::start().await;
        let dir = tempfile::tempdir().expect("fresh journal directory");
        let path = dir.path().join("hedges.sqlite");
        let (client, event) = quote_and_fill(&mock, &path).await;
        let offer = event["offerId"].as_str().expect("offer id");
        let addr = mock.addr.parse().expect("mock socket address");
        let quote = client.quote().clone();

        let (tx, rx) = oneshot::channel();
        let mut base = Base {
            sales: vec![],
            receipts: HashMap::new(),
            lookups: vec![],
            output_usdc_raw: 26,
            accepted: Some(tx),
        };
        let mut work = Box::pin(client.hedge_next(&mut base));
        let accepted = tokio::select! {
            result = &mut work => panic!("hedger got a result before the crash: {result:?}"),
            signal = rx => signal.expect("fake venue accepted the sale"),
        };
        let (pending, receipt, checkpoint) = journal(&path, &mock.addr, &event).await;
        assert_eq!(
            pending.units, 21,
            "sell the BTC received, not the 2,200 Arkade asset units"
        );
        assert_eq!(pending.min_output_usdc_raw, 26);
        assert_eq!((receipt, checkpoint), (None, None));
        assert_eq!(accepted.0, pending);
        assert_eq!(accepted.1, "fake-base-sale-1");
        // Kill the suspended hedger (including its socket and DB connection), not the venue.
        drop(work);

        // Nothing is re-injected. A new subscription from the durable (empty) checkpoint must
        // deliver the original trade, even though the quote has now expired.
        mock.ok(Method::POST, "/mock/advance", Some(json!({"seconds":"4"})))
            .await;
        let restarted = Hedger::open(addr, offer, &path, None)
            .await
            .expect("restore quote and subscribe without a fresh bid");
        assert_eq!(restarted.quote(), &quote);
        let recovered = restarted
            .hedge_replay(&mut base)
            .await
            .expect("reconcile replay")
            .expect("the unfinished trade is replayed");
        assert_eq!(base.lookups, [pending.attempt_id.as_str()]);
        assert_eq!(recovered, accepted.1);
        assert_eq!(base.sales, [accepted.0]);
        let cursor = event["cursor"].as_str().expect("verified cursor");
        assert!(!cursor.is_empty());
        let completed = (pending.clone(), Some(recovered), Some(cursor.into()));
        assert_eq!(journal(&path, &mock.addr, &event).await, completed);

        // This fresh connection must subscribe *after* the only trade. A replay from the
        // beginning would find that trade instead of immediately ending catch-up.
        let caught_up = Hedger::open(addr, offer, &path, None)
            .await
            .expect("restore the completed hedge's quote and checkpoint");
        assert_eq!(caught_up.quote(), &quote);
        let outcome = caught_up
            .hedge_replay(&mut base)
            .await
            .expect("complete replay");
        assert_eq!(outcome, None, "the replay must skip the completed trade");
        assert_eq!(base.sales.as_slice(), std::slice::from_ref(&pending));
        assert_eq!(base.lookups, [pending.attempt_id.as_str()]);
        assert_eq!(journal(&path, &mock.addr, &event).await, completed);
        mock.stop().await;
    })
    .await
    .expect("hedger restart completed before deadline");
}

#[tokio::test]
async fn rejected_base_sale_stays_unresolved_after_hedger_restart() {
    tokio::time::timeout(DEADLINE, async {
        let mock = Mock::start().await;
        let dir = tempfile::tempdir().expect("fresh journal directory");
        let path = dir.path().join("hedges.sqlite");
        let (client, event) = quote_and_fill(&mock, &path).await;
        let mut base = Base {
            sales: vec![],
            receipts: HashMap::new(),
            lookups: vec![],
            output_usdc_raw: 25,
            accepted: None,
        };
        let rejected = client.hedge_next(&mut base).await.expect_err("reject sale");
        assert_eq!(
            rejected.to_string(),
            "fake Base proceeds below the sale's minimum output"
        );
        let (pending, receipt, checkpoint) = journal(&path, &mock.addr, &event).await;
        assert_eq!(pending.min_output_usdc_raw, 26);
        assert_eq!((receipt, checkpoint), (None, None));
        assert!(base.lookups.is_empty());

        let offer = event["offerId"].as_str().expect("offer id");
        let addr = mock.addr.parse().expect("mock socket address");
        let restarted = Hedger::open(addr, offer, &path, None)
            .await
            .expect("restore quote and subscribe without a fresh bid");
        let unresolved = restarted
            .hedge_replay(&mut base)
            .await
            .expect_err("the rejected sale must not be recovered as accepted");
        assert_eq!(
            unresolved.to_string(),
            "sale outcome unknown; reconciliation required"
        );
        assert_eq!(base.lookups, [pending.attempt_id.as_str()]);
        assert_eq!(base.sales.as_slice(), std::slice::from_ref(&pending));
        assert_eq!(
            journal(&path, &mock.addr, &event).await,
            (pending, None, None)
        );
        mock.stop().await;
    })
    .await
    .expect("hedger restart completed before deadline");
}
