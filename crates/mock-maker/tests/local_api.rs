//! Use the same loopback HTTP and WebSocket interfaces as a separate hedger process.

#[path = "local_api/hedger_restart.rs"]
mod hedger_restart;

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
// SHA-256 of five little-endian u64 values: 1, 100, 990_000, 2_000, 1_800_000_003.
const QUOTE_A_HASH: &str = "bc9a8b8d5202f6e3f4c73f1112303373726265a98c3761ac846fe9b18c899b32";
// The deterministic fixture's original signature for A on the first offer.
const QUOTE_A_SIGNATURE: &str = concat!(
    "6ee38273e68551575e533cc52231cd48ab1ee7e02d21d12f37d7a7727dd69d6c89",
    "ed99edcd89c7dee9a835ee2204cd3932a0fa64019f923285cf4ef50afe5df4",
);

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

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> hyper::Response<hyper::body::Incoming> {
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
        sender.send_request(req).await.expect("response")
    }

    async fn http(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let response = self.request(method, path, body).await;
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

    async fn accepted_quote(&self, path: &str, command_id: &str, rate: &str) -> Value {
        let reply = self
            .ok(Method::POST, path, Some(command(command_id, rate)))
            .await;
        assert_eq!(reply["rest"], "accepted");
        reply["quote"].clone()
    }

    async fn connect(&self) -> Socket {
        tokio_tungstenite::connect_async(format!("ws://{}/v1/ws", self.addr))
            .await
            .expect("WebSocket handshake")
            .0
    }

    async fn socket(&self, topics: Value, since: Option<&Value>) -> Socket {
        let mut socket = self.connect().await;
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

async fn check_ping_pong(socket: &mut Socket) {
    let payload = Bytes::from_static(b"keepalive");
    socket
        .send(Message::Pong(payload.clone()))
        .await
        .expect("pong");
    socket
        .send(Message::Ping(payload.clone()))
        .await
        .expect("ping");
    assert_eq!(
        socket.next().await.expect("pong frame").expect("read pong"),
        Message::Pong(payload)
    );
}

async fn recv(socket: &mut Socket) -> Value {
    let frame = socket
        .next()
        .await
        .expect("WebSocket frame")
        .expect("read frame");
    serde_json::from_str(frame.to_text().expect("text frame")).expect("WebSocket JSON")
}

fn command(id: &str, rate: &str) -> Value {
    json!({"commandId": id, "rate": {"num": rate, "den": "100"}, "size": "10000", "minFill": "2000", "ttlSecs": "3"})
}

fn fill(trade_id: &str, quote: &Value, sats: &str) -> Value {
    json!({
        "tradeId": trade_id, "offerId": quote["offerId"], "quoteId": quote["quoteId"],
        "sats": sats, "units": "2000",
    })
}

#[tokio::test]
async fn replacement_keeps_quote_a_identity_on_live_delivery_and_replay() {
    tokio::time::timeout(DEADLINE, async {
        let mock = Mock::start().await;
        let inventory = mock.ok(Method::GET, "/v1/inventory", None).await;
        let offer = &inventory["offers"][0];
        let id = offer["offerId"].as_str().expect("offer ID");
        let path = format!("/v1/quotes/{id}");
        let a = mock.accepted_quote(&path, "a", "1").await;
        assert_eq!(a["quoteId"], QUOTE_A_HASH);
        let (status, error) = mock
            .http(Method::POST, &path, Some(command("stale-b", "2")))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["error"]["code"], "stale_quote");
        mock.ok(Method::POST, "/mock/advance", Some(json!({"seconds": "1"})))
            .await;
        let b = mock.accepted_quote(&path, "b", "2").await;
        assert_ne!(a["quoteId"], b["quoteId"]);
        assert_eq!(a["expiry"], "1800000003");
        assert_eq!(b["expiry"], "1800000004");
        assert_eq!(a["floor"], "990000");
        let exposure = mock.ok(Method::GET, "/v1/exposure", None).await;
        assert_eq!(exposure["outstandingQuotes"], json!([a, b]));

        let topic = format!("offer:{id}");
        let mut live = mock.subscribe(json!(["trades", topic]), None).await;
        assert_eq!(
            recv(&mut live).await,
            json!({"type": "replayComplete", "cursor": null})
        );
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
        assert_eq!(
            recv(&mut replay).await,
            json!({"type": "replayComplete", "cursor": missed["cursor"]})
        );
        // A client that had checkpointed A gets only the events strictly after A's cursor.
        let mut after_a = mock.subscribe(json!([topic]), Some(&trade["cursor"])).await;
        assert_eq!(recv(&mut after_a).await, missed);
        assert_eq!(
            recv(&mut after_a).await,
            json!({"type": "replayComplete", "cursor": missed["cursor"]})
        );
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
        let fresh_a = restarted.accepted_quote(&path, "a", "1").await;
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
async fn identical_quote_messages_are_scoped_by_offer() {
    tokio::time::timeout(DEADLINE, async {
        let mock = Mock::start().await;
        let inventory = mock.ok(Method::GET, "/v1/inventory", None).await;
        let [first, second] = inventory["offers"].as_array().expect("offers").as_slice() else {
            panic!("expected two fixture offers");
        };
        let first_id = first["offerId"].as_str().expect("first offer ID");
        let second_id = second["offerId"].as_str().expect("second offer ID");
        assert_ne!(first_id, second_id);
        let first_path = format!("/v1/quotes/{first_id}");
        let second_path = format!("/v1/quotes/{second_id}");
        let a = mock.accepted_quote(&first_path, "same-command", "1").await;
        let other = mock.accepted_quote(&second_path, "same-command", "1").await;
        assert_eq!(a["offerId"], first_id);
        assert_eq!(other["offerId"], second_id);
        assert_eq!(a["quoteId"], QUOTE_A_HASH);
        assert_eq!(other["quoteId"], QUOTE_A_HASH);
        assert_eq!(a["signature"], QUOTE_A_SIGNATURE);
        assert_ne!(other["signature"], a["signature"]);
        assert_eq!(
            other["signature"]
                .as_str()
                .expect("Schnorr signature")
                .len(),
            128
        );

        mock.ok(Method::POST, "/mock/advance", Some(json!({"seconds": "1"})))
            .await;
        let replacement = mock.accepted_quote(&first_path, "replacement", "2").await;
        assert_ne!(replacement["quoteId"], a["quoteId"]);
        let mut cross_offer = fill("wrong-offer", &replacement, "40");
        cross_offer["offerId"] = json!(second_id);
        let (status, error) = mock
            .http(Method::POST, "/mock/fill", Some(cross_offer))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"]["code"], "unknown_quote");

        let mut second_only = mock
            .subscribe(json!([format!("offer:{second_id}")]), None)
            .await;
        assert_eq!(
            recv(&mut second_only).await,
            json!({"type": "replayComplete", "cursor": null})
        );
        let fill_a = mock
            .ok(Method::POST, "/mock/fill", Some(fill("old-a", &a, "21")))
            .await;
        let fill_other = mock
            .ok(
                Method::POST,
                "/mock/fill",
                Some(fill("other", &other, "22")),
            )
            .await;
        assert_eq!(fill_a["offerId"], first_id);
        assert_eq!(fill_a["assetId"], first["assetId"]);
        assert_eq!(fill_a["quote"], a);
        assert_eq!(fill_other["offerId"], second_id);
        assert_eq!(fill_other["assetId"], second["assetId"]);
        assert_eq!(fill_other["quote"], other);
        assert_eq!(recv(&mut second_only).await, fill_other);
        let mut replay = mock
            .subscribe(json!([format!("offer:{first_id}")]), None)
            .await;
        assert_eq!(recv(&mut replay).await, fill_a);
        assert_eq!(
            recv(&mut replay).await,
            json!({"type": "replayComplete", "cursor": fill_other["cursor"]})
        );
        mock.stop().await;
    })
    .await
    .expect("two-offer quote attribution completed before deadline");
}

#[tokio::test]
async fn pause_blocks_new_quotes_but_keeps_old_quote_fillable_until_expiry() {
    tokio::time::timeout(DEADLINE, async {
        let mock = Mock::start().await;
        let before = mock.ok(Method::GET, "/v1/inventory", None).await;
        let id = before["offers"][0]["offerId"].as_str().expect("offer id");
        let path = format!("/v1/quotes/{id}");
        let a = mock.accepted_quote(&path, "a", "1").await;
        assert_eq!(
            mock.ok(Method::POST, "/v1/pause", None).await,
            json!({"paused": true})
        );
        mock.ok(Method::POST, "/mock/advance", Some(json!({"seconds": "2"})))
            .await;
        let paused_command = command("paused-b", "2");
        let (status, blocked) = mock.http(Method::POST, &path, Some(paused_command.clone())).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(blocked["error"]["code"], "paused");
        let exposure = mock.ok(Method::GET, "/v1/exposure", None).await;
        assert_eq!(
            exposure,
            json!({
                "paused": true, "asOf": "1800000002", "outstandingQuotes": [a], "pendingTrades": [], "verifiedHead": null,
            })
        );

        let mut live = mock.subscribe(json!(["trades"]), None).await;
        assert_eq!(recv(&mut live).await, json!({"type": "replayComplete", "cursor": null}));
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
        let mut filled_exposure = exposure;
        filled_exposure["verifiedHead"] = trade["cursor"].clone();
        assert_eq!(mock.ok(Method::GET, "/v1/exposure", None).await, filled_exposure);

        mock.ok(Method::POST, "/mock/advance", Some(json!({"seconds": "1"})))
            .await;
        let expired = mock.ok(Method::GET, "/v1/exposure", None).await;
        assert_eq!(
            expired,
            json!({
                "paused": true, "asOf": a["expiry"], "outstandingQuotes": [], "pendingTrades": [], "verifiedHead": trade["cursor"],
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
        assert_eq!(recv(&mut replay).await, json!({"type": "replayComplete", "cursor": trade["cursor"]}));

        assert_eq!(
            mock.ok(Method::POST, "/v1/resume", None).await,
            json!({"paused": false})
        );
        assert_eq!(
            mock.ok(Method::GET, "/v1/exposure", None).await["outstandingQuotes"],
            json!([])
        );
        assert_eq!(mock.http(Method::POST, &path, Some(paused_command)).await, (StatusCode::CONFLICT, blocked));
        let b = mock.accepted_quote(&path, "b", "2").await;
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

#[tokio::test]
async fn lost_quote_reply_reuses_original_signature_and_outcome() {
    tokio::time::timeout(DEADLINE, async {
        let mock = Mock::start().await;
        let inventory = mock.ok(Method::GET, "/v1/inventory", None).await;
        let id = inventory["offers"][0]["offerId"]
            .as_str()
            .expect("offer ID");
        let path = format!("/v1/quotes/{id}");
        let request = command("lost-a", "1");
        // Drop the reply without consuming the outcome or signature.
        drop(
            mock.request(Method::POST, &path, Some(request.clone()))
                .await,
        );
        let signed = mock.ok(Method::GET, "/v1/exposure", None).await;
        mock.ok(Method::POST, "/mock/advance", Some(json!({"seconds": "1"})))
            .await;
        let (status, recovered) = mock.http(Method::POST, &path, Some(request)).await;
        assert_eq!(status, StatusCode::OK, "{recovered}");
        assert_eq!(recovered["rest"], "accepted");
        assert_eq!(recovered["quote"], signed["outstandingQuotes"][0]);
        assert_eq!(recovered["quote"]["quoteId"], QUOTE_A_HASH);
        assert_eq!(recovered["quote"]["signature"], QUOTE_A_SIGNATURE);
        assert_eq!(recovered["quote"]["expiry"], "1800000003");
        let (status, conflict) = mock
            .http(Method::POST, &path, Some(command("lost-a", "2")))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["error"]["code"], "command_conflict");
        assert_eq!(
            mock.ok(Method::GET, "/v1/exposure", None).await["outstandingQuotes"],
            json!([recovered["quote"]])
        );

        for (rest, status, code) in [
            ("unknown", StatusCode::SERVICE_UNAVAILABLE, "rest_unknown"),
            ("rejected", StatusCode::BAD_GATEWAY, "rest_rejected"),
        ] {
            mock.ok(Method::POST, "/mock/next-rest", Some(json!({"rest": rest})))
                .await;
            let request = command(rest, "2");
            let (actual, response) = mock.http(Method::POST, &path, Some(request.clone())).await;
            assert_eq!(actual, status);
            assert_eq!(response["rest"], rest);
            assert_eq!(response["error"]["code"], code);
            let quotes = mock.ok(Method::GET, "/v1/exposure", None).await;
            assert_eq!(
                quotes["outstandingQuotes"]
                    .as_array()
                    .expect("quotes")
                    .last(),
                Some(&response["quote"])
            );
            mock.ok(Method::POST, "/mock/advance", Some(json!({"seconds": "1"})))
                .await;
            assert_eq!(
                mock.http(Method::POST, &path, Some(request)).await,
                (status, response)
            );
            let quotes = quotes["outstandingQuotes"].as_array().expect("quotes");
            let still_outstanding = if rest == "rejected" {
                &quotes[1..]
            } else {
                quotes
            };
            assert_eq!(
                mock.ok(Method::GET, "/v1/exposure", None).await["outstandingQuotes"],
                json!(still_outstanding)
            );
        }
        mock.stop().await;
    })
    .await
    .expect("command recovery completed before deadline");
}

#[tokio::test]
async fn replay_signals_captured_head_before_live_delivery_even_when_empty() {
    tokio::time::timeout(DEADLINE, async {
        let mock = Mock::start().await;
        let inventory = mock.ok(Method::GET, "/v1/inventory", None).await;
        let id = inventory["offers"][0]["offerId"]
            .as_str()
            .expect("offer ID");
        let path = format!("/v1/quotes/{id}");
        let reply = mock.ok(Method::POST, &path, Some(command("a", "1"))).await;
        let a = &reply["quote"];
        let mut live = mock.subscribe(json!(["trades"]), None).await;
        // Append after the acknowledgement, without first reading the replay marker.
        let trade = mock
            .ok(Method::POST, "/mock/fill", Some(fill("live-a", a, "21")))
            .await;
        assert_eq!(
            recv(&mut live).await,
            json!({"type": "replayComplete", "cursor": null})
        );
        assert_eq!(recv(&mut live).await, trade);
        let mut replay = mock.subscribe(json!(["trades"]), None).await;
        let next = mock
            .ok(Method::POST, "/mock/fill", Some(fill("live-b", a, "22")))
            .await;
        assert_eq!(recv(&mut replay).await, trade);
        assert_eq!(
            recv(&mut replay).await,
            json!({"type": "replayComplete", "cursor": trade["cursor"]})
        );
        assert_eq!(recv(&mut replay).await, next);
        let mut at_head = mock
            .subscribe(json!(["trades"]), Some(&next["cursor"]))
            .await;
        assert_eq!(
            recv(&mut at_head).await,
            json!({"type": "replayComplete", "cursor": next["cursor"]})
        );
        mock.stop().await;
    })
    .await
    .expect("replay completed before deadline");
}

#[tokio::test]
async fn websocket_allows_control_frames_before_and_after_subscription() {
    tokio::time::timeout(DEADLINE, async {
        let mock = Mock::start().await;
        let mut socket = mock.connect().await;
        check_ping_pong(&mut socket).await;
        socket
            .send(Message::Text(
                json!({"type": "subscribe", "topics": ["trades"]})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("subscribe");
        assert_eq!(recv(&mut socket).await, json!({"type": "subscribed"}));
        assert_eq!(
            recv(&mut socket).await,
            json!({"type": "replayComplete", "cursor": null})
        );
        check_ping_pong(&mut socket).await;
        mock.stop().await;
    })
    .await
    .expect("WebSocket control frames completed before deadline");
}

#[tokio::test]
async fn websocket_rejects_unsupported_application_frames_with_error_and_close() {
    tokio::time::timeout(DEADLINE, async {
        let mock = Mock::start().await;
        let subscribe = Message::Text(
            json!({"type": "subscribe", "topics": ["trades"]})
                .to_string()
                .into(),
        );
        let binary = Message::Binary(Bytes::from_static(b"test"));
        for (live, frame, code) in [
            (false, binary.clone(), "invalid_subscription"),
            (true, binary, "unexpected_message"),
            (true, subscribe, "unexpected_message"),
        ] {
            let mut socket = if live {
                let mut socket = mock.subscribe(json!(["trades"]), None).await;
                assert_eq!(
                    recv(&mut socket).await,
                    json!({"type": "replayComplete", "cursor": null})
                );
                socket
            } else {
                mock.connect().await
            };
            socket.send(frame).await.expect("send application frame");
            let error = recv(&mut socket).await;
            assert_eq!(error["type"], "error");
            assert_eq!(error["error"]["code"], code);
            assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
        }
        mock.stop().await;
    })
    .await
    .expect("WebSocket errors completed before deadline");
}

#[tokio::test]
async fn quote_expiry_must_fit_signed_timestamp() {
    tokio::time::timeout(DEADLINE, async {
        let mock = Mock::start().await;
        let inventory = mock.ok(Method::GET, "/v1/inventory", None).await;
        let id = inventory["offers"][0]["offerId"]
            .as_str()
            .expect("offer ID");
        let path = format!("/v1/quotes/{id}");
        let mut update = command("overflow", "1");
        let max_ttl = i64::MAX - 1_800_000_000;
        update["ttlSecs"] = json!((max_ttl + 1).to_string());
        let (status, error) = mock.http(Method::POST, &path, Some(update)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "invalid_quote");
        assert_eq!(error["error"]["message"], "expiry out of range");
        assert!(error.get("quote").is_none());
        assert!(error.get("rest").is_none());
        assert_eq!(
            mock.ok(Method::GET, "/v1/exposure", None).await["outstandingQuotes"],
            json!([])
        );
        let mut update = command("at-limit", "1");
        update["ttlSecs"] = json!(max_ttl.to_string());
        let reply = mock.ok(Method::POST, &path, Some(update)).await;
        assert_eq!(reply["quote"]["expiry"], i64::MAX.to_string());
        mock.stop().await;
    })
    .await
    .expect("expiry checks completed before deadline");
}

#[tokio::test]
async fn pending_exposure_outlasts_quote_and_resolves_once() {
    tokio::time::timeout(DEADLINE, async {
        for (terminal, submit) in [("verified", true), ("failed", false)] {
            let mock = Mock::start().await;
            let inventory = mock.ok(Method::GET, "/v1/inventory", None).await;
            let offer = &inventory["offers"][0];
            let id = offer["offerId"].as_str().expect("offer ID");
            let path = format!("/v1/quotes/{id}");
            let reply = mock.ok(Method::POST, &path, Some(command("a", "1"))).await;
            let a = &reply["quote"];
            mock.ok(Method::POST, "/v1/pause", None).await;
            let trade_path = "/mock/trades/pending-a";
            let mut expected = json!({
                "tradeId": "pending-a", "offerId": id, "assetId": offer["assetId"], "side": "buyBtc",
                "sats": "21", "units": "2000", "state": "matched", "quote": a,
            });
            assert_eq!(mock.ok(Method::POST, "/mock/match", Some(fill("pending-a", a, "21"))).await, expected);
            let (status, premature) = mock.http(Method::POST, trade_path, Some(json!({"state": "verified"}))).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(premature["error"]["code"], "not_submitted");
            if submit {
                expected["state"] = json!("submitted");
                assert_eq!(mock.ok(Method::POST, trade_path, Some(json!({"state": "submitted"}))).await, expected);
            }
            mock.ok(Method::POST, "/mock/advance", Some(json!({"seconds": "4"}))).await;
            let exposure = mock.ok(Method::GET, "/v1/exposure", None).await;
            assert_eq!(exposure, json!({"paused": true, "asOf": "1800000004", "outstandingQuotes": [], "pendingTrades": [expected], "verifiedHead": null}));
            assert_eq!(mock.ok(Method::GET, "/v1/inventory", None).await, inventory);
            let mut socket = mock.subscribe(json!(["trades"]), None).await;
            assert_eq!(recv(&mut socket).await, json!({"type": "replayComplete", "cursor": null}));
            let result = mock.ok(Method::POST, trade_path, Some(json!({"state": terminal}))).await;
            assert_eq!(result["state"], terminal);
            assert_eq!(result["tradeId"], "pending-a");
            let (status, repeated) = mock.http(Method::POST, trade_path, Some(json!({"state": terminal}))).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(repeated["error"]["code"], "unknown_pending_trade");
            let exposure = mock.ok(Method::GET, "/v1/exposure", None).await;
            assert_eq!(exposure["pendingTrades"], json!([]));
            let mut replay = mock.subscribe(json!(["trades"]), None).await;
            let after = mock.ok(Method::GET, "/v1/inventory", None).await;
            if terminal == "verified" {
                assert_eq!(result["quote"], *a);
                assert_eq!(result["verifiedAt"], "1800000004");
                assert_eq!(recv(&mut socket).await, result);
                assert_eq!(recv(&mut replay).await, result);
                assert_eq!(exposure["verifiedHead"], result["cursor"]);
                assert_eq!(after["offers"][0]["sats"], "100021");
                assert_eq!(after["offers"][0]["units"], "998000");
            } else {
                assert_eq!(exposure["verifiedHead"], Value::Null);
                assert_eq!(after, inventory);
            }
            assert_eq!(recv(&mut replay).await, json!({"type": "replayComplete", "cursor": exposure["verifiedHead"]}));
            mock.stop().await;
        }
    }).await.expect("pending trade resolution completed before deadline");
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
