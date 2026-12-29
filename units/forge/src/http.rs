//! The one HTTP and paging layer (docs/design.md §13, CRATE-2; hgl-ai#947).
//!
//! [`Transport`] sends one request; status, headers and a bounded body come back. Above it,
//! once: the RFC 8288 `Link` parser, the check that a next link stays under the API base the
//! read started from, and the page loop with its page cap and total bound. A paged read
//! gives the whole list or an error; no caller sees a page. Neither `Debug` nor an error
//! carries an authorization, a body, or a URL's userinfo or query.

mod transport;

pub use transport::split_included;
pub use transport::{Boxed, Http, JSON, Method, Reply, Request, TEXT, TIMEOUT_S, Transport};

#[cfg(test)]
pub mod scripted;
#[cfg(test)]
mod tests;

pub fn origin_of(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(&url[..url.len() - rest.len() + end])
}
use crate::{Error, Result, invalid};

/// Most pages one paged read follows.
pub const MAX_PAGES: usize = 1000;

/// Split `input` on `delim` only when outside `<...>` angle brackets and `"..."` quoted strings.
fn split_outside_angles_and_quotes(input: &str, delim: char) -> Result<Vec<&str>> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_angles = false;
    let mut in_quotes = false;
    let mut escaped = false;

    for (idx, ch) in input.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if in_angles {
            if ch == '>' {
                in_angles = false;
            }
        } else {
            match ch {
                '<' => in_angles = true,
                '"' => in_quotes = true,
                c if c == delim => {
                    parts.push(&input[start..idx]);
                    start = idx + c.len_utf8();
                }
                _ => {}
            }
        }
    }

    if in_angles || in_quotes || escaped {
        return Err(invalid("malformed Link header"));
    }
    parts.push(&input[start..]);
    Ok(parts)
}

/// Unquote an RFC 8288 parameter value (`"..."` with `\"`/`\\` escapes, or bare token).
fn unquote_link_param(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        if escaped {
            return Err(invalid("malformed Link header parameter"));
        }
        Ok(out)
    } else if trimmed.starts_with('"') || trimmed.ends_with('"') {
        Err(invalid("malformed Link header parameter"))
    } else {
        Ok(trimmed.to_string())
    }
}

/// Extract all targets with a quoted or unquoted `next` relation from a single RFC 8288 `Link` header field.
///
/// Parses `,` link boundaries and `;` parameter boundaries strictly outside `<...>` targets
/// and `"..."` quoted parameter values, so cursors containing commas or quoted parameters
/// containing commas/semicolons are preserved intact.
pub fn parse_next_links(header: &str) -> Result<Vec<String>> {
    parse_relation_links(header, "next")
}

fn parse_relation_links(header: &str, relation: &str) -> Result<Vec<String>> {
    let mut targets = Vec::new();
    for raw_part in split_outside_angles_and_quotes(header, ',')? {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let Some(after_open) = part.strip_prefix('<') else {
            continue;
        };
        let Some(gt_idx) = after_open.find('>') else {
            return Err(invalid("malformed Link header"));
        };
        let target = after_open[..gt_idx].trim();
        let params_str = after_open[gt_idx + 1..].trim();
        let mut matches_relation = false;
        for raw_param in split_outside_angles_and_quotes(params_str, ';')? {
            let param = raw_param.trim();
            if param.is_empty() {
                continue;
            }
            let Some((k, v)) = param.split_once('=') else {
                continue;
            };
            if k.trim().eq_ignore_ascii_case("rel") {
                let unquoted = unquote_link_param(v)?;
                if unquoted
                    .split_whitespace()
                    .any(|token| token.eq_ignore_ascii_case(relation))
                {
                    matches_relation = true;
                }
            }
        }
        if matches_relation {
            if target.is_empty() {
                return Err(invalid("empty pagination continuation URL in Link header"));
            }
            targets.push(target.to_string());
        }
    }
    Ok(targets)
}

/// The first `next` target of `reply`'s first `Link` field, if any (the Forgejo provider's
/// reading, kept under its API base by [`continuation_in_scope`]).
pub fn next_link(reply: &Reply) -> Result<Option<String>> {
    match reply.header("link") {
        Some(link) => Ok(parse_next_links(link)?.into_iter().next()),
        None => Ok(None),
    }
}

/// The first `next` target among every `Link` field of `reply`, in wire order (the `gh`
/// runner's reading). A field that is not text is malformed.
fn first_next_link(reply: &Reply) -> Result<Option<String>> {
    for field in reply.header_values("link") {
        let field = field.ok_or_else(|| invalid("malformed Link header"))?;
        if let Some(next) = parse_next_links(field)?.into_iter().next() {
            return Ok(Some(next));
        }
    }
    Ok(None)
}

