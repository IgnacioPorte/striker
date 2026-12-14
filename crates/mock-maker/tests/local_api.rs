//! Use the same loopback HTTP and WebSocket interfaces as a separate hedger process.

use futures::SinkExt;
use futures::StreamExt;
use http_body_util::BodyExt;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::Method;
use hyper::Request;
use hyper::StatusCode;
use hyper_util::rt::TokioIo;
use serde_json::json;
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::net::TcpStream;
use tokio::process::Child;
use tokio::process::Command;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::WebSocketStream;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
const BIN: &str = env!("CARGO_BIN_EXE_striker-mock-maker");
const DEADLINE: Duration = Duration::from_secs(10);

struct Mock {
    child: Child,
    addr: String,
}

impl Mock {
    async fn start() -> Self {
        let mut child = Command::new(BIN)
            .arg("127.0.0.1:0")
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start mock maker");
        let mut output = BufReader::new(child.stdout.take().expect("stdout")).lines();
        let line = output
            .next_line()
            .await
            .expect("stdout readable")
            .expect("ready line");
        let ready: Value = serde_json::from_str(&line).expect("ready JSON");
        assert_eq!(ready["event"], "ready");
        let addr = ready["api"]
            .as_str()
            .expect("api")
            .strip_prefix("http://")
            .expect("HTTP")
            .into();
        Self { child, addr }
    }

    async fn stop(mut self) {
        self.child.kill().await.expect("stop mock maker");
    }

    async fn http(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let tcp = TcpStream::connect(&self.addr).await.expect("connect HTTP");
        let (mut sender, conn) = http1::handshake(TokioIo::new(tcp))
            .await
            .expect("HTTP handshake");
        tokio::spawn(conn);
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", &self.addr);
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        let body = body.map(|json| json.to_string()).unwrap_or_default();
        let req = req.body(Full::new(Bytes::from(body))).expect("request");
        let response = sender.send_request(req).await.expect("response");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("response body")
            .to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("response JSON")
        };
        (status, body)
    }

    async fn ok(&self, method: Method, path: &str, body: Option<Value>) -> Value {
        let (status, response) = self.http(method, path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {response}");
        response
    }

    async fn socket(&self, topics: Value, since: Option<&Value>) -> Socket {
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{}/v1/ws", self.addr))
            .await
            .expect("WebSocket handshake");
        let mut sub = json!({"type": "subscribe", "topics": topics});
        if let Some(since) = since {
            sub["since"] = since.clone();
        }
        socket
            .send(Message::Text(sub.to_string().into()))
            .await
            .expect("subscribe");
        socket
    }

    async fn subscribe(&self, topics: Value, since: Option<&Value>) -> Socket {
        let mut socket = self.socket(topics, since).await;
        assert_eq!(recv(&mut socket).await, json!({"type": "subscribed"}));
        socket
    }
}

async fn recv(socket: &mut Socket) -> Value {
    let frame = socket
        .next()
        .await
        .expect("WebSocket frame")
        .expect("read frame");
    serde_json::from_str(frame.to_text().expect("text frame")).expect("WebSocket JSON")
}

fn quote(rate: &str) -> Value {
    json!({"rate": {"num": rate, "den": "100"}, "size": "10000", "minFill": "2000", "ttlSecs": "3"})
}

fn fill(trade_id: &str, quote: &Value, sats: &str) -> Value {
    json!({"tradeId": trade_id, "quoteId": quote["quoteId"], "sats": sats, "units": "2000"})
}

