//! A minimal client of Striker's API (docs/api.md): plain HTTP/1.1 through hyper, which the
//! workspace already builds for axum and tonic. TLS terminates in a proxy (nginx), never here.

use http_body_util::BodyExt;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::header;
use hyper::Method;
use hyper::Request;
use hyper::Uri;
use hyper_util::rt::TokioIo;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::str::FromStr;
use std::time::Duration;
use striker_common::error::Context;
use striker_common::wire;
use striker_common::Error;
use striker_common::Result;

const TIMEOUT: Duration = Duration::from_secs(15);

/// An error response of the API: `{ "error": { "code", "message" } }`, with its HTTP status.
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

pub enum Response<T> {
    Ok(T),
    Err(ApiError),
}

pub struct Striker {
    host: String,
    port: u16,
    authority: String,
    /// Path prefix of the base URL, without a trailing slash.
    prefix: String,
}

impl Striker {
    pub fn new(base: &str) -> Result<Self> {
        let uri = Uri::from_str(base).context("strikerUrl")?;
        if uri.scheme_str() != Some("http") {
            return Err(Error::msg(
                "strikerUrl: only http:// (terminate TLS in a local proxy)",
            ));
        }
        let host = uri.host().context("strikerUrl: no host")?.to_string();
        let port = uri.port_u16().unwrap_or(80);
        Ok(Self {
            authority: uri
                .authority()
                .map(|a| a.to_string())
                .unwrap_or_else(|| host.clone()),
            host,
            port,
            prefix: uri.path().trim_end_matches('/').to_string(),
        })
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(u16, Bytes)> {
        let go = async {
            let stream = tokio::net::TcpStream::connect((self.host.as_str(), self.port))
                .await
                .context("connect to Striker")?;
            let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
                .await
                .context("HTTP handshake")?;
            tokio::spawn(conn);
            let mut req = Request::builder()
                .method(method)
                .uri(format!("{}{path}", self.prefix))
                .header(header::HOST, &self.authority);
            if body.is_some() {
                req = req.header(header::CONTENT_TYPE, "application/json");
            }
            let req = req
                .body(Full::new(Bytes::from(body.unwrap_or_default())))
                .context("request")?;
            let res = sender.send_request(req).await.context("HTTP request")?;
            let status = res.status().as_u16();
            let bytes = res
                .into_body()
                .collect()
                .await
                .context("HTTP body")?
                .to_bytes();
            Ok((status, bytes))
        };
        tokio::time::timeout(TIMEOUT, go)
            .await
            .map_err(|_| Error::msg("Striker API: timed out"))?
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Response<T>> {
        let (status, bytes) = self.request(method, path, body).await?;
        if (200..300).contains(&status) {
            return Ok(Response::Ok(
                serde_json::from_slice(&bytes).context(format!("{path}: response"))?,
            ));
        }
        #[derive(serde::Deserialize)]
        struct Body {
            error: wire::ApiError,
        }
        let e = serde_json::from_slice::<Body>(&bytes)
            .map(|b| b.error)
            .unwrap_or_else(|_| wire::ApiError {
                code: "http".into(),
                message: String::from_utf8_lossy(&bytes).into_owned(),
            });
        Ok(Response::Err(ApiError {
            status,
            code: e.code,
            message: e.message,
        }))
    }

    fn ok<T>(r: Response<T>, what: &str) -> Result<T> {
        match r {
            Response::Ok(t) => Ok(t),
            Response::Err(e) => Err(Error(format!(
                "{what}: {} {}: {}",
                e.status, e.code, e.message
            ))),
        }
    }

    pub async fn info(&self) -> Result<wire::Info> {
        Self::ok(
            self.call(Method::GET, "/v1/info", None).await?,
            "GET /v1/info",
        )
    }

    pub async fn book(&self, asset: &str) -> Result<wire::Book> {
        let path = format!("/v1/book?base={}&quote={asset}", wire::BTC);
        Self::ok(self.call(Method::GET, &path, None).await?, "GET /v1/book")
    }

    /// `POST /v1/offers`; an API error is returned, not raised, so the caller can tell them apart.
    pub async fn submit(&self, sub: &wire::OfferSubmission) -> Result<Response<wire::BookOffer>> {
        self.call(Method::POST, "/v1/offers", Some(json(sub)?))
            .await
    }
}

fn json(v: &impl Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(v).context("encode request")
}
