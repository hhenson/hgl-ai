//! The one [`Transport`] (CRATE-2): a [`Request`] in; status, headers and a bounded body
//! out. The authorization header's value and the media type are the provider's.
//!
//! Neither a request's nor a reply's [`Debug`](std::fmt::Debug) form, nor an error, carries
//! the authorization, a body, or a URL's userinfo, query or fragment.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use crate::{Error, Result};

pub const TIMEOUT_S: u32 = 30;
const TIMEOUT: Duration = Duration::from_secs(TIMEOUT_S as u64);

/// The JSON media type.
pub const JSON: &str = "application/json";
/// A unified diff's media type.
pub const TEXT: &str = "text/plain";

pub type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A request's HTTP method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Patch,
    Put,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }
}

/// One request to an absolute URL. A reply body longer than `max` bytes is
/// [`Error::ResponseTooLarge`].
#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub method: Method,
    pub url: &'a str,
    /// The `Accept` header's value.
    pub accept: &'a str,
    /// The `Authorization` header's whole value (the provider's scheme and its token).
    pub authorization: Option<&'a str>,
    /// A JSON body.
    pub body: Option<&'a serde_json::Value>,
    pub max: usize,
}

impl<'a> Request<'a> {
    /// A `GET` of `url`, read as `accept`.
    pub fn get(url: &'a str, accept: &'a str, authorization: Option<&'a str>, max: usize) -> Self {
        Self {
            method: Method::Get,
            url,
            accept,
            authorization,
            body: None,
            max,
        }
    }

    /// A write with an optional JSON body, read as JSON.
    pub fn write(
        method: Method,
        url: &'a str,
        body: Option<&'a serde_json::Value>,
        authorization: Option<&'a str>,
        max: usize,
    ) -> Self {
        Self {
            method,
            url,
            accept: JSON,
            authorization,
            body,
            max,
        }
    }

    /// The same request to `url` (a next page).
    pub fn at<'b>(&self, url: &'b str) -> Request<'b>
    where
        'a: 'b,
    {
        Request { url, ..*self }
    }
}

impl fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("url", &redact_url(self.url))
            .field("accept", &self.accept)
            .field("authorization", &self.authorization.map(|_| "<redacted>"))
            .field("body", &self.body.map(|_| "<redacted>"))
            .field("max", &self.max)
            .finish()
    }
}

/// `url` without its userinfo, query and fragment: what a [`Debug`](fmt::Debug) form may
/// show of it.
pub(crate) fn redact_url(url: &str) -> String {
    let (head, dropped) = match url.find(['?', '#']) {
        Some(i) => (&url[..i], true),
        None => (url, false),
    };
    let (scheme, rest) = match head.find("://") {
        Some(i) => (&head[..i + 3], &head[i + 3..]),
        None => ("", head),
    };
    let end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..end];
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let mut out = format!("{scheme}{host}{}", &rest[end..]);
    if dropped {
        out.push_str("?<redacted>");
    }
    out
}

/// A reply: the status, every header field (each name's fields in wire order, names in lower case, a value
/// that is not text as `None`), and at most the requested body bytes. The header block
/// itself is bounded by the HTTP client (hyper's read buffer and header count).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, Option<String>)>,
    pub body: String,
}

impl Reply {
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// The reply with header `name` set to `value` added.
    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers
            .push((name.to_ascii_lowercase(), Some(value.into())));
        self
    }

    /// The first field of header `name` on the wire, if it is there and is text. A later
    /// field of the same name never stands in for a first that is not text.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .and_then(|(_, v)| v.as_deref())
    }

    /// Every field of header `name`, in wire order; `None` for one that is not text.
    pub fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = Option<&'a str>> {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_deref())
    }
}

impl Reply {
    /// A `gh api --include` answer as a reply: the status line's code (200 when there is
    /// none), its header fields, and the body after them. Output that does not start with a
    /// status line is all body (200); a status line and fields with no blank line after
    /// them leave an empty body.
    pub fn from_included(raw: &str) -> Self {
        let (head, body) = split_included(raw);
        let Some(head) = head else {
            return Self::new(200, raw);
        };
        let mut lines = head.lines();
        let status = lines
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(200);
        let mut reply = Self::new(status, body);
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                reply = reply.with_header(name.trim(), value.trim());
            }
        }
        reply
    }
}

