//! Keep reporting progress independent of the indexer. Restart at the last committed event.
use crate::service::log;
use crate::store::Store;
use futures::SinkExt;
use futures::StreamExt;
use serde_json::json;
use std::time::Duration;
use striker_common::error::Context;
use striker_common::wire::Event;
use striker_common::Result;
use tokio_tungstenite::tungstenite::Message;

/// One subscription per offer: its cursor must not skip another offer's history on restart.
pub(crate) async fn watch(store: Store, base: String, offer_id: String) {
    let url = format!(
        "{}/v1/ws",
        base.trim_end_matches('/').replacen("http:", "ws:", 1)
    );
    loop {
        if let Err(e) = subscribe(&store, &url, &offer_id).await {
            log(format!("trade feed {offer_id}: {e}"));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn subscribe(store: &Store, url: &str, offer_id: &str) -> Result<()> {
    let mut since = store.cursor(offer_id).await?;
    loop {
        let (mut socket, _) = tokio_tungstenite::connect_async(url)
            .await
            .context("trade connection")?;
        let request =
            json!({"type":"subscribe", "topics":[format!("offer:{offer_id}")], "since":since});
        socket
            .send(Message::Text(request.to_string().into()))
            .await
            .context("subscribe to offer")?;
        // The server sends at most 10,000 events per replay (docs/api.md §6.1). Reconnect
        // at that boundary even on a busy stream; anything in flight is replayable.
        let mut count = 0;
        loop {
            let frame = socket
                .next()
                .await
                .context("trade connection closed")?
                .context("read trade")?;
            let Message::Text(text) = frame else { continue };
            let event: Event = serde_json::from_str(&text).context("offer event")?;
            if event.offer_id() != offer_id || event.cursor() <= since {
                continue;
            }
            store.remember(&event).await?;
            since = event.cursor();
            count += 1;
            if count == 10_000 {
                break;
            }
        }
    }
}
