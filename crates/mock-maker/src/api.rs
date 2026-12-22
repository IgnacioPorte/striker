use crate::fixture::Fill;
use crate::fixture::Fixture;
use crate::fixture::QuoteReply;
use crate::fixture::QuoteUpdate;
use crate::fixture::Rest;
use crate::fixture::TradeStep;
use axum::extract::rejection::JsonRejection;
use axum::extract::ws::Message;
use axum::extract::ws::WebSocket;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::Path;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::get;
use axum::routing::post;
use axum::Json;
use axum::Router;
use bitcoin::secp256k1::rand;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use tokio::sync::watch;

#[derive(Clone)]
struct App {
    fixture: Arc<Mutex<Fixture>>,
    // A new process has a fresh journal. Reject cursors from its predecessor instead of skipping
    // events at reused positions. Only the opaque cursor namespace is random.
    stream: String,
    appended: watch::Sender<()>,
    disconnect: watch::Sender<()>,
}

impl App {
    fn fixture(&self) -> MutexGuard<'_, Fixture> {
        self.fixture.lock().expect("fixture lock")
    }

    fn position(&self, cursor: Option<&str>) -> Result<usize, ApiError> {
        let Some(cursor) = cursor else { return Ok(0) };
        cursor
            .split_once(':')
            .filter(|(stream, _)| *stream == self.stream)
            .and_then(|(_, position)| position.parse::<usize>().ok())
            .filter(|&position| position > 0 && position <= self.fixture().trades.len())
            .ok_or_else(|| {
                ApiError::bad("invalid_cursor", "since must be a cursor from this stream")
            })
    }
}

pub fn router(fixture: Fixture) -> Router {
    Router::new()
        .route("/v1/quotes/{offer_id}", post(quote))
        .route("/v1/inventory", get(inventory))
        .route("/v1/exposure", get(exposure))
        .route("/v1/pause", post(pause))
        .route("/v1/resume", post(resume))
        .route("/v1/ws", get(ws))
        .route("/mock/fill", post(fill))
        .route("/mock/match", post(match_trade))
        .route("/mock/trades/{trade_id}", post(step))
        .route("/mock/next-rest", post(next_rest))
        .route("/mock/advance", post(advance))
        .route("/mock/disconnect", post(disconnect))
        .with_state(App {
            fixture: Arc::new(Mutex::new(fixture)),
            stream: format!("{:032x}", rand::random::<u128>()),
            appended: watch::channel(()).0,
            disconnect: watch::channel(()).0,
        })
}

#[derive(Clone)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    pub fn bad(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code,
            message: message.into(),
        }
    }

    pub fn not_found(code: &'static str, message: &str) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code,
            message: message.into(),
        }
    }

    pub fn conflict(code: &'static str, message: &str) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code,
            message: message.into(),
        }
    }

    fn body(&self) -> Value {
        json!({"error": {"code": self.code, "message": self.message}})
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body())).into_response()
    }
}

type Body<T> = Result<Json<T>, JsonRejection>;

fn read_body<T>(body: Body<T>) -> Result<T, ApiError> {
    body.map(|Json(value)| value)
        .map_err(|e| ApiError::bad("invalid_request", e.body_text()))
}

async fn inventory(State(app): State<App>) -> Json<Value> {
    Json(app.fixture().inventory())
}

async fn exposure(State(app): State<App>) -> Json<Value> {
    Json(app.fixture().exposure())
}