/// The status line and header fields `gh api --include` prints, and the body after the
/// first blank line (`\r\n\r\n` or `\n\n`, whichever comes first). Output that does not
/// start with a status line is all body.
pub fn split_included(t: &str) -> (Option<&str>, &str) {
    if !t.starts_with("HTTP/") {
        return (None, t);
    }
    let end = [("\r\n\r\n", 4), ("\n\n", 2)]
        .iter()
        .filter_map(|(sep, n)| t.find(sep).map(|i| (i, *n)))
        .min();
    match end {
        Some((i, n)) => (Some(&t[..i]), &t[i + n..]),
        None => (Some(t), ""),
    }
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reply")
            .field("status", &self.status)
            .field(
                "headers",
                &self.headers.iter().map(|(k, _)| k).collect::<Vec<_>>(),
            )
            .field("body", &format_args!("<{} bytes>", self.body.len()))
            .finish()
    }
}

/// Sends one request. A transport that cannot make a request refuses with
/// [`Error::Unsupported`].
pub trait Transport: Send + Sync {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<Reply>>;

    /// A create needs the body only on 201. Keep a rejection status even
    /// if the server drops the connection before sending its error page.
    fn send_create<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<Reply>>;

    /// For writes whose effect is checked separately. The status is the
    /// acknowledgement even if the response body never arrives.
    fn send_status<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<u16>> {
        Box::pin(async move { Ok(self.send(request).await?.status) })
    }
}

/// The real transport: `reqwest`, no redirects (a token never follows one), a time limit.
pub struct Http {
    client: reqwest::Client,
}

impl Http {
    pub fn new() -> Result<Self> {
        Self::build(None, TIMEOUT)
    }

    pub fn with_timeout(timeout: Duration) -> Result<Self> {
        Self::build(None, timeout)
    }

    /// One connection per request: a kept connection to a forge that was killed and started
    /// again is reset under the first request after the restart.
    pub fn without_idle_pool() -> Result<Self> {
        Self::build(Some(0), TIMEOUT)
    }

    fn build(max_idle_per_host: Option<usize>, timeout: Duration) -> Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!("hgl-ai/", env!("CARGO_PKG_VERSION")))
            // Let the connector report a stalled TCP/TLS setup before
            // the overall deadline loses the phase of the failure.
            .connect_timeout(timeout / 2)
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(n) = max_idle_per_host {
            builder = builder.pool_max_idle_per_host(n);
        }
        let client = builder
            .build()
            .map_err(|_| transport_error("cannot build an HTTP client"))?;
        Ok(Self { client })
    }
}

fn transport_error(msg: &str) -> Error {
    Error::Response {
        what: "forge request".into(),
        msg: msg.into(),
    }
}

impl Transport for Http {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move { read_reply(self.response(request).await?, request.max).await })
    }

    fn send_create<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move {
            let response = self.response(request).await?;
            if response.status() != reqwest::StatusCode::CREATED {
                return Ok(Reply::new(response.status().as_u16(), ""));
            }
            read_reply(response, request.max).await
        })
    }

    fn send_status<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<u16>> {
        Box::pin(async move { Ok(self.response(request).await?.status().as_u16()) })
    }
}

impl Http {
    async fn response(&self, request: Request<'_>) -> Result<reqwest::Response> {
        let method = match request.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Patch => reqwest::Method::PATCH,
            Method::Put => reqwest::Method::PUT,
            Method::Delete => reqwest::Method::DELETE,
        };
        let mut req = self
            .client
            .request(method, request.url)
            .header(reqwest::header::ACCEPT, request.accept);
        if let Some(authorization) = request.authorization {
            req = req.header(reqwest::header::AUTHORIZATION, authorization);
        }
        if let Some(body) = request.body {
            req = req
                .header(reqwest::header::CONTENT_TYPE, JSON)
                .body(serde_json::to_vec(body).map_err(|_| Error::NotSent)?);
        }
        req.send().await.map_err(|e| {
            if e.is_builder() || e.is_connect() {
                Error::NotSent
            } else if e.is_timeout() {
                transport_error("timed out")
            } else {
                transport_error("request failed")
            }
        })
    }
}

/// The headers a [`Reply`] carries: every field in wire order, a value that is not text
/// kept as `None` so that [`Reply::header`] still answers by the first field.
pub(crate) fn reply_headers(map: &reqwest::header::HeaderMap) -> Vec<(String, Option<String>)> {
    map.iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().ok().map(str::to_owned),
            )
        })
        .collect()
}

/// Read at most `max` bytes of the reply.
async fn read_reply(mut resp: reqwest::Response, max: usize) -> Result<Reply> {
    let status = resp.status().as_u16();
    let headers = reply_headers(resp.headers());
    if resp.content_length().is_some_and(|n| n > max as u64) {
        return Err(Error::ResponseTooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| transport_error("reading the reply failed"))?
    {
        if body.len() + chunk.len() > max {
            return Err(Error::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    let body = String::from_utf8(body).map_err(|_| transport_error("reply is not UTF-8"))?;
    Ok(Reply {
        status,
        headers,
        body,
    })
}
