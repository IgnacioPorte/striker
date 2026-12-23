//! Only the bid quote command and verified-trade subscription of docs/maker-api.md.

use crate::Bid;
use crate::Result;
use futures::SinkExt;
use futures::StreamExt;
use http_body_util::BodyExt;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::Request;
use hyper_util::rt::TokioIo;
use serde_json::json;
use serde_json::Value;
use std::net::SocketAddr;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::WebSocketStream;

pub(crate) type Stream = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(crate) async fn post_bid(addr: SocketAddr, offer: &str, bid: &Bid) -> Result<Value> {
    let (mut http, conn) = http1::handshake(TokioIo::new(TcpStream::connect(addr).await?)).await?;
    tokio::spawn(conn);
    // The maker receives sats and pays asset units. Size == minFill offers only the priced lot.
    let payout = bid.max_payout_demo_raw.to_string();
    let terms = json!({"commandId":"hedger-rehearsal-a",
        "rate":{"num":bid.quantity_sats.to_string(), "den":payout},
        "size":payout, "minFill":payout, "ttlSecs":"3"});
    let req = Request::post(format!("/v1/quotes/{offer}"))
        .header("host", addr.to_string())
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(terms.to_string())))?;
    let response = http.send_request(req).await?;
    let status = response.status();
    let body: Value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    let q = &body["quote"];
    if !status.is_success()
        || body["rest"] != "accepted"
        || q["offerId"] != offer
        || q["side"] != "buyBtc"
        || q["rate"] != terms["rate"]
        || q["minFill"] != terms["minFill"]
        || q["quoteId"].as_str().is_none_or(str::is_empty)
    {
        return Err(format!("buyBtc quote not accepted as requested ({status}): {body}").into());
    }
    Ok(q.clone())
}

async fn read(stream: &mut Stream) -> Result<Value> {
    loop {
        let frame = stream.next().await.ok_or("maker stream ended")??;
        match frame {
            // Tungstenite queues the reply automatically. Flush it before waiting for more data.
            Message::Ping(_) => stream.flush().await?,
            Message::Pong(_) => {}
            Message::Close(_) => return Err("maker stream closed".into()),
            Message::Text(_) | Message::Binary(_) | Message::Frame(_) => {
                return Ok(serde_json::from_str(frame.to_text()?)?);
            }
        }
    }
}

pub(crate) async fn subscribe(
    addr: SocketAddr,
    offer: &str,
    since: Option<String>,
) -> Result<Stream> {
    let (mut stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/ws")).await?;
    let sub = json!({"type":"subscribe", "topics":[format!("offer:{offer}")], "since":since});
    stream.send(Message::Text(sub.to_string().into())).await?;
    let ack = read(&mut stream).await?;
    if ack["type"] != "subscribed" {
        return Err(format!("maker subscription rejected: {ack}").into());
    }
    Ok(stream)
}

pub(crate) enum Event {
    Fill(Value),
    ReplayComplete,
}

pub(crate) async fn next_event(stream: &mut Stream) -> Result<Event> {
    let event = read(stream).await?;
    match event["type"].as_str() {
        Some("trade") if event["state"] == "verified" => Ok(Event::Fill(event)),
        Some("replayComplete") => Ok(Event::ReplayComplete),
        _ => Err(format!("unexpected maker event: {event}").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::next_event;
    use super::subscribe;
    use super::Event;
    use futures::SinkExt;
    use futures::StreamExt;
    use hyper::body::Bytes;
    use serde_json::json;
    use serde_json::Value;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    #[tokio::test]
    async fn control_frames_do_not_interrupt_subscription() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
            let addr = listener.local_addr().expect("loopback address");
            let peer = async {
                let (tcp, _) = listener.accept().await.expect("accept TCP");
                let mut socket = tokio_tungstenite::accept_async(tcp).await.expect("upgrade");
                let sub = socket
                    .next()
                    .await
                    .expect("subscribe frame")
                    .expect("subscribe");
                assert_eq!(
                    serde_json::from_str::<Value>(sub.to_text().expect("text")).expect("JSON"),
                    json!({"type":"subscribe", "topics":["offer:fixture"], "since":null})
                );
                let payload = Bytes::from_static(b"keepalive");
                socket
                    .send(Message::Pong(payload.clone()))
                    .await
                    .expect("send Pong");
                socket
                    .send(Message::Ping(payload.clone()))
                    .await
                    .expect("send Ping");
                assert_eq!(
                    socket.next().await.expect("Pong frame").expect("read Pong"),
                    Message::Pong(payload)
                );
                socket
                    .send(Message::text(r#"{"type":"subscribed"}"#))
                    .await
                    .expect("acknowledge");
                socket
                    .send(Message::Pong(Bytes::new()))
                    .await
                    .expect("send post-ack Pong");
                socket
                    .send(Message::text(r#"{"type":"replayComplete","cursor":null}"#))
                    .await
                    .expect("complete empty replay");
            };
            let client = async {
                let mut stream = subscribe(addr, "fixture", None)
                    .await
                    .expect("subscribe through control frames");
                assert!(matches!(
                    next_event(&mut stream).await.expect("read replay outcome"),
                    Event::ReplayComplete
                ));
            };
            tokio::join!(peer, client);
        })
        .await
        .expect("control exchange before deadline");
    }
}
