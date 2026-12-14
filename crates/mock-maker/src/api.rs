use crate::fixture::Fill;
use crate::fixture::Fixture;
use crate::fixture::QuoteUpdate;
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
        .route("/mock/advance", post(advance))
        .route("/mock/disconnect", post(disconnect))
        .with_state(App {
            fixture: Arc::new(Mutex::new(fixture)),
            stream: format!("{:032x}", rand::random::<u128>()),
            appended: watch::channel(()).0,
            disconnect: watch::channel(()).0,
        })
}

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
) -> Result<Json<Value>, ApiError> {
    Ok(Json(app.fixture().quote(&id, read_body(body)?)?))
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

fn subscribe(app: &App, text: &str) -> Result<usize, ApiError> {
    let ClientMessage::Subscribe { topics, since } = serde_json::from_str(text)
        .map_err(|e| ApiError::bad("invalid_subscription", e.to_string()))?;
    let offer_topic = format!("offer:{}", app.fixture().offer_id);
    // The fixture has just one offer, so both valid topics select the same journal.
    if topics.is_empty() || topics.iter().any(|t| t != "trades" && t != &offer_topic) {
        return Err(ApiError::bad(
            "invalid_subscription",
            "select trades or the fixture's offer topic",
        ));
    }
    app.position(since.as_deref())
}

async fn trade_session(socket: &mut WebSocket, app: App) {
    // Register before taking the first journal snapshot. Notifications are only wake-ups;
    // the journal, not the channel, supplies every entry even when notifications coalesce.
    let mut appended = app.appended.subscribe();
    let Some(Ok(Message::Text(text))) = socket.recv().await else {
        return;
    };
    let mut position = match subscribe(&app, &text) {
        Ok(position) => position,
        Err(err) => {
            let mut body = err.body();
            body["type"] = json!("error");
            let _ = send(socket, &body).await;
            let _ = socket.send(Message::Close(None)).await;
            return;
        }
    };
    if send(socket, &json!({"type": "subscribed"})).await.is_err() {
        return;
    }
    loop {
        let entries = app.fixture().trades[position..].to_vec();
        for entry in entries {
            if send(socket, &entry).await.is_err() {
                return;
            }
            position += 1;
        }
        tokio::select! {
            _ = appended.changed() => {}
            message = socket.recv() => match message {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return,
            },
        }
    }
}

async fn send(socket: &mut WebSocket, body: &Value) -> Result<(), axum::Error> {
    socket.send(Message::Text(body.to_string().into())).await
}
