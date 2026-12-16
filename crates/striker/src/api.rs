//! The Striker API v1 over HTTP and one WebSocket (docs/api.md), served with axum.

use crate::ark;
use crate::canonical::cancel_digest;
use crate::events;
use crate::order;
use crate::order::Rejection;
use crate::round::book_topic;
use crate::round::lock;
use crate::round::order_topic;
use crate::round::OrderEntry;
use crate::round::Reply;
use crate::round::Striker;
use crate::store::EventFilter;
use crate::wire;
use crate::wire::ClientMessage;
use crate::wire::ServerMessage;
use ark_core::asset::AssetId;
use axum::extract::ws::Message;
use axum::extract::ws::WebSocket;
use axum::extract::Path;
use axum::extract::Query;
use axum::extract::State;
use axum::extract::WebSocketUpgrade;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::delete;
use axum::routing::get;
use axum::routing::post;
use axum::Json;
use axum::Router;
use futures::SinkExt;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::mpsc;

pub fn router(striker: Arc<Striker>) -> Router {
    Router::new()
        .route("/v1/info", get(info))
        .route("/v1/book", get(book))
        .route("/v1/offers", post(submit_offer))
        .route("/v1/orders", post(place_order))
        .route("/v1/orders/{id}", delete(cancel_order))
        .route("/v1/ws", get(ws))
        .with_state(striker)
}

impl IntoResponse for Rejection {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::BAD_REQUEST);
        (
            status,
            Json(json!({ "error": { "code": self.code, "message": self.message } })),
        )
            .into_response()
    }
}

pub fn info_of(s: &Striker) -> wire::Info {
    let assets: Vec<String> = {
        let st = lock(&s.state);
        let mut a: Vec<String> = st.offers.iter().map(|o| o.asset.to_string()).collect();
        a.sort();
        a.dedup();
        a
    };
    wire::Info {
        version: "1".into(),
        network: s.info.network.to_string(),
        operator: wire::InfoOperator {
            pubkey: s.info.signer_pk.x_only_public_key().0.to_string(),
            url: s.config.ark_url.clone(),
        },
        striker: wire::InfoStriker {
            pubkey: s.keypair.x_only_public_key().0.to_string(),
            cosigner: s.keypair.public_key().to_string(),
            renew_window: s.config.renew.window_secs.to_string(),
        },
        fee: wire::InfoFee {
            bps: 0,
            sats: s.config.fee_sats.to_string(),
            address: s.config.fee_address.encode(),
        },
        round: wire::InfoRound {
            window_ms: s.config.window.as_millis() as u64,
            sign_timeout_ms: s.config.sign_timeout.as_millis() as u64,
        },
        markets: assets
            .into_iter()
            .map(|quote| wire::InfoMarket {
                base: wire::BTC.into(),
                quote,
                min_order: s.config.min_order.to_string(),
            })
            .collect(),
    }
}

async fn info(State(s): State<Arc<Striker>>) -> Json<wire::Info> {
    Json(info_of(&s))
}

#[derive(Deserialize)]
struct BookQuery {
    base: String,
    quote: String,
}

async fn book(
    State(s): State<Arc<Striker>>,
    Query(q): Query<BookQuery>,
) -> Result<Json<wire::Book>, Rejection> {
    if q.base != wire::BTC {
        return Err(order::reject(
            400,
            "unknown_market",
            "markets are btc/<asset>",
        ));
    }
    let asset = AssetId::from_str(&q.quote)
        .map_err(|e| order::reject(400, "unknown_market", e.to_string()))?;
    Ok(Json(s.book(Some(&asset))))
}

async fn submit_offer(
    State(s): State<Arc<Striker>>,
    Json(sub): Json<wire::OfferSubmission>,
) -> Result<(StatusCode, Json<wire::BookOffer>), Rejection> {
    let (new, offer) = s.submit_offer(&sub).await?;
    let status = if new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(offer)))
}

async fn place_order(
    State(s): State<Arc<Striker>>,
    Json(raw): Json<Value>,
) -> Result<(StatusCode, Json<Value>), Rejection> {
    let (order, id, key) = order::authenticate(&raw)?;
    if lock(&s.state).orders.contains_key(&id) {
        return Err(order::reject(
            409,
            "duplicate_order",
            "this order was already placed",
        ));
    }
    let assets: Vec<AssetId> = lock(&s.state).offers.iter().map(|o| o.asset).collect();
    let terms = order::Terms {
        info: &s.info,
        assets: &assets,
        fee_sats: s.config.fee_sats,
        min_order: s.config.min_order,
    };
    let valid = order::validate(&s.client, &s.indexer, &terms, order, id.clone(), key).await?;

    let mut st = lock(&s.state);
    if st.orders.contains_key(&id) {
        return Err(order::reject(
            409,
            "duplicate_order",
            "this order was already placed",
        ));
    }
    if let Some(o) = valid.outpoints().iter().find(|o| st.locked.contains(o)) {
        return Err(order::reject(
            409,
            "coin_locked",
            format!("{o} is in another order"),
        ));
    }
    for o in valid.outpoints() {
        st.locked.insert(o);
    }
    let expires_ms = ark::now_ms() + valid.ttl_ms;
    st.queue.push(id.clone());
    st.orders.insert(
        id.clone(),
        OrderEntry {
            order: valid,
            expires_ms,
            in_round: false,
        },
    );
    drop(st);
    s.log(format!("order {id} placed"));
    Ok((StatusCode::CREATED, Json(json!({ "orderId": id }))))
}

