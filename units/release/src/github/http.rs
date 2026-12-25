//! One request to GitHub's API, and the next page of a list. From v2's one HTTP layer
//! (`crates/forge/src/forge/http.rs` and `http/transport.rs`): no redirect is followed, an
//! answer is bounded, and no error shows an address, a body or a credential.

use std::{fmt, time::Duration};

use anyhow::{Result, anyhow, bail, ensure};
use async_trait::async_trait;
pub use reqwest::Method;
use serde_json::Value;

pub struct Request<'a> {
    pub method: Method,
    pub url: &'a str,
    /// The whole value of the header.
    pub authorization: &'a str,
    pub body: Option<&'a Value>,
    /// Most bytes of the answer's body.
    pub max: usize,
    pub wait: Duration,
}

/// Neither form shows the body: it can hold a token.
#[derive(Clone, Default)]
pub struct Reply {
    pub status: u16,
    /// Each `Link` field. `None`: one that is no text.
    pub links: Vec<Option<String>>,
    /// Whether GitHub says that no request is left.
    pub spent: bool,
    pub body: String,
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Reply({}, <{} bytes>)", self.status, self.body.len())
    }
}

#[async_trait]
pub trait Transport: Send + Sync {
    async fn send(&self, request: Request<'_>) -> Result<Reply>;
}

pub struct Http {
    client: reqwest::Client,
}

impl Http {
    pub fn new() -> Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .user_agent(concat!("hgl-ai/", env!("CARGO_PKG_VERSION")))
            // The token never follows one.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| anyhow!("cannot build an HTTP client"))?;
        Ok(Self { client })
    }
}