#[tokio::test]
async fn replacement_keeps_quote_a_identity_on_live_delivery_and_replay() {
    tokio::time::timeout(DEADLINE, async {
        let mock = Mock::start().await;
        let inventory = mock.ok(Method::GET, "/v1/inventory", None).await;
        let offer = &inventory["offers"][0];
        let id = offer["offerId"].as_str().expect("offer ID");
        let path = format!("/v1/quotes/{id}");
        let a = mock.ok(Method::POST, &path, Some(quote("1"))).await;
        let (status, error) = mock.http(Method::POST, &path, Some(quote("2"))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["error"]["code"], "stale_quote");
        mock.ok(Method::POST, "/mock/advance", Some(json!({"seconds": "1"})))
            .await;
        let b = mock.ok(Method::POST, &path, Some(quote("2"))).await;
        assert_ne!(a["quoteId"], b["quoteId"]);
        assert_eq!(a["expiry"], "1800000003");
        assert_eq!(b["expiry"], "1800000004");
        assert_eq!(a["floor"], "990000");
        let exposure = mock.ok(Method::GET, "/v1/exposure", None).await;
        assert_eq!(exposure["outstandingQuotes"], json!([a, b]));

        let topic = format!("offer:{id}");
        let mut live = mock.subscribe(json!(["trades", topic]), None).await;
        let (status, error) = mock
            .http(
                Method::POST,
                "/mock/fill",
                Some(fill("wrong-price", &b, "21")),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "invalid_fill");
        // 21 sats beats A's 20-sat minimum, but falls short of B's 40.
        let recorded = mock
            .ok(Method::POST, "/mock/fill", Some(fill("fill-a", &a, "21")))
            .await;
        let trade = recv(&mut live).await;
        assert_eq!(trade, recorded);
        assert_eq!(trade["type"], "trade");
        assert_eq!(trade["state"], "verified");
        assert_eq!(trade["assetId"], offer["assetId"]);
        assert_eq!(trade["offerId"], id);
        assert_eq!(trade["tradeId"], "fill-a");
        assert_ne!(trade["cursor"], trade["tradeId"]);
        assert_eq!(trade["quote"], a);
        assert_eq!(trade["side"], "buyBtc");
        assert_eq!(trade["verifiedAt"], "1800000001");
        assert_eq!(trade["sats"], "21");
        assert_eq!(trade["units"], "2000");
        assert_eq!(
            trade["remaining"],
            json!({"sats": "100021", "units": "998000"})
        );

        assert_eq!(
            mock.http(Method::POST, "/mock/disconnect", None).await.0,
            StatusCode::NO_CONTENT
        );
        assert!(matches!(live.next().await, Some(Ok(Message::Close(_)))));
        let missed = mock
            .ok(Method::POST, "/mock/fill", Some(fill("fill-b", &b, "41")))
            .await;
        // A client that had not checkpointed A gets A unchanged, followed by the offline fill.
        let mut replay = mock.subscribe(json!(["trades"]), None).await;
        assert_eq!(recv(&mut replay).await, trade);
        assert_eq!(recv(&mut replay).await, missed);
        // A client that had checkpointed A gets only the events strictly after A's cursor.
        let mut after_a = mock.subscribe(json!([topic]), Some(&trade["cursor"])).await;
        assert_eq!(recv(&mut after_a).await, missed);
        let next = mock
            .ok(
                Method::POST,
                "/mock/fill",
                Some(fill("fill-b-again", &b, "40")),
            )
            .await;
        assert_eq!(recv(&mut after_a).await, next);
        assert_eq!(recv(&mut replay).await, next);

        let restarted = Mock::start().await;
        let fresh_a = restarted.ok(Method::POST, &path, Some(quote("1"))).await;
        assert_eq!(fresh_a, a, "fresh fixtures sign the same A");
        // Give the new stream an event at A's old position, so an implementation that only
        // checks the position (not the stream identity) would incorrectly accept the cursor.
        restarted
            .ok(
                Method::POST,
                "/mock/fill",
                Some(fill("fresh-a", &fresh_a, "21")),
            )
            .await;
        let mut bad_cursor = restarted
            .socket(json!(["trades"]), Some(&trade["cursor"]))
            .await;
        assert_eq!(
            recv(&mut bad_cursor).await["error"]["code"],
            "invalid_cursor"
        );
        assert!(matches!(
            bad_cursor.next().await,
            Some(Ok(Message::Close(_)))
        ));
        restarted.stop().await;
        mock.stop().await;
    })
    .await
    .expect("replacement and replay completed before deadline");
}

