//! The layer's one scripted fake (CRATE-2): replies to `GET`s by exact URL, in order (the
//! last one repeats). It cannot write: any other method is [`Error::Unsupported`].

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use super::{Boxed, Method, Reply, Request, Transport};
use crate::{Error, Result};

#[derive(Clone)]
pub enum Step {
    Reply(Reply),
    #[cfg(any(feature = "integration-tests", feature = "test-util"))]
    Unsupported(String),
}

#[derive(Default)]
pub struct Scripted {
    base: String,
    routes: Mutex<BTreeMap<String, VecDeque<Step>>>,
    /// Each request's URL and whether it carried an authorization.
    calls: Mutex<Vec<(String, bool)>>,
}

impl Scripted {
    /// Routes are written relative to `base` (the API base, `.../api/v1`).
    pub fn new(base: &str) -> Self {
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

    /// Whether every request carried an authorization.
    pub fn all_authenticated(&self) -> bool {
        self.calls.lock().unwrap().iter().all(|(_, t)| *t)
    }
}

impl Transport for Scripted {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move {
            if request.method != Method::Get {
                return Err(Error::Unsupported("forge write".into()));
            }
            let url = request.url;
            self.calls
                .lock()
                .unwrap()
                .push((url.to_owned(), request.authorization.is_some()));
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
        })
    }
}