#[async_trait]
impl Transport for Http {
    async fn send(&self, request: Request<'_>) -> Result<Reply> {
        // It must not reach a log of the libraries below either.
        let mut secret = reqwest::header::HeaderValue::from_str(request.authorization)
            .map_err(|_| anyhow!("the credential is no header value"))?;
        secret.set_sensitive(true);
        let mut asked = self
            .client
            .request(request.method, request.url)
            .timeout(request.wait)
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28")
            .header("authorization", secret);
        if let Some(body) = request.body {
            asked = asked
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let failed = |e: reqwest::Error| match e.is_timeout() {
            true => anyhow!("GitHub did not answer in {}s", request.wait.as_secs()),
            false if e.is_connect() => anyhow!("GitHub cannot be reached"),
            false => anyhow!("GitHub's answer broke off"),
        };
        let mut answer = asked.send().await.map_err(failed)?;
        let headers = answer.headers();
        let links = headers.get_all("link").iter();
        let mut reply = Reply {
            status: answer.status().as_u16(),
            links: links.map(|v| v.to_str().ok().map(str::to_owned)).collect(),
            spent: headers
                .get("x-ratelimit-remaining")
                .is_some_and(|v| v == "0"),
            body: String::new(),
        };
        let mut body = Vec::new();
        while let Some(chunk) = answer.chunk().await.map_err(failed)? {
            ensure!(
                body.len() + chunk.len() <= request.max,
                "GitHub's answer has more than {} bytes",
                request.max
            );
            body.extend_from_slice(&chunk);
        }
        reply.body =
            String::from_utf8(body).map_err(|_| anyhow!("GitHub's answer is not UTF-8"))?;
        Ok(reply)
    }
}

/// Split `input` on `delim` only when outside `<...>` and `"..."`.
fn split_outside_angles_and_quotes(input: &str, delim: char) -> Result<Vec<&str>> {
    let (mut parts, mut start) = (Vec::new(), 0);
    let (mut in_angles, mut in_quotes, mut escaped) = (false, false, false);
    for (at, ch) in input.char_indices() {
        if in_quotes {
            match ch {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_quotes = false,
                _ => {}
            }
        } else if in_angles {
            in_angles = ch != '>';
        } else {
            match ch {
                '<' => in_angles = true,
                '"' => in_quotes = true,
                c if c == delim => {
                    parts.push(&input[start..at]);
                    start = at + c.len_utf8();
                }
                _ => {}
            }
        }
    }
    ensure!(
        !in_angles && !in_quotes && !escaped,
        "GitHub gave a malformed Link header"
    );
    parts.push(&input[start..]);
    Ok(parts)
}

/// The targets of an RFC 8288 `Link` field with the relation `next`.
fn next_links(field: &str) -> Result<Vec<&str>> {
    let mut targets = Vec::new();
    for part in split_outside_angles_and_quotes(field, ',')? {
        let Some((target, params)) = part
            .trim()
            .strip_prefix('<')
            .and_then(|part| part.split_once('>'))
        else {
            continue;
        };
        for param in split_outside_angles_and_quotes(params, ';')? {
            let Some((key, value)) = param.split_once('=') else {
                continue;
            };
            let mut relations = value.trim().trim_matches('"').split_whitespace();
            if key.trim().eq_ignore_ascii_case("rel")
                && relations.any(|r| r.eq_ignore_ascii_case("next"))
            {
                targets.push(target.trim());
                break;
            }
        }
    }
    Ok(targets)
}

/// The next page of a list. Its address has to stay on the API: the token goes there.
pub fn next_page(reply: &Reply, api_base: &str) -> Result<Option<String>> {
    let mut next: Option<String> = None;
    for field in &reply.links {
        let Some(field) = field else {
            bail!("GitHub gave a Link header that is no text")
        };
        for target in next_links(field)? {
            let target = same_api(api_base, target)?;
            ensure!(
                next.as_ref().is_none_or(|next| *next == target),
                "GitHub gave two next pages"
            );
            next = Some(target);
        }
    }
    Ok(next)
}

/// `candidate`, if it has the scheme, host, port and path prefix of `api_base` and no
/// credential, as parsed.
fn same_api(api_base: &str, candidate: &str) -> Result<String> {
    let parse = |url: &str| url::Url::parse(url).map_err(|_| anyhow!("a page has no address"));
    let (base, next) = (parse(api_base)?, parse(candidate)?);
    let prefix = base.path().trim_end_matches('/');
    let under = next.path().strip_prefix(prefix);
    ensure!(
        next.username().is_empty()
            && next.password().is_none()
            && next.origin() == base.origin()
            && under.is_some_and(|rest| rest.starts_with('/')),
        "GitHub named a next page outside its API; it is not followed"
    );
    Ok(next.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://api.example/v3";

    fn next(links: &[&str]) -> Result<Option<String>> {
        let reply = Reply {
            links: links.iter().map(|l| Some((*l).to_owned())).collect(),
            ..Reply::default()
        };
        next_page(&reply, BASE)
    }

    #[test]
    fn the_next_page_is_the_one_that_the_header_names() {
        let two = Some(format!("{BASE}/items?page=2,x;y"));
        for rel in [
            "rel=\"next\"",
            "rel=next",
            "title=\"a, b; c\"; Rel=\"last NEXT\"",
        ] {
            let link = format!("<{BASE}/items>; rel=\"prev\", <{BASE}/items?page=2,x;y>; {rel}");
            assert_eq!(next(&[&link]).unwrap(), two, "{link}");
            assert_eq!(next(&[&link, &link]).unwrap(), two);
        }
        let last = format!("<{BASE}/items>; rel=\"prev\"");
        assert_eq!(next(&[&last]).unwrap(), None);
        assert_eq!(next(&[]).unwrap(), None);
    }

    #[test]
    fn a_next_page_elsewhere_is_refused_and_not_shown() {
        for url in [
            "https://elsewhere.example/v3/items?page=2&t=hidden",
            "http://api.example/v3/items?t=hidden",
            "https://api.example:8443/v3/items?t=hidden",
            "https://hidden@api.example/v3/items",
            "https://api.example/other/items?t=hidden",
            "https://api.example/v3/../other?t=hidden",
            "https://api.example/v3x/items?t=hidden",
            "/v3/items?t=hidden",
        ] {
            let error = next(&[&format!("<{url}>; rel=\"next\"")]).unwrap_err();
            assert!(!format!("{error:?}").contains("hidden"), "{url}");
        }
        let (a, b) = (
            format!("<{BASE}/a>; rel=\"next\""),
            format!("<{BASE}/b>; rel=\"next\""),
        );
        assert!(next(&[&a, &b]).is_err());
        assert!(next(&["<https://api.example/v3/items; rel=\"next\""]).is_err());
        let reply = Reply {
            links: vec![None],
            ..Reply::default()
        };
        assert!(next_page(&reply, BASE).is_err());
    }
}