/// The one `next` target of every `Link` field of `reply` (release-back's reading): each
/// target is checked by [`check_same_api_base`] against `api_base`, a field that is not text
/// is an error, and two different targets are an error.
pub fn next_link_checked(reply: &Reply, api_base: &str) -> Result<Option<String>> {
    pagination_link_checked(reply, api_base, "next")
}

pub fn has_pagination_links(reply: &Reply) -> bool {
    reply.header_values("link").next().is_some()
}

pub fn pagination_link_checked(
    reply: &Reply,
    api_base: &str,
    relation: &str,
) -> Result<Option<String>> {
    let mut target: Option<String> = None;
    for field in reply.header_values("link") {
        let field = field.ok_or_else(|| invalid("forge returned non-UTF-8 Link header"))?;
        for candidate in parse_relation_links(field, relation)? {
            let checked = check_same_api_base(api_base, &candidate)?;
            if let Some(existing) = &target {
                if existing != &checked {
                    return Err(invalid(
                        "forge returned conflicting pagination continuation Link headers",
                    ));
                }
            } else {
                target = Some(checked);
            }
        }
    }
    Ok(target)
}

/// Check whether a pagination continuation URL stays within `api_base`'s exact origin and path
/// prefix (rejecting foreign origins, userinfo, wrong prefixes, and path traversal).
pub fn continuation_in_scope(api_base: &str, next: &str) -> bool {
    let base = api_base.trim_end_matches('/');
    let Some(base_origin) = origin_of(base) else {
        return false;
    };
    let Some(next_origin) = origin_of(next) else {
        return false;
    };
    if !base_origin.eq_ignore_ascii_case(next_origin) {
        return false;
    }

    let next_rest = &next[next_origin.len()..];
    let next_path = next_rest.split(['?', '#']).next().unwrap_or("");
    let lowered = next_path.to_ascii_lowercase();
    if lowered.contains("%2e") || lowered.contains("%2f") || lowered.contains("%5c") {
        return false;
    }
    if next_path.split('/').any(|seg| seg == "..") {
        return false;
    }
    check_same_api_base(api_base, next).is_ok()
}

/// Validate that a URL (a request's or a pagination continuation's) stays on the exact same
/// scheme, host, port and API path prefix as `api_base`, with no embedded credentials; the
/// URL as parsed (release-back's check).
pub fn check_same_api_base(api_base: &str, candidate: &str) -> Result<String> {
    let base = reqwest::Url::parse(api_base)
        .map_err(|_| invalid("configured forge api_base is not a valid URL"))?;
    let next = reqwest::Url::parse(candidate)
        .map_err(|_| invalid("forge returned an invalid pagination continuation URL"))?;
    if !next.username().is_empty() || next.password().is_some() {
        return Err(invalid(
            "refused pagination continuation URL with embedded credentials",
        ));
    }
    if next.scheme() != base.scheme()
        || next.host_str() != base.host_str()
        || next.port_or_known_default() != base.port_or_known_default()
    {
        return Err(invalid("refused foreign pagination continuation URL"));
    }
    let base_prefix = base.path().trim_end_matches('/');
    let next_path = next.path();
    let prefix_ok = base_prefix.is_empty()
        || next_path == base_prefix
        || next_path
            .strip_prefix(base_prefix)
            .is_some_and(|rest| rest.starts_with('/'));
    if !prefix_ok {
        return Err(invalid(
            "refused pagination continuation URL outside configured API prefix",
        ));
    }
    Ok(next.to_string())
}

/// How a paged read finds its next page in a reply's `Link` header.
#[derive(Clone, Copy)]
pub enum Links<'a> {
    /// [`next_link`], kept under this API base by [`continuation_in_scope`]; read after the
    /// page is taken, its errors named for the read (the Forgejo provider).
    Scoped(&'a str),
    /// [`next_link_checked`] against this API base; read before the page is taken, its own
    /// errors returned (release-back).
    Checked(&'a str),
    /// [`first_next_link`], read after the page is taken, its parse errors returned; the
    /// guard refuses a target with the caller's own error (the `gh` runner's reads).
    Guarded(&'a (dyn Fn(&str) -> Result<()> + Send + Sync)),
}

impl std::fmt::Debug for Links<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Scoped(base) => f.debug_tuple("Scoped").field(base).finish(),
            Self::Checked(base) => f.debug_tuple("Checked").field(base).finish(),
            Self::Guarded(_) => f.write_str("Guarded(..)"),
        }
    }
}

