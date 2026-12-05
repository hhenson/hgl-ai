//! The one HTTP and paging layer (docs/design.md §13, CRATE-2; hgl-ai#947).
//!
//! [`Transport`] sends one request; status, headers and a bounded body come back. Above it,
//! once: the RFC 8288 `Link` parser, the check that a next link stays under the API base the
//! read started from, and the page loop with its page cap and total bound. A paged read
//! gives the whole list or an error; no caller sees a page. Neither `Debug` nor an error
//! carries an authorization, a body, or a URL's userinfo or query.

mod transport;

pub use transport::{Boxed, Http, JSON, Method, Reply, Request, TEXT, Transport};

#[cfg(test)]
pub(crate) mod scripted;
#[cfg(test)]
mod tests;

use crate::exec;
use crate::{Error, Result, invalid};

/// Most pages one paged read follows.
pub(crate) const MAX_PAGES: usize = 1000;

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
pub(crate) fn parse_next_links(header: &str) -> Result<Vec<String>> {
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
        let mut is_next = false;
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
                    .any(|token| token.eq_ignore_ascii_case("next"))
                {
                    is_next = true;
                }
            }
        }
        if is_next {
            if target.is_empty() {
                return Err(invalid("empty pagination continuation URL in Link header"));
            }
            targets.push(target.to_string());
        }
    }
    Ok(targets)
}

/// The first `next` target of `reply`'s `Link` header, if any.
pub(crate) fn next_link(reply: &Reply) -> Result<Option<String>> {
    match reply.header("link") {
        Some(link) => Ok(parse_next_links(link)?.into_iter().next()),
        None => Ok(None),
    }
}

/// Check whether a pagination continuation URL stays within `api_base`'s exact origin and path
/// prefix (rejecting foreign origins, userinfo, wrong prefixes, and path traversal).
pub(crate) fn continuation_in_scope(api_base: &str, next: &str) -> bool {
    let base = api_base.trim_end_matches('/');
    let Some(base_origin) = exec::origin_of(base) else {
        return false;
    };
    let Some(next_origin) = exec::origin_of(next) else {
        return false;
    };
    if !base_origin.eq_ignore_ascii_case(next_origin) {
        return false;
    }
    let base_path = &base[base_origin.len()..];
    let next_rest = &next[next_origin.len()..];
    let next_path = next_rest.split(['?', '#']).next().unwrap_or("");
    let lowered = next_path.to_ascii_lowercase();
    if lowered.contains("%2e") || lowered.contains("%2f") || lowered.contains("%5c") {
        return false;
    }
    if next_path.split('/').any(|seg| seg == "..") {
        return false;
    }
    if base_path.is_empty() {
        next_path.starts_with('/')
    } else {
        next_path == base_path
            || next_path
                .strip_prefix(base_path)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

/// The bounds of one paged read.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Paging<'a> {
    /// What is read, for errors.
    pub what: &'a str,
    /// The API base every next link must stay under.
    pub scope: &'a str,
    /// Most pages followed; one more is an error, never a short list.
    pub max_pages: usize,
    /// Largest total of the pages' bodies.
    pub max_total: usize,
}

fn paging_error(what: &str, msg: &str) -> Error {
    Error::Response {
        what: what.into(),
        msg: msg.into(),
    }
}

/// Read every page from `first`, following each reply's `Link` next target. `found` reads a
/// reply's status: `Ok(true)` is a page, `Ok(false)` is absent (the whole read on the first
/// page, an error on a later one). `take` reads each page's body. `Ok(false)` when the first
/// page is absent.
///
/// A page beyond `max_pages`, a total over `max_total`, a malformed `Link` header and a
/// next link outside `scope` are errors.
pub(crate) async fn read_pages(
    transport: &dyn Transport,
    first: Request<'_>,
    paging: Paging<'_>,
    mut found: impl FnMut(&Reply) -> Result<bool>,
    mut take: impl FnMut(&Reply) -> Result<()>,
) -> Result<bool> {
    let what = paging.what;
    let mut next = Some(first.url.to_owned());
    let mut bytes = 0usize;
    let mut pages = 0usize;
    while let Some(url) = next.take() {
        pages += 1;
        if pages > paging.max_pages {
            return Err(paging_error(what, "too many pages"));
        }
        let reply = transport.send(first.at(&url)).await?;
        if !found(&reply)? {
            if pages == 1 {
                return Ok(false);
            }
            return Err(paging_error(what, "a continuation page is missing"));
        }
        bytes = bytes.saturating_add(reply.body.len());
        if bytes > paging.max_total {
            return Err(Error::ResponseTooLarge);
        }
        take(&reply)?;
        next = next_link(&reply).map_err(|_| paging_error(what, "malformed Link header"))?;
        if let Some(n) = &next
            && !continuation_in_scope(paging.scope, n)
        {
            return Err(paging_error(
                what,
                "the next page is outside the configured API base; not followed",
            ));
        }
    }
    Ok(true)
}
