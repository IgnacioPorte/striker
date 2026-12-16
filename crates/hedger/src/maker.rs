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
    let frame = stream.next().await.ok_or("maker stream ended")??;
    Ok(serde_json::from_str(frame.to_text()?)?)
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

pub(crate) async fn next_fill(stream: &mut Stream) -> Result<Value> {
    loop {
        let event = read(stream).await?;
        match event["type"].as_str() {
            Some("trade") if event["state"] == "verified" => return Ok(event),
            Some("replayComplete") => continue,
            _ => return Err(format!("unexpected maker event: {event}").into()),
        }
    }
}