/// The bounds of one paged read.
pub struct Paging<'a> {
    /// What is read, for errors.
    pub what: &'a str,
    pub links: Links<'a>,
    /// Most pages followed; one more is an error, never a short list.
    pub max_pages: usize,
    /// Largest total of the pages' bodies.
    pub max_total: usize,
    /// The error for a page beyond `max_pages`; `None` names the read: "too many pages".
    pub over_cap: Option<&'a (dyn Fn() -> Error + Send + Sync)>,
}

/// What a paged read does after a page is taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Flow {
    /// Follow the next link; without one the read is complete.
    Follow,
    /// Follow the next link; without one, read this URL next.
    FollowOr(String),
}

fn paging_error(what: &str, msg: &str) -> Error {
    Error::Response {
        what: what.into(),
        msg: msg.into(),
    }
}

/// The one page loop's state (CRATE-2): the page cap, the bound on the pages' total, the
/// next link read and checked, and what comes next. A paged read drives it:
///
/// ```text
/// let mut pages = Pages::new(first, paging);
/// while let Some(url) = pages.next_url()? {
///     let reply = /* ask for url */;
///     if /* reply is absent */ { pages.absent()?; return Ok(None); }
///     pages.receive(&reply)?;
///     let flow = /* take the page */;
///     pages.advance(&reply, flow)?;
/// }
/// ```
///
/// A page beyond `max_pages`, a later page absent, a total over `max_total`, a malformed
/// `Link` header and a next link outside the API base are errors: a paged read is the whole
/// list or an error.
pub struct Pages<'a> {
    paging: Paging<'a>,
    next: Option<String>,
    link: Option<String>,
    pages: usize,
    bytes: usize,
}

impl<'a> Pages<'a> {
    pub fn new(first: String, paging: Paging<'a>) -> Self {
        Self {
            paging,
            next: Some(first),
            link: None,
            pages: 0,
            bytes: 0,
        }
    }

    /// The next URL to ask for, or `None` when the read is complete.
    pub fn next_url(&mut self) -> Result<Option<String>> {
        let Some(url) = self.next.take() else {
            return Ok(None);
        };
        self.pages += 1;
        if self.pages > self.paging.max_pages {
            return Err(match self.paging.over_cap {
                Some(over_cap) => over_cap(),
                None => paging_error(self.paging.what, "too many pages"),
            });
        }
        Ok(Some(url))
    }

    /// The number of the page last asked for, from 1.
    pub fn number(&self) -> usize {
        self.pages
    }

    /// The page last asked for is absent: `Ok` on the first page (the whole read is
    /// absent), an error on a later one.
    pub fn absent(&self) -> Result<()> {
        if self.pages <= 1 {
            return Ok(());
        }
        Err(paging_error(
            self.paging.what,
            "a continuation page is missing",
        ))
    }

    /// Count a page's body against the total, and, for [`Links::Checked`], read its next
    /// link before the page is taken.
    pub fn receive(&mut self, reply: &Reply) -> Result<()> {
        self.bytes = self.bytes.saturating_add(reply.body.len());
        if self.bytes > self.paging.max_total {
            return Err(Error::ResponseTooLarge);
        }
        self.link = match self.paging.links {
            Links::Checked(api_base) => next_link_checked(reply, api_base)?,
            Links::Scoped(_) | Links::Guarded(_) => None,
        };
        Ok(())
    }

    /// After the page is taken: for [`Links::Scoped`], read and check its next link; then
    /// set the next URL by `flow`.
    pub fn advance(&mut self, reply: &Reply, flow: Flow) -> Result<()> {
        let what = self.paging.what;
        let link = match self.paging.links {
            Links::Checked(_) => self.link.take(),
            Links::Scoped(scope) => {
                let link =
                    next_link(reply).map_err(|_| paging_error(what, "malformed Link header"))?;
                if let Some(n) = &link
                    && !continuation_in_scope(scope, n)
                {
                    return Err(paging_error(
                        what,
                        "the next page is outside the configured API base; not followed",
                    ));
                }
                link
            }
            Links::Guarded(guard) => {
                let link = first_next_link(reply)?;
                if let Some(n) = &link {
                    guard(n)?;
                }
                link
            }
        };
        self.next = match flow {
            Flow::Follow => link,
            Flow::FollowOr(otherwise) => Some(link.unwrap_or(otherwise)),
        };
        Ok(())
    }
}

/// Whether this answer to a write proves that nothing was written. A gateway or an internal
/// failure can follow a write that was done.
pub(crate) fn unwritten(status: u16) -> bool {
    matches!(
        status,
        400..=407
            | 409..=415
            | 417
            | 421..=426
            | 428
            | 429
            | 431
            | 451
            | 501
            | 505
    )
}
