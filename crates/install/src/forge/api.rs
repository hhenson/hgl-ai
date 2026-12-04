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

/// The real transport: `reqwest`, no redirects (a token never follows one), no kept
/// connections, a time limit.
pub struct Client {
    base: String,
    http: reqwest::Client,
}

impl Client {
    /// `url` is the forge's base URL (`[forge] url`).
    pub fn new(url: &str) -> Result<Client, String> {
        Client::with_api(format!("{}/api/v1", url.trim_end_matches('/')))
    }

    /// The client for an installation: its API route, which a profile may keep apart from
    /// the web and Git routes.
    pub fn for_install(f: &hgl_ai_config::ForgeInstall) -> Result<Client, String> {
        Client::with_api(f.api_url())
    }

    fn with_api(api: String) -> Result<Client, String> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            // One connection per request: a kept connection to a forge that was killed and
            // started again is reset under the first request after the restart.
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|_| "cannot build an HTTP client".to_string())?;
        Ok(Client {
            base: api.trim_end_matches('/').to_string(),
            http,
        })
    }
}

impl Http for Client {
    fn send(&self, req: Req) -> Boxed<'_, Result<Reply, String>> {
        Box::pin(async move {
            let url = match &req.target {
                Target::Api(p) => format!("{}{p}", self.base),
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
    fn an_installation_reaches_the_api_where_its_profile_puts_it() {
        let mut f: hgl_ai_config::ForgeInstall = toml::from_str(
            "product = \"forgejo\"\nlts_line = \"15\"\nversion = \"15.0.12\"\nurl = \"https://web.example/forge/\"\nbinary = \"/usr/local/bin/forgejo\"\n",
        )
        .unwrap();
        // No profile: the API is under the connection address.
        let c = Client::for_install(&f).unwrap();
        assert_eq!(
            c.base,
            "https://web.example/forge/api/v1".trim_end_matches('/')
        );
        // A profile's API base, apart from its web base, is used as it is given.
        f.api_base = "https://api.example/v1/".into();
        let c = Client::for_install(&f).unwrap();
        assert_eq!(c.base, "https://api.example/v1");
        assert_eq!(
            Client::new("https://x.example/").unwrap().base,
            "https://x.example/api/v1"
        );
    }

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

/// Real sockets (a reset connection, an address bound again): the path-gated integration tier,
/// not the unit tests (hgl-ai#305).
#[cfg(all(test, feature = "integration-tests"))]
mod live {
    use super::*;

    /// A server that answers one request on a kept-alive connection, then resets it as a killed
    /// process's kernel would.
    fn serve_then_reset(
        listener: std::net::TcpListener,
        reset: std::sync::mpsc::Receiver<()>,
    ) -> std::thread::JoinHandle<()> {
        use std::io::{Read as _, Write as _};
        use std::os::fd::AsRawFd as _;
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = conn.read(&mut buf).unwrap();
                seen.extend_from_slice(&buf[..n]);
            }
            conn.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}",
            )
            .unwrap();
            reset.recv().unwrap();
            let linger = libc::linger {
                l_onoff: 1,
                l_linger: 0,
            };
            // SAFETY: a valid socket and a correctly sized option.
            unsafe {
                libc::setsockopt(
                    conn.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_LINGER,
                    (&raw const linger).cast(),
                    std::mem::size_of::<libc::linger>() as libc::socklen_t,
                );
            }
            drop(conn);
            drop(listener);
        })
    }

    /// The restart check of the live forge test: a forge that is killed and started again on
    /// its address is read by the same transport. A kept connection to the old process must
    /// not be what the first request goes down.
    #[tokio::test]
    async fn the_transport_reads_a_server_that_was_killed_and_started_again() {
        for round in 0..20 {
            let a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = a.local_addr().unwrap().port();
            let (tx, rx) = std::sync::mpsc::channel();
            let killed = serve_then_reset(a, rx);
            let client = Client::new(&format!("http://127.0.0.1:{port}")).unwrap();
            let first = client.send(Req::get("/version", "t")).await.unwrap();
            assert_eq!(first.status, 200);
            tx.send(()).unwrap();
            killed.join().unwrap();
            // The new process listens at once, and answers what it is asked.
            let b = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
            let (tx2, rx2) = std::sync::mpsc::channel();
            let second_server = serve_then_reset(b, rx2);
            let second = client
                .send(Req::get("/repos/o/r", "t"))
                .await
                .unwrap_or_else(|e| {
                    panic!("round {round}: the first read after a restart failed: {e}")
                });
            assert_eq!(second.status, 200);
            tx2.send(()).unwrap();
            second_server.join().unwrap();
        }
    }
}