async fn cancel_order(
    State(s): State<Arc<Striker>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, Rejection> {
    let sig = headers
        .get("striker-signature")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| order::reject(401, "unauthorized", "missing Striker-Signature"))?;
    let key = lock(&s.state)
        .orders
        .get(&id)
        .map(|e| e.order.key)
        .ok_or_else(|| order::reject(404, "unknown_order", "no such open order"))?;
    order::verify(sig, &cancel_digest(&id), &key)
        .map_err(|e| order::reject(401, "unauthorized", e))?;
    match s.cancel(&id) {
        Ok(true) => Ok(Json(json!({}))),
        Ok(false) => Err(order::reject(404, "unknown_order", "no such open order")),
        Err(code) => Err(order::reject(409, code, "the order is in a signing round")),
    }
}

async fn ws(ws: WebSocketUpgrade, State(s): State<Arc<Striker>>) -> Response {
    ws.on_upgrade(move |socket| session(socket, s))
}

async fn session(socket: WebSocket, s: Arc<Striker>) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });
    while let Some(Ok(msg)) = stream.next().await {
        match msg {
            Message::Text(text) => handle(&s, &tx, text.as_str()).await,
            Message::Close(_) => break,
            Message::Binary(_) | Message::Ping(_) | Message::Pong(_) => {}
        }
    }
    writer.abort();
}

/// Subscribes to event topics, first replaying what was stored after `since`. Under the event gate,
/// so the writer publishes nothing between the replay and the subscription: every event arrives
/// once, in cursor order.
async fn subscribe_events(
    s: &Striker,
    tx: &mpsc::UnboundedSender<String>,
    topics: &[String],
    since: Option<u64>,
) {
    let _gate = s.events.gate.lock().await;
    if let Some(since) = since {
        let filter = EventFilter {
            trades: topics.iter().any(|t| t == events::TRADES),
            offers: topics
                .iter()
                .filter_map(|t| t.strip_prefix("offer:"))
                .map(String::from)
                .collect(),
        };
        match s.replay(since, &filter).await {
            Ok(replayed) => {
                for e in &replayed {
                    if let Ok(text) = serde_json::to_string(e) {
                        let _ = tx.send(text);
                    }
                }
            }
            Err(e) => {
                s.log(format!("events: replay: {e}"));
                return send(
                    tx,
                    &ServerMessage::Error {
                        order_id: None,
                        error: wire::ApiError {
                            code: "unavailable".into(),
                            message: "cannot replay events now; subscribe again".into(),
                        },
                    },
                );
            }
        }
    }
    for t in topics {
        s.hub.subscribe(t, tx.clone());
    }
}

fn send(tx: &mpsc::UnboundedSender<String>, m: &ServerMessage) {
    if let Ok(text) = serde_json::to_string(m) {
        let _ = tx.send(text);
    }
}

async fn handle(s: &Striker, tx: &mpsc::UnboundedSender<String>, text: &str) {
    let msg: ClientMessage = match serde_json::from_str(text) {
        Ok(m) => m,
        Err(e) => {
            return send(
                tx,
                &ServerMessage::Error {
                    order_id: None,
                    error: wire::ApiError {
                        code: "invalid_message".into(),
                        message: e.to_string(),
                    },
                },
            )
        }
    };
    match msg {
        ClientMessage::Subscribe { topics, since } => {
            let mut events = vec![];
            for topic in topics {
                if topic == events::TRADES || topic == events::WITHDRAWALS {
                    events.push(topic);
                } else if let Some(offer) = topic.strip_prefix("offer:") {
                    let offer = offer.to_ascii_lowercase();
                    if !offer.is_empty() && hex::decode(&offer).is_ok() {
                        events.push(events::offer_topic(&offer));
                    }
                } else if let Some(id) = topic.strip_prefix("order:") {
                    s.hub.subscribe(&order_topic(id), tx.clone());
                    // Replay a pending signing request the client may have missed.
                    if let Some(pending) = lock(&s.state).pending_sign.get(id) {
                        let _ = tx.send(pending.clone());
                    }
                } else if let Some(market) = topic.strip_prefix("book:") {
                    let asset = market
                        .strip_prefix("btc/")
                        .and_then(|a| AssetId::from_str(a).ok());
                    if let Some(asset) = asset {
                        s.hub.subscribe(&book_topic(&asset), tx.clone());
                        send(
                            tx,
                            &ServerMessage::Book {
                                offers: s.book(Some(&asset)).offers,
                            },
                        );
                    }
                }
            }
            if !events.is_empty() {
                subscribe_events(s, tx, &events, since).await;
            }
        }
        ClientMessage::Signature {
            round_id,
            order_id,
            ark_tx,
            checkpoints,
        } => {
            let _ = s.replies.send(Reply::Signature {
                round_id,
                order_id,
                ark_tx,
                checkpoints,
            });
        }
        ClientMessage::Refuse {
            round_id,
            order_id,
            reason,
        } => {
            let _ = s.replies.send(Reply::Refuse {
                round_id,
                order_id,
                reason,
            });
        }
    }
}
