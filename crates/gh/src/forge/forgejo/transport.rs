//! The Forgejo provider's HTTP transport: one bounded, authenticated `GET` per call.
//!
//! A trait keeps the provider testable with scripted replies. Neither a request's
//! [`Debug`](std::fmt::Debug) form nor an error carries the token or a reply body.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use crate::{Error, Result};

const TIMEOUT: Duration = Duration::from_secs(30);

/// What a reply body is read as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accept {
    Json,
    /// A unified diff (`text/plain`).
    Diff,
}

/// The status, the paging headers the provider reads, and at most the requested body bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    /// The `Link` header's value, if any.
    pub link: Option<String>,
    /// The `X-Total-Count` header's value, if any.
    pub total_count: Option<String>,
    pub body: String,
}

pub type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A write's HTTP method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Post,
    Patch,
    Put,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }
}

/// Sends one request to an absolute URL. `token` goes in the `Authorization` header only.
/// A body longer than `max` bytes is [`Error::ResponseTooLarge`].
pub trait Transport: Send + Sync {
    fn get<'a>(
        &'a self,
        url: &'a str,
        accept: Accept,
        token: Option<&'a str>,
        max: usize,
    ) -> Boxed<'a, Result<Reply>>;

    /// One write with an optional JSON body, read as JSON. A transport that cannot write
    /// refuses with [`Error::Unsupported`].
    fn send<'a>(
        &'a self,
        method: Method,
        url: &'a str,
        body: Option<&'a serde_json::Value>,
        token: &'a str,
        max: usize,
    ) -> Boxed<'a, Result<Reply>> {
        let _ = (method, url, body, token, max);
        Box::pin(async { Err(Error::Unsupported("forge write".into())) })
    }
}

/// The real transport: `reqwest`, no redirects (a token never follows one), a time limit.
pub struct Http {
    client: reqwest::Client,
}

impl Http {
    pub fn new() -> Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .user_agent(concat!("hgl-ai/", env!("CARGO_PKG_VERSION")))
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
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

fn header(resp: &reqwest::Response, name: &str) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.chars().take(4096).collect())
}

impl Transport for Http {
    fn get<'a>(
        &'a self,
        url: &'a str,
        accept: Accept,
        token: Option<&'a str>,
        max: usize,
    ) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move {
            let mut req = self.client.get(url).header(
                reqwest::header::ACCEPT,
                match accept {
                    Accept::Json => "application/json",
                    Accept::Diff => "text/plain",
                },
            );
            if let Some(token) = token {
                req = req.header(reqwest::header::AUTHORIZATION, format!("token {token}"));
            }
            exchange(req, max).await
        })
    }

    fn send<'a>(
        &'a self,
        method: Method,
        url: &'a str,
        body: Option<&'a serde_json::Value>,
        token: &'a str,
        max: usize,
    ) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move {
            let method = match method {
                Method::Post => reqwest::Method::POST,
                Method::Patch => reqwest::Method::PATCH,
                Method::Put => reqwest::Method::PUT,
                Method::Delete => reqwest::Method::DELETE,
            };
            let mut req = self
                .client
                .request(method, url)
                .header(reqwest::header::ACCEPT, "application/json")
                .header(reqwest::header::AUTHORIZATION, format!("token {token}"));
            if let Some(body) = body {
                req = req
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(serde_json::to_vec(body).map_err(|_| transport_error("bad body"))?);
            }
            exchange(req, max).await
        })
    }
}

/// Send `req` and read at most `max` bytes of its reply.
async fn exchange(req: reqwest::RequestBuilder, max: usize) -> Result<Reply> {
    let mut resp = req.send().await.map_err(|e| {
        transport_error(if e.is_timeout() {
            "timed out"
        } else if e.is_connect() {
            "cannot connect"
        } else {
            "request failed"
        })
    })?;
    let status = resp.status().as_u16();
    let link = header(&resp, "link");
    let total_count = header(&resp, "x-total-count");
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
        link,
        total_count,
        body,
    })
}