async fn quote(
    State(app): State<App>,
    Path(id): Path<String>,
    body: Body<QuoteUpdate>,
) -> Result<Response, ApiError> {
    let QuoteReply { quote, rest } = app.fixture().quote(&id, read_body(body)?)?;
    let mut outcome = json!({"quote": quote, "rest": rest});
    let status = match rest {
        Rest::Accepted => StatusCode::OK,
        Rest::Rejected => {
            outcome["error"] =
                json!({"code": "rest_rejected", "message": "Striker refused the signed quote"});
            StatusCode::BAD_GATEWAY
        }
        Rest::Unknown => {
            outcome["error"] =
                json!({"code": "rest_unknown", "message": "Striker's acceptance is unknown"});
            StatusCode::SERVICE_UNAVAILABLE
        }
    };
    Ok((status, Json(outcome)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NextRest {
    rest: Rest,
}

async fn next_rest(State(app): State<App>, body: Body<NextRest>) -> Result<Json<Value>, ApiError> {
    let rest = read_body(body)?.rest;
    app.fixture().next_rest = rest;
    Ok(Json(json!({"rest": rest})))
}

async fn pause(State(app): State<App>) -> Json<Value> {
    app.fixture().paused = true;
    Json(json!({"paused": true}))
}

async fn resume(State(app): State<App>) -> Json<Value> {
    app.fixture().paused = false;
    Json(json!({"paused": false}))
}

async fn fill(State(app): State<App>, body: Body<Fill>) -> Result<Json<Value>, ApiError> {
    let fill = read_body(body)?;
    let mut fixture = app.fixture();
    let cursor = format!("{}:{}", app.stream, fixture.trades.len() + 1);
    let trade = fixture.fill(fill, cursor)?;
    app.appended.send_replace(());
    Ok(Json(trade))
}

async fn match_trade(State(app): State<App>, body: Body<Fill>) -> Result<Json<Value>, ApiError> {
    Ok(Json(app.fixture().match_trade(read_body(body)?)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    state: TradeStep,
}

async fn step(
    State(app): State<App>,
    Path(id): Path<String>,
    body: Body<Step>,
) -> Result<Json<Value>, ApiError> {
    let Step { state } = read_body(body)?;
    let mut fixture = app.fixture();
    let cursor = format!("{}:{}", app.stream, fixture.trades.len() + 1);
    let trade = fixture.step(&id, state, cursor)?;
    if matches!(state, TradeStep::Verified) {
        app.appended.send_replace(());
    }
    Ok(Json(trade))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Advance {
    seconds: String,
}

async fn advance(State(app): State<App>, body: Body<Advance>) -> Result<Json<Value>, ApiError> {
    let now = app.fixture().advance(&read_body(body)?.seconds)?;
    Ok(Json(json!({"now": now.to_string()})))
}

async fn disconnect(State(app): State<App>) -> StatusCode {
    app.disconnect.send_replace(());
    StatusCode::NO_CONTENT
}

async fn ws(State(app): State<App>, upgrade: WebSocketUpgrade) -> Response {
    let mut disconnect = app.disconnect.subscribe();
    upgrade.on_upgrade(move |mut socket| async move {
        tokio::select! {
            _ = disconnect.changed() => { let _ = socket.send(Message::Close(None)).await; }
            _ = trade_session(&mut socket, app) => {}
        }
    })
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
enum ClientMessage {
    Subscribe {
        topics: Vec<String>,
        since: Option<String>,
    },
}

struct Subscription {
    position: usize,
    topics: Vec<String>,
}

impl Subscription {
    fn includes(&self, entry: &Value) -> bool {
        self.topics.iter().any(|topic| {
            topic == "trades"
                || topic
                    .strip_prefix("offer:")
                    .is_some_and(|id| entry["offerId"] == id)
        })
    }
}

fn subscribe(app: &App, text: &str) -> Result<Subscription, ApiError> {
    let ClientMessage::Subscribe { topics, since } = serde_json::from_str(text)
        .map_err(|e| ApiError::bad("invalid_subscription", e.to_string()))?;
    let supported = {
        let fixture = app.fixture();
        topics.iter().all(|topic| {
            topic == "trades"
                || topic
                    .strip_prefix("offer:")
                    .is_some_and(|id| fixture.has_offer(id))
        })
    };
    if topics.is_empty() || !supported {
        return Err(ApiError::bad(
            "invalid_subscription",
            "select trades or an offer topic from this maker",
        ));
    }
    Ok(Subscription {
        position: app.position(since.as_deref())?,
        topics,
    })
}

async fn trade_session(socket: &mut WebSocket, app: App) {
    // Register before taking the first journal snapshot. Notifications are only wake-ups;
    // the journal, not the channel, supplies every entry even when notifications coalesce.
    let mut appended = app.appended.subscribe();
    let mut subscription = loop {
        let result = match socket.recv().await {
            Some(Ok(Message::Text(text))) => subscribe(&app, &text),
            Some(Ok(Message::Binary(_))) => Err(ApiError::bad(
                "invalid_subscription",
                "expected a text subscribe message",
            )),
            // Axum responds to Ping automatically. Neither control frame is a subscription.
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(Message::Close(_)) | Err(_)) | None => return,
        };
        match result {
            Ok(subscription) => break subscription,
            Err(err) => {
                send_error_and_close(socket, err).await;
                return;
            }
        }
    };
    if replay(socket, &app, &mut subscription).await.is_err() {
        return;
    }
    loop {
        let entries = app.fixture().trades[subscription.position..].to_vec();
        if send_entries(socket, &mut subscription, &entries)
            .await
            .is_err()
        {
            return;
        }
        tokio::select! {
            _ = appended.changed() => {}
            message = socket.recv() => match message {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Text(_) | Message::Binary(_))) => {
                    send_error_and_close(socket, ApiError::bad(
                        "unexpected_message",
                        "no application messages are accepted after subscribe",
                    )).await;
                    return;
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
            },
        }
    }
}

async fn send_error_and_close(socket: &mut WebSocket, err: ApiError) {
    let mut body = err.body();
    body["type"] = json!("error");
    let _ = send(socket, &body).await;
    let _ = socket.send(Message::Close(None)).await;
}

async fn replay(
    socket: &mut WebSocket,
    app: &App,
    subscription: &mut Subscription,
) -> Result<(), axum::Error> {
    // Capture the replay boundary before the ACK. Appends after this snapshot are live.
    let (head, entries) = {
        let fixture = app.fixture();
        (
            fixture.trades.last().map(|trade| trade["cursor"].clone()),
            fixture.trades[subscription.position..].to_vec(),
        )
    };
    send(socket, &json!({"type": "subscribed"})).await?;
    send_entries(socket, subscription, &entries).await?;
    send(socket, &json!({"type": "replayComplete", "cursor": head})).await
}

async fn send_entries(
    socket: &mut WebSocket,
    subscription: &mut Subscription,
    entries: &[Value],
) -> Result<(), axum::Error> {
    for entry in entries.iter().filter(|entry| subscription.includes(entry)) {
        send(socket, entry).await?;
    }
    // Even filtered entries advance the position in the maker-global journal.
    subscription.position += entries.len();
    Ok(())
}

async fn send(socket: &mut WebSocket, body: &Value) -> Result<(), axum::Error> {
    socket.send(Message::Text(body.to_string().into())).await
}
