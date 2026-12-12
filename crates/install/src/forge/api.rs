//! The forge's REST API, as far as the install profile and `doctor` use it. Requests go
//! through [`hgl_ai_forge::http::Transport`] (CRATE-2; hgl-ai#951).

use std::fmt;
use std::sync::Arc;

use hgl_ai_forge::http;

/// A reply body may be at most this many bytes; anything larger fails as an error.
const MAX_BODY: usize = 1 << 20;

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

/// What came back: the status and a bounded reply body.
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

/// The forge admin client, backed by [`hgl_ai_forge::http::Transport`]. Errors are short
/// and carry neither a token nor a reply body.
#[derive(Clone)]
pub struct Client {
    base: String,
    transport: Arc<dyn http::Transport>,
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

    /// A client over a caller-provided [`hgl_ai_forge::http::Transport`].
    pub fn with_transport(api: impl Into<String>, transport: Arc<dyn http::Transport>) -> Client {
        Client {
            base: api.into().trim_end_matches('/').to_string(),
            transport,
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn transport(&self) -> &Arc<dyn http::Transport> {
        &self.transport
    }

    fn with_api(api: String) -> Result<Client, String> {
        let transport = http::Http::without_idle_pool()
            .map_err(|_| "cannot build an HTTP client".to_string())?;
        Ok(Client::with_transport(api, Arc::new(transport)))
    }

    pub async fn send(&self, req: Req) -> Result<Reply, String> {
        let url = match &req.target {
            Target::Api(p) => format!("{}{p}", self.base),
            Target::Absolute(u) => u.clone(),
        };
        let method = match req.method {
            "GET" => http::Method::Get,
            "POST" => http::Method::Post,
            "PATCH" => http::Method::Patch,
            "PUT" => http::Method::Put,
            "DELETE" => http::Method::Delete,
            _ => return Err("bad method".to_string()),
        };
        let authorization = req.token.as_deref().map(|t| format!("token {t}"));
        let body = match req.body.as_deref() {
            Some("") | None => None,
            Some(raw) => Some(
                serde_json::from_str::<serde_json::Value>(raw)
                    .map_err(|_| "bad request body".to_string())?,
            ),
        };
        let request = http::Request {
            method,
            url: &url,
            accept: http::JSON,
            authorization: authorization.as_deref(),
            body: body.as_ref(),
            max: MAX_BODY,
        };
        let reply = self
            .transport
            .send(request)
            .await
            .map_err(transport_error)?;
        Ok(Reply {
            status: reply.status,
            body: reply.body,
        })
    }
}

fn transport_error(err: hgl_ai_forge::Error) -> String {
    match err {
        hgl_ai_forge::Error::Response { msg, .. } => msg,
        hgl_ai_forge::Error::ResponseTooLarge => "reply exceeds size limit".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::sync::Arc;

    use hgl_ai_forge::http::scripted::Scripted;
    use hgl_ai_forge::http::{Reply as HttpReply, Request};

    use super::Client;

    pub const BASE: &str = "https://forge.example/api/v1";

    /// A [`Client`] over `hgl_ai_forge::http::scripted::Scripted` and the underlying
    /// scripted transport for inspecting recorded requests.
    pub fn scripted(
        f: impl Fn(&Request<'_>) -> Result<HttpReply, String> + Send + Sync + 'static,
    ) -> (Client, Arc<Scripted>) {
        let transport = Arc::new(Scripted::handler(BASE, f));
        let client = Client::with_transport(BASE, transport.clone());
        (client, transport)
    }

    /// Relative path under [`BASE`], or `None` for an absolute URL outside the forge API.
    pub fn api_path(url: &str) -> Option<&str> {
        url.strip_prefix(BASE)
    }

    /// Raw token from `Authorization: token <t>`.
    pub fn token(authorization: Option<&str>) -> Option<&str> {
        authorization.and_then(|a| a.strip_prefix("token "))
    }

    pub fn reply(status: u16, body: &str) -> Result<HttpReply, String> {
        Ok(HttpReply::new(status, body))
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::{api_path, reply, scripted, token};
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

    #[tokio::test]
    async fn client_routes_api_and_absolute_requests_through_forge_http_transport() {
        let (client, transport) = scripted(|r| match (r.method, api_path(r.url)) {
            (http::Method::Post, Some("/repos/fleet/one/labels")) => {
                assert_eq!(r.accept, http::JSON);
                assert_eq!(token(r.authorization), Some("secret-tok"));
                assert_eq!(r.body, Some(&serde_json::json!({"name": "ready"})));
                reply(201, "{\"id\":1}")
            }
            (http::Method::Get, None) if r.url == "https://dl.example/releases" => {
                assert_eq!(r.authorization, None);
                assert_eq!(r.body, None);
                reply(200, "[]")
            }
            (http::Method::Delete, Some("/repos/fleet/one/branch_protections/main")) => {
                assert_eq!(token(r.authorization), Some("secret-tok"));
                assert_eq!(r.body, None);
                reply(204, "")
            }
            (http::Method::Get, Some("/huge")) => reply(200, &"x".repeat(MAX_BODY + 1)),
            other => panic!("unexpected {other:?}"),
        });

        let created = client
            .send(Req::with(
                "POST",
                "/repos/fleet/one/labels",
                "secret-tok",
                r#"{"name":"ready"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(created.status, 201);

        let deleted = client
            .send(Req::with(
                "DELETE",
                "/repos/fleet/one/branch_protections/main",
                "secret-tok",
                "",
            ))
            .await
            .unwrap();
        assert_eq!(deleted.status, 204);

        let releases = client
            .send(Req::anonymous("https://dl.example/releases"))
            .await
            .unwrap();
        assert_eq!(releases.status, 200);

        let err = client
            .send(Req::get("/huge", "secret-tok"))
            .await
            .unwrap_err();
        assert!(err.contains("size limit"), "{err}");
        assert!(!err.contains("secret-tok"), "{err}");

        let bad_method = client
            .send(Req::with("TRACE", "/x", "secret-tok", "{}"))
            .await
            .unwrap_err();
        assert_eq!(bad_method, "bad method");

        let bad_body = client
            .send(Req::with("POST", "/x", "secret-tok", "not-json"))
            .await
            .unwrap_err();
        assert_eq!(bad_body, "bad request body");
        assert!(!bad_body.contains("not-json"));

        assert_eq!(transport.seen().len(), 4);
    }
}

/// Real sockets (a reset connection, an address bound again): the path-gated integration tier,
/// not the unit tests (hgl-ai#305).
#[cfg(all(test, feature = "integration-tests"))]
mod live {
    use super::*;

    /// A listener another may bind the same address alongside (`SO_REUSEPORT`). The restart
    /// binds its replacement while the old listener is still open, so the address is never
    /// free for another test's ephemeral bind to take (hgl-ai#1819).
    fn shared_listener(addr: std::net::SocketAddr) -> std::net::TcpListener {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        let std::net::SocketAddr::V4(addr) = addr else {
            unreachable!("the live test binds IPv4 loopback only");
        };
        // SAFETY: every call gets a live file descriptor and a correctly sized option or
        // address; the descriptor is owned from creation, so a failed assertion unwinds with
        // it closed.
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
            let fd = OwnedFd::from_raw_fd(fd);
            let on: libc::c_int = 1;
            let len = std::mem::size_of_val(&on) as libc::socklen_t;
            for option in [libc::SO_REUSEADDR, libc::SO_REUSEPORT] {
                let rc = libc::setsockopt(
                    fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    option,
                    (&raw const on).cast(),
                    len,
                );
                assert_eq!(
                    rc,
                    0,
                    "setsockopt {option}: {}",
                    std::io::Error::last_os_error()
                );
            }
            let mut sin: libc::sockaddr_in = std::mem::zeroed();
            sin.sin_family = libc::AF_INET as libc::sa_family_t;
            sin.sin_port = addr.port().to_be();
            sin.sin_addr = libc::in_addr {
                s_addr: u32::from_ne_bytes(addr.ip().octets()),
            };
            #[cfg(target_os = "macos")]
            {
                sin.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            }
            let rc = libc::bind(
                fd.as_raw_fd(),
                (&raw const sin).cast(),
                std::mem::size_of_val(&sin) as libc::socklen_t,
            );
            assert_eq!(rc, 0, "bind {addr}: {}", std::io::Error::last_os_error());
            let rc = libc::listen(fd.as_raw_fd(), 128);
            assert_eq!(rc, 0, "listen: {}", std::io::Error::last_os_error());
            let rc = libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            assert_eq!(rc, 0, "fd flags: {}", std::io::Error::last_os_error());
            std::net::TcpListener::from(fd)
        }
    }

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
            let a = shared_listener((std::net::Ipv4Addr::LOCALHOST, 0).into());
            let addr = a.local_addr().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let killed = serve_then_reset(a, rx);
            let client = Client::new(&format!("http://{addr}")).unwrap();
            let first = client.send(Req::get("/version", "t")).await.unwrap();
            assert_eq!(first.status, 200);
            // The replacement is bound before the old listener is dropped, so the address is
            // never free for another test's ephemeral bind to take (hgl-ai#1819).
            let b = shared_listener(addr);
            tx.send(()).unwrap();
            killed.join().unwrap();
            // The new process listens at once, and answers what it is asked.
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
