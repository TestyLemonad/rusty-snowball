//! HTTP/1.1 + TLS transport for the MCP endpoint.
//!
//! Hyper is used directly (instead of a higher level client) for two reasons:
//! the response body must be consumable as a stream (needed for
//! `text/event-stream`), and the dependency tree stays small and auditable.

use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::HeaderValue;
use hyper::{Method, Request, Response, StatusCode, Uri};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;

use crate::mcp::jsonrpc::truncate;

/// Convenience alias for the hyper client used by the transport.
pub type HttpsClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// Thin HTTP client bound to a single endpoint.
#[derive(Debug, Clone)]
pub struct HttpTransport {
    client: HttpsClient,
    endpoint: Uri,
    timeout: Duration,
}

impl HttpTransport {
    /// Validates the endpoint URL and prepares the TLS-enabled client.
    pub fn new(endpoint: &str, timeout: Duration) -> Result<Self> {
        let endpoint: Uri = endpoint
            .parse()
            .with_context(|| format!("некорректный MCP_ENDPOINT: {endpoint}"))?;
        if endpoint.scheme().is_none() || endpoint.authority().is_none() {
            anyhow::bail!("MCP_ENDPOINT должен содержать схему и хост: {endpoint}");
        }

        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_webpki_roots()
            .https_or_http()
            .enable_http1()
            .build();
        let client = Client::builder(TokioExecutor::new()).build(connector);

        Ok(Self {
            client,
            endpoint,
            timeout,
        })
    }

    /// Endpoint this transport posts to.
    pub fn endpoint(&self) -> &Uri {
        &self.endpoint
    }

    /// Performs a `POST` request with the given headers and body.
    pub async fn post(
        &self,
        body: Bytes,
        headers: Vec<(&'static str, String)>,
    ) -> Result<Response<Incoming>> {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(self.endpoint.clone());
        for (name, value) in headers {
            let value = HeaderValue::from_str(&value)
                .with_context(|| format!("некорректное значение заголовка {name}"))?;
            builder = builder.header(name, value);
        }
        let request = builder
            .body(Full::new(body))
            .context("не удалось собрать HTTP-запрос")?;

        let response = tokio::time::timeout(self.timeout, self.client.request(request))
            .await
            .with_context(|| format!("истёк таймаут {} мс", self.timeout.as_millis()))?
            .context("сетевая ошибка при обращении к MCP-серверу")?;

        Ok(response)
    }

    /// Reads the whole body, guarding against an unbounded response.
    pub async fn read_body(response: Response<Incoming>, limit: usize) -> Result<Vec<u8>> {
        let collected =
            tokio::time::timeout(Duration::from_secs(30), response.into_body().collect())
                .await
                .context("истёк таймаут при чтении тела ответа")?
                .context("не удалось прочитать тело ответа")?;
        let bytes = collected.to_bytes();
        if bytes.len() > limit {
            anyhow::bail!("ответ сервера больше {limit} байт");
        }
        Ok(bytes.to_vec())
    }
}

/// Human readable status + body snippet for error messages.
pub fn describe_status(status: StatusCode, body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let snippet = truncate(text.trim(), 400);
    if snippet.is_empty() {
        format!("HTTP {}", status.as_u16())
    } else {
        format!("HTTP {}: {snippet}", status.as_u16())
    }
}

/// Returns `true` for 2xx statuses.
pub fn is_success(status: StatusCode) -> bool {
    status.is_success()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_malformed_endpoints() {
        assert!(HttpTransport::new("not a url", Duration::from_secs(1)).is_err());
        assert!(HttpTransport::new("/api/v1/mcp", Duration::from_secs(1)).is_err());
    }

    #[test]
    fn accepts_https_and_http_endpoints() {
        let https = HttpTransport::new(
            "https://snowgeekbattle.ru/api/v1/mcp",
            Duration::from_secs(5),
        );
        assert!(https.is_ok());
        let local = HttpTransport::new("http://127.0.0.1:8080/mcp", Duration::from_secs(5));
        assert!(local.is_ok());
        assert_eq!(local.expect("transport").endpoint().path(), "/mcp");
    }

    #[test]
    fn status_descriptions_are_compact() {
        let status = StatusCode::UNAUTHORIZED;
        assert_eq!(describe_status(status, b""), "HTTP 401");
        assert!(describe_status(status, b"{\"error\":\"bad token\"}").contains("bad token"));
        assert!(is_success(StatusCode::ACCEPTED));
        assert!(!is_success(StatusCode::BAD_GATEWAY));
    }
}
