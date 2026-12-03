//! The forge's REST API, as far as the install profile and `doctor` use it. A transport
//! trait keeps the callers testable with scripted replies.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// A reply is read up to this many bytes; the rest is dropped.
const MAX_BODY: usize = 1 << 20;
const TIMEOUT: Duration = Duration::from_secs(20);

/// Where a request goes.
#[derive(Clone, PartialEq, Eq)]
pub enum Target {
    /// A path under the forge's `/api/v1`, with the credential of the request.
    Api(String),
    /// Another address, read anonymously (the releases listing).
    Absolute(String),
}

/// One request. Its [`Debug`](fmt::Debug) form never shows the token.
#[derive(Clone, PartialEq, Eq)]
pub struct Req {
    pub method: &'static str,
    pub target: Target,
    pub token: Option<String>,
    pub body: Option<String>,
}

impl Req {
    pub fn get(path: impl Into<String>, token: &str) -> Req {
        Req {
            method: "GET",
            target: Target::Api(path.into()),
            token: Some(token.to_string()),
            body: None,
        }
    }
    pub fn with(method: &'static str, path: impl Into<String>, token: &str, body: &str) -> Req {
        Req {
            method,
            target: Target::Api(path.into()),
            token: Some(token.to_string()),
            body: Some(body.to_string()),
        }
    }
    pub fn anonymous(url: impl Into<String>) -> Req {
        Req {
            method: "GET",
            target: Target::Absolute(url.into()),
            token: None,
            body: None,
        }
    }
}

impl fmt::Debug for Req {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let target = match &self.target {
            Target::Api(p) | Target::Absolute(p) => p,
        };
        write!(
            f,
            "{} {target}{}",
            self.method,
            if self.token.is_some() {
                " (with a token)"
            } else {
                ""
            }
        )
    }
}

/// What came back: the status and the first [`MAX_BODY`] bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub body: String,
}

impl Reply {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    pub fn json(&self) -> Option<serde_json::Value> {
        serde_json::from_str(&self.body).ok()
    }
}

pub type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Sends requests to the forge. Errors are short and carry neither a token nor a reply
/// body.
pub trait Http: Send + Sync {
    fn send(&self, req: Req) -> Boxed<'_, Result<Reply, String>>;
}

/// The real transport: `reqwest`, no redirects (a token never follows one), a time limit.
pub struct Client {
    base: String,
    http: reqwest::Client,
}

impl Client {
    /// `url` is the forge's base URL (`[forge] url`).
    pub fn new(url: &str) -> Result<Client, String> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "cannot build an HTTP client".to_string())?;
        Ok(Client {
            base: url.trim_end_matches('/').to_string(),
            http,
        })
    }
}

impl Http for Client {
    fn send(&self, req: Req) -> Boxed<'_, Result<Reply, String>> {
        Box::pin(async move {
            let url = match &req.target {
                Target::Api(p) => format!("{}/api/v1{p}", self.base),
                Target::Absolute(u) => u.clone(),
            };
            let method = reqwest::Method::from_bytes(req.method.as_bytes())
                .map_err(|_| "bad method".to_string())?;
            let mut r = self
                .http
                .request(method, &url)
                .header("accept", "application/json");
            if let Some(t) = &req.token {
                r = r.header("authorization", format!("token {t}"));
            }
            if let Some(b) = &req.body {
                r = r.header("content-type", "application/json").body(b.clone());
            }
            let mut resp = r.send().await.map_err(|e| {
                if e.is_timeout() {
                    "timed out".to_string()
                } else if e.is_connect() {
                    "connection failed".to_string()
                } else {
                    "request failed".to_string()
                }
            })?;
            let status = resp.status().as_u16();
            let mut body = Vec::new();
            while body.len() < MAX_BODY {
                match resp.chunk().await {
                    Ok(Some(c)) => body.extend_from_slice(&c),
                    Ok(None) => break,
                    Err(_) => return Err("reading the reply failed".into()),
                }
            }
            body.truncate(MAX_BODY);
            Ok(Reply {
                status,
                body: String::from_utf8_lossy(&body).into_owned(),
            })
        })
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::sync::Mutex;

    use super::*;

    type Handler = Box<dyn Fn(&Req) -> Result<Reply, String> + Send + Sync>;

    /// Replies from a function; records the requests it saw.
    pub struct Scripted {
        pub seen: Mutex<Vec<Req>>,
        handler: Handler,
    }

    impl Scripted {
        pub fn new(f: impl Fn(&Req) -> Result<Reply, String> + Send + Sync + 'static) -> Scripted {
            Scripted {
                seen: Mutex::new(Vec::new()),
                handler: Box::new(f),
            }
        }
    }

    impl Http for Scripted {
        fn send(&self, req: Req) -> Boxed<'_, Result<Reply, String>> {
            self.seen.lock().unwrap().push(req.clone());
            let out = (self.handler)(&req);
            Box::pin(async move { out })
        }
    }

    pub fn reply(status: u16, body: &str) -> Result<Reply, String> {
        Ok(Reply {
            status,
            body: body.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_never_shows_its_token() {
        let r = Req::with("POST", "/x", "s3cret-token", "{}");
        let shown = format!("{r:?}");
        assert!(!shown.contains("s3cret-token"), "{shown}");
        assert!(shown.contains("with a token"));
    }

    #[test]
    fn replies_classify() {
        let ok = Reply {
            status: 204,
            body: String::new(),
        };
        assert!(ok.ok());
        assert!(
            !Reply {
                status: 403,
                body: "{}".into()
            }
            .ok()
        );
        assert!(
            Reply {
                status: 200,
                body: "{\"a\":1}".into()
            }
            .json()
            .is_some()
        );
    }
}