#[tokio::test]
async fn pause_blocks_new_quotes_but_keeps_old_quote_fillable_until_expiry() {
    tokio::time::timeout(DEADLINE, async {
        let mock = Mock::start().await;
        let before = mock.ok(Method::GET, "/v1/inventory", None).await;
        let id = before["offers"][0]["offerId"].as_str().expect("offer id");
        let path = format!("/v1/quotes/{id}");
        let a = mock.ok(Method::POST, &path, Some(quote("1"))).await;
        assert_eq!(
            mock.ok(Method::POST, "/v1/pause", None).await,
            json!({"paused": true})
        );
        mock.ok(Method::POST, "/mock/advance", Some(json!({"seconds": "2"})))
            .await;
        let (status, blocked) = mock.http(Method::POST, &path, Some(quote("2"))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(blocked["error"]["code"], "paused");
        let exposure = mock.ok(Method::GET, "/v1/exposure", None).await;
        assert_eq!(
            exposure,
            json!({
                "paused": true, "asOf": "1800000002", "outstandingQuotes": [a], "pendingTrades": [],
            })
        );

        let mut live = mock.subscribe(json!(["trades"]), None).await;
        mock.ok(
            Method::POST,
            "/mock/fill",
            Some(fill("while-paused", &a, "20")),
        )
        .await;
        let trade = recv(&mut live).await;
        assert_eq!(trade["tradeId"], "while-paused");
        assert_eq!(trade["quote"], a);
        let after = mock.ok(Method::GET, "/v1/inventory", None).await;
        assert_eq!(after["wallet"], before["wallet"]);
        assert_eq!(after["offers"][0]["sats"], "100020");
        assert_eq!(after["offers"][0]["units"], "998000");
        assert_eq!(mock.ok(Method::GET, "/v1/exposure", None).await, exposure);

        mock.ok(Method::POST, "/mock/advance", Some(json!({"seconds": "1"})))
            .await;
        let expired = mock.ok(Method::GET, "/v1/exposure", None).await;
        assert_eq!(
            expired,
            json!({
                "paused": true, "asOf": a["expiry"], "outstandingQuotes": [], "pendingTrades": [],
            })
        );
        let (status, error) = mock
            .http(Method::POST, "/mock/fill", Some(fill("too-late", &a, "20")))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["error"]["code"], "quote_expired");
        assert_eq!(mock.ok(Method::GET, "/v1/inventory", None).await, after);
        let mut replay = mock.subscribe(json!(["trades"]), None).await;
        assert_eq!(recv(&mut replay).await, trade);

        assert_eq!(
            mock.ok(Method::POST, "/v1/resume", None).await,
            json!({"paused": false})
        );
        assert_eq!(
            mock.ok(Method::GET, "/v1/exposure", None).await["outstandingQuotes"],
            json!([])
        );
        let b = mock.ok(Method::POST, &path, Some(quote("2"))).await;
        assert_eq!(
            mock.ok(Method::GET, "/v1/exposure", None).await["outstandingQuotes"],
            json!([b])
        );
        let next = mock
            .ok(
                Method::POST,
                "/mock/fill",
                Some(fill("after-resume", &b, "40")),
            )
            .await;
        assert_eq!(recv(&mut replay).await, next);
        mock.stop().await;
    })
    .await
    .expect("pause and expiry completed before deadline");
}

#[test]
fn refuses_non_loopback_bind() {
    let result = std::process::Command::new(BIN)
        .arg("0.0.0.0:0")
        .output()
        .expect("launch");
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("must listen on a loopback IP"));
    assert!(result.stdout.is_empty());
}
