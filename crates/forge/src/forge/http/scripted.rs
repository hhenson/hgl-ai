//! The layer's one scripted fake (CRATE-2): either a read-only route table (replies to
//! `GET`s by exact URL, in order, with the last repeating; any other method is
//! [`Error::Unsupported`]) or a handler function (handles any method and records every
//! request it saw).

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::Mutex;

use super::{Boxed, Method, Reply, Request, Transport};
use crate::{Error, Result};

/// One request recorded by [`Scripted`]. Its [`Debug`](fmt::Debug) form never shows the
/// authorization, the body, or the URL's userinfo, query or fragment.
#[derive(Clone, PartialEq, Eq)]
pub struct Recorded {
    pub method: Method,
    pub url: String,
    pub accept: String,
    pub authorization: Option<String>,
    pub body: Option<serde_json::Value>,
    pub max: usize,
}

impl Recorded {
    fn from_request(request: &Request<'_>) -> Self {
        Self {
            method: request.method,
            url: request.url.to_owned(),
            accept: request.accept.to_owned(),
            authorization: request.authorization.map(str::to_owned),
            body: request.body.cloned(),
            max: request.max,
        }
    }
}

impl fmt::Debug for Recorded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recorded")
            .field("method", &self.method)
            .field("url", &super::transport::redact_url(&self.url))
            .field("accept", &self.accept)
            .field(
                "authorization",
                &self.authorization.as_ref().map(|_| "<redacted>"),
            )
            .field("body", &self.body.as_ref().map(|_| "<redacted>"))
            .field("max", &self.max)
            .finish()
    }
}

#[derive(Clone)]
pub enum Step {
    Reply(Reply),
    #[cfg(any(feature = "integration-tests", feature = "test-util"))]
    Unsupported(String),
}

type Handler = Box<dyn Fn(&Request<'_>) -> std::result::Result<Reply, String> + Send + Sync>;

#[derive(Default)]
pub struct Scripted {
    base: String,
    routes: Mutex<BTreeMap<String, VecDeque<Step>>>,
    handler: Option<Handler>,
    /// Each request's URL and whether it carried an authorization.
    calls: Mutex<Vec<(String, bool)>>,
    /// Every request seen, in order.
    seen: Mutex<Vec<Recorded>>,
}

impl Scripted {
    /// Routes are written relative to `base` (the API base, `.../api/v1`).
    pub fn new(base: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            ..Self::default()
        }
    }

    /// A scripted transport backed by a handler function for any HTTP method.
    /// An `Err(msg)` becomes a transport [`Error::Response`].
    pub fn handler(
        base: &str,
        f: impl Fn(&Request<'_>) -> std::result::Result<Reply, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            handler: Some(Box::new(f)),
            ..Self::default()
        }
    }

    pub fn base(&self) -> &str {
        &self.base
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
    pub fn ok(self, rel: &str, body: &str) -> Self {
        self.reply(rel, 200, body, None, None)
    }

    /// A list page with its `X-Total-Count` and optional `Link` next URL.
    pub fn page(self, rel: &str, body: &str, total: usize, next: Option<&str>) -> Self {
        let link = next.map(|n| format!("<{n}>; rel=\"next\""));
        self.reply(rel, 200, body, Some(total), link.as_deref())
    }

    pub fn status(self, rel: &str, status: u16) -> Self {
        self.reply(rel, status, "{\"message\":\"secret-in-body\"}", None, None)
    }

    /// A reply with an optional `X-Total-Count` and `Link` header.
    pub fn reply(
        self,
        rel: &str,
        status: u16,
        body: &str,
        total: Option<usize>,
        link: Option<&str>,
    ) -> Self {
        let mut reply = Reply::new(status, body);
        if let Some(link) = link {
            reply = reply.with_header("link", link);
        }
        if let Some(total) = total {
            reply = reply.with_header("x-total-count", total.to_string());
        }
        self.push(rel, Step::Reply(reply));
        self
    }

    #[cfg(any(feature = "integration-tests", feature = "test-util"))]
    pub fn unsupported(self, rel: &str, op: &str) -> Self {
        self.push(rel, Step::Unsupported(op.to_owned()));
        self
    }

    /// URLs asked, relative to the base where they are under it.
    pub fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(u, _)| {
                u.strip_prefix(&format!("{}/", self.base))
                    .unwrap_or(u)
                    .to_owned()
            })
            .collect()
    }

    /// Every request recorded in order.
    pub fn seen(&self) -> Vec<Recorded> {
        self.seen.lock().unwrap().clone()
    }

    /// Whether every request carried an authorization.
    pub fn all_authenticated(&self) -> bool {
        self.calls.lock().unwrap().iter().all(|(_, t)| *t)
    }
}

impl Transport for Scripted {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<Reply>> {
        let result = if let Some(handler) = &self.handler {
            self.calls
                .lock()
                .unwrap()
                .push((request.url.to_owned(), request.authorization.is_some()));
            self.seen
                .lock()
                .unwrap()
                .push(Recorded::from_request(&request));
            match handler(&request) {
                Ok(r) if r.body.len() > request.max => Err(Error::ResponseTooLarge),
                Ok(r) => Ok(r),
                Err(msg) => Err(Error::Response {
                    what: "forge request".into(),
                    msg,
                }),
            }
        } else if request.method != Method::Get {
            Err(Error::Unsupported("forge write".into()))
        } else {
            let url = request.url;
            self.calls
                .lock()
                .unwrap()
                .push((url.to_owned(), request.authorization.is_some()));
            self.seen
                .lock()
                .unwrap()
                .push(Recorded::from_request(&request));
            let step = {
                let mut routes = self.routes.lock().unwrap();
                match routes.get_mut(url) {
                    Some(q) if q.len() > 1 => q.pop_front(),
                    Some(q) => q.front().cloned(),
                    None => None,
                }
            };
            match step {
                Some(Step::Reply(r)) if r.body.len() > request.max => Err(Error::ResponseTooLarge),
                Some(Step::Reply(r)) => Ok(r),
                #[cfg(any(feature = "integration-tests", feature = "test-util"))]
                Some(Step::Unsupported(op)) => Err(Error::Unsupported(op)),
                None => Ok(Reply::new(599, format!("unscripted {url}"))),
            }
        };
        Box::pin(async move { result })
    }
}