/// A scripted transport for tests: replies by exact URL, in order (the last one repeats).
#[cfg(test)]
pub(crate) mod scripted {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::Mutex;

    use super::{Accept, Boxed, Reply, Transport};
    use crate::{Error, Result};

    #[derive(Clone)]
    pub(crate) enum Step {
        Reply(Reply),
        #[cfg(feature = "integration-tests")]
        Unsupported(String),
    }

    #[derive(Default)]
    pub(crate) struct Scripted {
        base: String,
        routes: Mutex<BTreeMap<String, VecDeque<Step>>>,
        calls: Mutex<Vec<(String, Accept, bool)>>,
    }

    impl Scripted {
        /// Routes are written relative to `base` (the API base, `.../api/v1`).
        pub(crate) fn new(base: &str) -> Self {
            Self {
                base: base.trim_end_matches('/').to_owned(),
                ..Self::default()
            }
        }

        fn push(&self, rel: &str, step: Step) {
            let url = format!("{}/{}", self.base, rel.trim_start_matches('/'));
            self.routes
                .lock()
                .unwrap()
                .entry(url)
                .or_default()
                .push_back(step);
        }

        /// A JSON (or text) reply with status 200.
        pub(crate) fn ok(self, rel: &str, body: &str) -> Self {
            self.reply(rel, 200, body, None, None)
        }

        /// A list page with its `X-Total-Count` and optional `Link` next URL.
        pub(crate) fn page(self, rel: &str, body: &str, total: usize, next: Option<&str>) -> Self {
            let link = next.map(|n| format!("<{n}>; rel=\"next\""));
            self.reply(rel, 200, body, Some(total), link.as_deref())
        }

        pub(crate) fn status(self, rel: &str, status: u16) -> Self {
            self.reply(rel, status, "{\"message\":\"secret-in-body\"}", None, None)
        }

        pub(crate) fn reply(
            self,
            rel: &str,
            status: u16,
            body: &str,
            total: Option<usize>,
            link: Option<&str>,
        ) -> Self {
            self.push(
                rel,
                Step::Reply(Reply {
                    status,
                    link: link.map(str::to_owned),
                    total_count: total.map(|t| t.to_string()),
                    body: body.to_owned(),
                }),
            );
            self
        }

        #[cfg(feature = "integration-tests")]
        pub(crate) fn unsupported(self, rel: &str, op: &str) -> Self {
            self.push(rel, Step::Unsupported(op.to_owned()));
            self
        }

        /// URLs asked, relative to the base where they are under it.
        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(u, _, _)| {
                    u.strip_prefix(&format!("{}/", self.base))
                        .unwrap_or(u)
                        .to_owned()
                })
                .collect()
        }

        /// Whether every request carried a token.
        pub(crate) fn all_authenticated(&self) -> bool {
            self.calls.lock().unwrap().iter().all(|(_, _, t)| *t)
        }
    }

    impl Transport for Scripted {
        fn get<'a>(
            &'a self,
            url: &'a str,
            accept: Accept,
            token: Option<&'a str>,
            max: usize,
        ) -> Boxed<'a, Result<Reply>> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push((url.to_owned(), accept, token.is_some()));
                let step = {
                    let mut routes = self.routes.lock().unwrap();
                    match routes.get_mut(url) {
                        Some(q) if q.len() > 1 => q.pop_front(),
                        Some(q) => q.front().cloned(),
                        None => None,
                    }
                };
                match step {
                    Some(Step::Reply(r)) if r.body.len() > max => Err(Error::ResponseTooLarge),
                    Some(Step::Reply(r)) => Ok(r),
                    #[cfg(feature = "integration-tests")]
                    Some(Step::Unsupported(op)) => Err(Error::Unsupported(op)),
                    None => Ok(Reply {
                        status: 599,
                        body: format!("unscripted {url}"),
                        ..Reply::default()
                    }),
                }
            })
        }
    }
}
