//! Conditional GETs (hgl-ai#753). GitHub answers a request that carries the `ETag` of a
//! response it already gave, and has not changed since, with `304 Not Modified`; that answer
//! does not count against the REST allowance. The cache here holds the last good answer of
//! each plain GET, in memory, per runner and credential; a `304` returns it, anything else
//! is read as before. Every answer is the server's current one, so a decision made on it is
//! as fresh as on an unconditional read.

use std::collections::HashMap;
use std::sync::Mutex;

use super::{Output, split_included};

/// Most answers kept, and the most bytes of one answer or of all of them.
const MAX_ENTRIES: usize = 1024;
const MAX_ENTRY: usize = 1 << 20;
const MAX_TOTAL: usize = 24 << 20;

/// The shared cache of one runner. Its contents are never printed.
#[derive(Default)]
pub struct Etags(Mutex<Store>);

impl std::fmt::Debug for Etags {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Etags(..)")
    }
}

#[derive(Default)]
struct Store {
    seq: u64,
    bytes: usize,
    by_path: HashMap<String, Entry>,
}

struct Entry {
    seq: u64,
    etag: String,
    /// The whole `--include` answer: status line, headers and body.
    text: String,
}

/// A plain GET of `gh api`: no method but GET, no fields, no header of the caller's, not
/// GraphQL. `include` is whether the caller asked for the headers in the output.
#[derive(Debug, PartialEq, Eq)]
pub struct PlainGet<'a> {
    pub host: &'a str,
    pub path: &'a str,
    /// The caller's `Accept` header: a diff and the JSON of one path are different answers.
    pub accept: Option<&'a str>,
    pub include: bool,
    /// Whose answer: a fingerprint of the credential the run uses. An answer is read back
    /// only under the credential that got it.
    pub scope: u64,
}

impl PlainGet<'_> {
    fn key(&self) -> String {
        match self.accept {
            Some(a) => format!("{:x}\n{}\n{}\n{a}", self.scope, self.host, self.path),
            None => format!("{:x}\n{}\n{}", self.scope, self.host, self.path),
        }
    }
}

/// Whose answers a run's are, or `None` when none may be kept: a fingerprint of the token
/// (never printed or kept elsewhere) for a run that has its own token. A run with no token of
/// its own can be a different login each time. Every conditional run is sent to github.com
/// ([`request_args`]), so the origin is the same for every answer kept.
pub fn scope_of(token: Option<&str>) -> Option<u64> {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    token?.hash(&mut h);
    Some(h.finish())
}

/// The shapes `exec::get`, `get_pages` and `read_bounded` make; anything else is `None`.
pub fn plain_get(args: &[String]) -> Option<PlainGet<'_>> {
    let mut it = args.iter().map(String::as_str);
    if it.next()? != "api" {
        return None;
    }
    let mut include = false;
    let mut path = None;
    let mut accept = None;
    let mut explicit_host: Option<&str> = None;
    while let Some(a) = it.next() {
        match a {
            "--include" => include = true,
            "--method" if it.next()? != "GET" => return None,
            "--method" => {}
            "--hostname" => {
                let h = it.next()?;
                if h.is_empty() || h.contains(['\n', '\r']) || explicit_host.replace(h).is_some() {
                    return None;
                }
            }
            "-H" | "--header" if accept.is_none() => {
                let h = it.next()?;
                let value = h
                    .get(..7)
                    .filter(|p| p.eq_ignore_ascii_case("accept:"))
                    .map(|_| h[7..].trim())?;
                if value.is_empty() || value.contains(['\n', '\r']) {
                    return None;
                }
                accept = Some(value);
            }
            "--" => {
                path = Some(it.next()?);
                if it.next().is_some() {
                    return None;
                }
            }
            s if s.starts_with('-') => return None,
            s if path.is_none() => path = Some(s),
            _ => return None,
        }
    }
    let path = path.filter(|p| {
        !p.is_empty() && *p != "graphql" && !p.ends_with("/graphql") && !p.contains(['\n', '\r'])
    })?;
    let host = match super::cli_hostname(path) {
        Some(url_host) => {
            if explicit_host.is_some_and(|eh| !eh.eq_ignore_ascii_case(url_host)) {
                return None;
            }
            url_host
        }
        None => {
            if explicit_host.is_some_and(|eh| !eh.eq_ignore_ascii_case("github.com")) {
                return None;
            }
            "github.com"
        }
    };
    Some(PlainGet {
        host,
        path,
        accept,
        include,
        scope: 0,
    })
}

/// `args` with the headers requested and, when `etag` is known, its `If-None-Match`, pinned to
/// the request's resolved host (`github.com` for relative/default paths, or the enterprise URL's
/// host) whatever `GH_HOST` or `hosts.yml` would pick.
pub fn request_args(args: &[String], etag: Option<&str>) -> Vec<String> {
    let mut out = vec!["api".to_string()];
    if !super::has_hostname_flag(args) {
        let host = super::target_host(args);
        out.extend(["--hostname".into(), host.to_owned()]);
    }
    if let Some(etag) = etag {
        out.extend(["-H".into(), format!("If-None-Match: {etag}")]);
    }
    if !args.iter().any(|a| a == "--include") {
        out.push("--include".into());
    }
    out.extend(args[1..].iter().cloned());
    out
}

/// What a conditional run came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Settled {
    /// GitHub says the cached answer is current.
    NotModified(Output),
    /// A fresh answer.
    Fresh(Output),
    /// Any other answer, shaped as the caller would have had it unconditionally.
    Other(Output),
}

/// What was held for a request when it was made. A `304` is an answer about this validator,
/// whatever a concurrent read stores meanwhile.
#[derive(Debug, Clone)]
pub struct Held {
    etag: String,
    text: String,
}

impl Held {
    pub fn etag(&self) -> &str {
        &self.etag
    }
}

impl Etags {
    /// A snapshot of the answer held for `get`.
    pub fn held(&self, get: &PlainGet<'_>) -> Option<Held> {
        let s = self.0.lock().ok()?;
        s.by_path.get(&get.key()).map(|e| Held {
            etag: e.etag.clone(),
            text: e.text.clone(),
        })
    }

    /// Read the answer of a run made with [`request_args`] (`ran`) for `get`, sent with the
    /// validator of `held`, and keep it when it is a new `200` with an `ETag`.
    pub fn settle(&self, get: &PlainGet<'_>, held: Option<&Held>, ran: Output) -> Settled {
        let key = get.key();
        let (headers, body) = split_included(&ran.stdout);
        let status = headers.and_then(status_of);
        let shape = |text: &str, ok: bool, stderr: String| {
            let (_, body) = split_included(text);
            Output {
                ok,
                stdout: if get.include {
                    text.into()
                } else {
                    body.into()
                },
                stderr,
            }
        };
        match status {
            Some(304) => {
                // A `304` answers a validator this request sent, so something was held.
                let Some(held) = held else {
                    return Settled::Other(shape(&ran.stdout, false, ran.stderr));
                };
                if let Ok(mut s) = self.0.lock() {
                    s.touch(&key);
                }
                Settled::NotModified(shape(&held.text, true, String::new()))
            }
            Some(200) if ran.ok => {
                if let Some(etag) = headers.and_then(etag_of)
                    && ran.stdout.len() <= MAX_ENTRY
                    && let Ok(mut s) = self.0.lock()
                {
                    s.put(&key, etag, ran.stdout.clone());
                }
                Settled::Fresh(shape(&ran.stdout, true, ran.stderr))
            }
            _ => {
                let _ = body;
                Settled::Other(shape(&ran.stdout, ran.ok, ran.stderr))
            }
        }
    }
}

impl Store {
    fn touch(&mut self, path: &str) {
        self.seq += 1;
        let seq = self.seq;
        if let Some(e) = self.by_path.get_mut(path) {
            e.seq = seq;
        }
    }

    fn put(&mut self, path: &str, etag: String, text: String) {
        self.seq += 1;
        if let Some(old) = self.by_path.remove(path) {
            self.bytes -= old.text.len();
        }
        self.bytes += text.len();
        self.by_path.insert(
            path.to_string(),
            Entry {
                seq: self.seq,
                etag,
                text,
            },
        );
        // Least recently used first out.
        while self.by_path.len() > MAX_ENTRIES || self.bytes > MAX_TOTAL {
            let Some(oldest) = self
                .by_path
                .iter()
                .min_by_key(|(_, e)| e.seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(e) = self.by_path.remove(&oldest) {
                self.bytes -= e.text.len();
            }
        }
    }
}

/// The status code of a response's first line (`HTTP/2.0 304 Not Modified`).
pub(super) fn status_of(headers: &str) -> Option<u16> {
    let line = headers.lines().next()?;
    let rest = line.strip_prefix("HTTP/")?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// The `ETag` header value, as sent.
fn etag_of(headers: &str) -> Option<String> {
    headers
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("etag"))
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| {
            !v.is_empty() && v.len() <= 200 && v.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn held(path: &str) -> PlainGet<'_> {
        PlainGet {
            host: "github.com",
            path,
            accept: None,
            include: false,
            scope: 0,
        }
    }

    /// One request after another: what was held when it was made is what it is judged by.
    fn step(cache: &Etags, get: &PlainGet<'_>, ran: Output) -> Settled {
        let held = cache.held(get);
        cache.settle(get, held.as_ref(), ran)
    }

    fn etag(cache: &Etags, get: &PlainGet<'_>) -> Option<String> {
        cache.held(get).map(|h| h.etag().to_string())
    }

    fn out(ok: bool, stdout: &str) -> Output {
        Output {
            ok,
            stdout: stdout.into(),
            stderr: if ok {
                String::new()
            } else {
                "gh: HTTP 304".into()
            },
        }
    }

    #[test]
    fn only_plain_gets_are_conditional() {
        let g = |a: &[&str]| plain_get(&args(a)).map(|p| (p.path.to_string(), p.include));
        assert_eq!(
            g(&["api", "repos/o/r/pulls/1"]),
            Some(("repos/o/r/pulls/1".into(), false))
        );
        assert_eq!(
            g(&["api", "--include", "repos/o/r/pulls/1"]),
            Some(("repos/o/r/pulls/1".into(), true))
        );
        assert_eq!(
            g(&[
                "api",
                "--method",
                "GET",
                "--hostname",
                "github.com",
                "--include",
                "--",
                "repos/o/r/x"
            ]),
            Some(("repos/o/r/x".into(), true))
        );
        assert_eq!(g(&["api", "-X", "PUT", "repos/o/r/x"]), None);
        assert_eq!(g(&["api", "--method", "POST", "--", "repos/o/r/x"]), None);
        assert_eq!(g(&["api", "repos/o/r/x", "-f", "a=b"]), None);
        assert_eq!(
            g(&[
                "api",
                "repos/o/r/x",
                "-H",
                "Accept: application/vnd.github.diff"
            ]),
            Some(("repos/o/r/x".into(), false))
        );
        assert_eq!(g(&["api", "repos/o/r/x", "-H", "Authorization: x"]), None);
        assert_eq!(g(&["api", "graphql", "--include", "-f", "query=q"]), None);
        assert_eq!(
            g(&["api", "--hostname", "other.example", "--", "repos/o/r/x"]),
            None
        );
        assert_eq!(g(&["run", "view", "1"]), None);
    }

    #[test]
    fn request_adds_headers_and_validator() {
        assert_eq!(
            request_args(&args(&["api", "repos/o/r/x"]), Some("W/\"a\"")),
            args(&[
                "api",
                "--hostname",
                "github.com",
                "-H",
                "If-None-Match: W/\"a\"",
                "--include",
                "repos/o/r/x"
            ])
        );
        assert_eq!(
            request_args(&args(&["api", "--include", "repos/o/r/x"]), None),
            args(&[
                "api",
                "--hostname",
                "github.com",
                "--include",
                "repos/o/r/x"
            ])
        );
    }

    const FRESH: &str =
        "HTTP/2.0 200 OK\nEtag: W/\"v1\"\nLink: <https://api.github.com/p2>; rel=\"next\"\n\n[1]";

    #[test]
    fn a_not_modified_returns_the_held_answer_in_the_shape_asked() {
        let cache = Etags::default();
        let plain = PlainGet {
            host: "github.com",
            path: "p",
            accept: None,
            include: false,
            scope: 0,
        };
        let with = PlainGet {
            host: "github.com",
            path: "p",
            accept: None,
            include: true,
            scope: 0,
        };
        assert_eq!(
            step(&cache, &plain, out(true, FRESH)),
            Settled::Fresh(out(true, "[1]"))
        );
        assert_eq!(etag(&cache, &held("p")).as_deref(), Some("W/\"v1\""));
        let not_modified = out(false, "HTTP/2.0 304 Not Modified\nEtag: W/\"v1\"\n\n");
        assert_eq!(
            step(&cache, &plain, not_modified.clone()),
            Settled::NotModified(out(true, "[1]"))
        );
        // The same answer keeps its `Link` header for a caller that follows pages.
        assert_eq!(
            step(&cache, &with, not_modified),
            Settled::NotModified(out(true, FRESH))
        );
    }

    #[test]
    fn a_truncated_success_keeps_the_last_complete_body_and_validator() {
        let cache = Etags::default();
        let get = PlainGet {
            include: true,
            ..held("p")
        };
        step(&cache, &get, out(true, FRESH));
        let partial = Output {
            ok: false,
            stdout: "HTTP/1.1 200 OK\r\nEtag: W/\"v2\"\r\nContent-Length: 5\r\n\r\n[1,".into(),
            stderr: "gh: unexpected EOF".into(),
        };
        assert_eq!(step(&cache, &get, partial.clone()), Settled::Other(partial));
        assert_eq!(etag(&cache, &get).as_deref(), Some("W/\"v1\""));
        assert_eq!(
            step(
                &cache,
                &get,
                out(false, "HTTP/1.1 304 Not Modified\r\n\r\n")
            ),
            Settled::NotModified(out(true, FRESH))
        );
    }

    #[test]
    fn a_changed_answer_replaces_the_held_one() {
        let cache = Etags::default();
        let get = PlainGet {
            host: "github.com",
            path: "p",
            accept: None,
            include: false,
            scope: 0,
        };
        step(&cache, &get, out(true, FRESH));
        let next = "HTTP/2.0 200 OK\nEtag: W/\"v2\"\n\n[1,2]";
        assert_eq!(
            step(&cache, &get, out(true, next)),
            Settled::Fresh(out(true, "[1,2]"))
        );
        assert_eq!(etag(&cache, &held("p")).as_deref(), Some("W/\"v2\""));
    }

    #[test]
    fn failures_read_as_they_did_without_headers() {
        let cache = Etags::default();
        let get = PlainGet {
            host: "github.com",
            path: "p",
            accept: None,
            include: false,
            scope: 0,
        };
        let failed = Output {
            ok: false,
            stdout: "HTTP/2.0 403 Forbidden\nX-Ratelimit-Remaining: 0\n\n{\"message\":\"API rate limit exceeded\"}".into(),
            stderr: "gh: API rate limit exceeded (HTTP 403)".into(),
        };
        match step(&cache, &get, failed) {
            Settled::Other(o) => {
                assert!(!o.ok);
                assert_eq!(o.stdout, "{\"message\":\"API rate limit exceeded\"}");
                assert!(o.stderr.contains("rate limit"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(etag(&cache, &held("p")), None);
        // A `304` with nothing held is a failed read, never an empty answer.
        match step(&cache, &get, out(false, "HTTP/2.0 304 Not Modified\n\n")) {
            Settled::Other(o) => assert!(!o.ok),
            other => panic!("{other:?}"),
        }
    }

    /// A `gh` that serves versioned resources with ETags as GitHub does: a request that names
    /// the current version gets a `304` (exit 1, as `gh api` ends), any other the body.
    /// `costly` lists the requests that would cost quota.
    #[cfg(feature = "integration-tests")]
    fn served(dir: &std::path::Path) -> crate::exec::GhCli {
        use std::os::unix::fs::PermissionsExt as _;
        let d = dir.display();
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> "{d}/argv"
inm=""; path=""; inc=0
while [ $# -gt 0 ]; do
  case "$1" in
    -H) inm="${{2#If-None-Match: }}"; shift ;;
    --include) inc=1 ;;
    api|--method|GET|--hostname|github.com|--) ;;
    *) path="$1" ;;
  esac
  shift
done
key=$(printf %s "$path" | tr '/?=&:' '_____')
ver=$(cat "{d}/ver.$key" 2>/dev/null || echo 1)
echo "$path" >> "{d}/seen"
case "$path" in
  */gateway)
    [ "$inc" = 1 ] && printf 'HTTP/2.0 502 Bad Gateway\r\nX-Test: hidden\r\n\r\n'
    printf 'gh: Gateway / upstream returned (HTTP 404)\nupstream unavailable (HTTP 502)\n' >&2
    exit 1 ;;
  */secret) printf 'HTTP/2.0 403 Forbidden\n\n{{"message":"API rate limit exceeded"}}'; echo 'gh: API rate limit exceeded (HTTP 403)' >&2; exit 1 ;;
  */binary403) printf 'HTTP/2.0 403 Forbidden\n\n\377\376'; echo 'gh: API rate limit exceeded (HTTP 403)' >&2; exit 1 ;;
  */binary404) printf 'HTTP/2.0 404 Not Found\n\n\377\376'; echo 'gh: Not Found (HTTP 404)' >&2; exit 1 ;;
  */pages) printf 'HTTP/2.0 204 No Content\n\n'; exit 0 ;;
  */artifacts) printf 'HTTP/2.0 200 OK\n\n'; head -c 20000 /dev/zero | tr '\0' x; exit 0 ;;
esac
if [ "$inm" = "W/\"$ver\"" ]; then
  if [ -f "{d}/link.$key" ]; then
    printf 'HTTP/2.0 304 Not Modified\nLink: <https://api.github.com/x?page=2>; rel="next"\n\n'; echo 'gh: HTTP 304' >&2; exit 1
  fi
  printf 'HTTP/2.0 304 Not Modified\nEtag: W/"%s"\n\n' "$ver"; echo 'gh: HTTP 304' >&2; exit 1
fi
echo "$path" >> "{d}/costly"
[ "$inc" = 1 ] && printf 'HTTP/2.0 200 OK\nEtag: W/"%s"\n\n' "$ver"
printf '{{"v":%s}}' "$ver"
"#
        );
        let draft = dir.join("draft");
        let program = dir.join("gh");
        std::fs::write(&draft, script).unwrap();
        // Avoid a parallel fork inheriting an open writer to the executable.
        assert!(
            std::process::Command::new("cp")
                .args([&draft, &program])
                .status()
                .unwrap()
                .success()
        );
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::exec::GhCli {
            program: program.display().to_string(),
            token: Some("bot-example".into()),
            ..Default::default()
        }
    }

    #[cfg(feature = "integration-tests")]
    fn count(dir: &std::path::Path, file: &str) -> usize {
        std::fs::read_to_string(dir.join(file)).map_or(0, |t| t.lines().count())
    }

    /// hgl-ai#753: a polled read of an unchanged resource costs quota once, not per round;
    /// a changed resource is read in full; a refusal is read as it always was.
    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn rounds_over_unchanged_resources_cost_no_quota() {
        use crate::exec::{self, Gh as _};
        let dir = tempfile::tempdir().unwrap();
        let gh = served(dir.path());
        let paths: Vec<String> = (1..=5).map(|n| format!("repos/o/r/pulls/{n}")).collect();
        let round = async |gh: &crate::exec::GhCli| {
            let mut seen = Vec::new();
            for p in &paths {
                seen.push(exec::get(gh, p).await.unwrap()["v"].as_u64().unwrap());
            }
            seen
        };
        assert_eq!(round(&gh).await, [1; 5]);
        assert_eq!(
            (count(dir.path(), "seen"), count(dir.path(), "costly")),
            (5, 5)
        );
        for _ in 0..3 {
            assert_eq!(round(&gh).await, [1; 5]);
        }
        // Twenty reads in all; five cost quota.
        assert_eq!(
            (count(dir.path(), "seen"), count(dir.path(), "costly")),
            (20, 5)
        );

        // One resource changes: the next read of it is the new answer, the rest stay free.
        std::fs::write(dir.path().join("ver.repos_o_r_pulls_3"), "2").unwrap();
        assert_eq!(round(&gh).await, [1, 1, 2, 1, 1]);
        assert_eq!(
            (count(dir.path(), "seen"), count(dir.path(), "costly")),
            (25, 6)
        );

        // Reads that follow pages are never revalidated (two requests each); a body-only bounded read shares the cache.
        let list = exec::get_list(&gh, "repos/o/r/issues/9/comments")
            .await
            .unwrap();
        assert_eq!(list.len(), 1);
        let again = exec::get_list(&gh, "repos/o/r/issues/9/comments")
            .await
            .unwrap();
        assert_eq!(list, again);
        // Single-resource gate reads request the status line but can still reuse
        // a validated answer. Even a Link on the 304 must not trigger a page read.
        std::fs::write(dir.path().join("link.repos_o_r_pulls_1"), "").unwrap();
        let seen = count(dir.path(), "seen");
        let pull = exec::get_with_status(&gh, "repos/o/r/pulls/1")
            .await
            .unwrap();
        assert_eq!(pull["v"], 1);
        assert_eq!(count(dir.path(), "seen"), seen + 1);
        assert_eq!(count(dir.path(), "costly"), 8);
        let bounded = gh
            .read_bounded("repos/o/r/pulls/1", false, 1 << 10)
            .await
            .unwrap();
        assert_eq!(bounded.trim(), r#"{"v":1}"#);
        // Paginated reads keep each page's headers for the `Link` and drop them from the text.
        let paged = gh
            .read_bounded("repos/o/r/pulls/1", true, 1 << 10)
            .await
            .unwrap();
        assert_eq!(paged.trim(), r#"{"v":1}"#);
        assert_eq!(count(dir.path(), "costly"), 9);

        // Every conditional request names github.com itself: an ambient `GH_HOST` or an
        // enterprise sign-in cannot move it, so this test does not depend on the environment.
        let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
        let conditional: Vec<_> = argv
            .lines()
            .filter(|l| l.contains("If-None-Match"))
            .collect();
        assert!(conditional.len() >= 15, "{argv}");
        assert!(
            conditional
                .iter()
                .all(|l| l.contains("--hostname github.com")),
            "{argv}"
        );

        // A clone shares what is held.
        let clone = gh.clone();
        exec::get(&clone, "repos/o/r/pulls/1").await.unwrap();
        assert_eq!(count(dir.path(), "costly"), 9);

        // Another credential never sees what the first was told, though the cache is shared.
        let other = crate::exec::GhCli {
            token: Some("other-example".into()),
            ..gh.clone()
        };
        for _ in 0..2 {
            exec::get(&other, "repos/o/r/pulls/1").await.unwrap();
        }
        assert_eq!(count(dir.path(), "costly"), 10);
        // A runner with no credential of its own may be a different login each run: no reuse.
        let operator = crate::exec::GhCli {
            token: None,
            launch: crate::exec::GhLaunch::Operator,
            ..gh.clone()
        };
        for _ in 0..2 {
            exec::get(&operator, "repos/o/r/pulls/1").await.unwrap();
        }
        assert_eq!(count(dir.path(), "costly"), 12);

        // A refusal is the error it was before, not a cached or headed answer.
        let refused = gh
            .read_bounded("repos/o/r/secret", false, 1 << 10)
            .await
            .unwrap_err();
        assert!(
            matches!(refused, crate::Error::RateLimited(_)),
            "{refused:?}"
        );
        let refused = exec::get(&gh, "repos/o/r/secret").await.unwrap_err();
        assert!(
            matches!(refused, crate::Error::RateLimited(_)),
            "{refused:?}"
        );
    }

    /// A `304` answers the validator its request carried, not what a concurrent read stored
    /// since (review of #757, P1).
    #[test]
    fn a_not_modified_is_judged_by_what_was_held_when_it_was_asked() {
        let cache = Etags::default();
        let get = held("p");
        step(&cache, &get, out(true, "HTTP/2.0 200 OK\nEtag: \"A\"\n\nA"));
        let asked_with_a = cache.held(&get);
        step(&cache, &get, out(true, "HTTP/2.0 200 OK\nEtag: \"B\"\n\nB"));
        let not_modified = out(false, "HTTP/2.0 304 Not Modified\n\n");
        assert_eq!(
            cache.settle(&get, asked_with_a.as_ref(), not_modified.clone()),
            Settled::NotModified(out(true, "A"))
        );
        // With nothing held when asked, a 304 is a failure, not the answer stored since.
        match cache.settle(&get, None, not_modified) {
            Settled::Other(o) => assert!(!o.ok),
            other => panic!("{other:?}"),
        }
    }

    /// Whose answers are kept: this token's, and none without one (round 3 of the review).
    #[test]
    fn answers_are_kept_per_token() {
        let mine = scope_of(Some("t"));
        assert!(mine.is_some());
        assert_eq!(mine, scope_of(Some("t")));
        assert_ne!(mine, scope_of(Some("u")));
        assert_eq!(scope_of(None), None);
    }

    /// Relative and pinned reads are one origin: the request names github.com itself, so an
    /// ambient `GH_HOST` or an enterprise sign-in in `hosts.yml` cannot choose another.
    #[test]
    fn a_conditional_request_is_pinned_to_github() {
        assert_eq!(
            request_args(&args(&["api", "repos/o/r/pulls/1"]), None),
            args(&[
                "api",
                "--hostname",
                "github.com",
                "--include",
                "repos/o/r/pulls/1"
            ])
        );
        let pinned = args(&[
            "api",
            "--method",
            "GET",
            "--hostname",
            "github.com",
            "--",
            "p",
        ]);
        let sent = request_args(&pinned, Some("W/\"a\""));
        assert_eq!(sent.iter().filter(|a| *a == "--hostname").count(), 1);
        assert_eq!(
            sent[..4],
            args(&["api", "-H", "If-None-Match: W/\"a\"", "--include"])[..]
        );
    }

    /// Refusals read as they did before, whatever their bytes; every attempted run is one
    /// count, a `204` is a success, and no path makes the runner panic (review of #757, P2).
    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn failures_are_classified_and_counted_once() {
        use crate::exec::Gh as _;
        use crate::meter::{Outcome, total};
        let dir = tempfile::tempdir().unwrap();
        let gh = served(dir.path());
        let gateway = crate::exec::get_with_status(&gh, "repos/o/r/gateway")
            .await
            .unwrap_err();
        assert!(matches!(
            gateway,
            crate::Error::Command {
                http_status: Some(502),
                ..
            }
        ));
        assert!(!gateway.to_string().contains("hidden"));
        let refused = gh
            .read_bounded("repos/o/r/binary403", false, 1 << 10)
            .await
            .unwrap_err();
        assert!(
            matches!(refused, crate::Error::RateLimited(_)),
            "{refused:?}"
        );
        let missing = gh
            .read_bounded("repos/o/r/binary404", false, 1 << 10)
            .await
            .unwrap_err();
        assert!(
            matches!(missing, crate::Error::BoundedReadNotFound),
            "{missing:?}"
        );

        for path in ["graphql", "", "a\nb"] {
            let _ = gh.read_bounded(path, false, 1024).await;
            let _ = gh.read_bounded(path, true, 1024).await;
        }

        // A read that follows pages is never revalidated: a 304 does not say whether the pages
        // it links changed (a list that shrank to one page would be replayed with a dead
        // cursor). Each is a full request and exactly one `gh` run.
        let comments = "repos/o/r/issues/5/comments";
        let (seen, costly) = (count(dir.path(), "seen"), count(dir.path(), "costly"));
        for _ in 0..3 {
            crate::exec::get_pages(&gh, comments).await.unwrap();
            gh.read_bounded(comments, true, 1 << 10).await.unwrap();
        }
        assert_eq!(count(dir.path(), "seen") - seen, 6);
        assert_eq!(count(dir.path(), "costly") - costly, 6);
        assert_eq!(
            total("GET repos/:o/:r/issues/:n/comments", Outcome::NotModified),
            0
        );

        // A read is exactly one `gh` run, so the check a landing guard makes before a call is
        // made before every run: even a 304 that carries a `Link` is answered, not retried.
        std::fs::write(dir.path().join("link.repos_o_r_pulls_42"), "").unwrap();
        let seen = count(dir.path(), "seen");
        for _ in 0..3 {
            crate::exec::get(&gh, "repos/o/r/pulls/42").await.unwrap();
        }
        assert_eq!(count(dir.path(), "seen") - seen, 3);

        let no_content = gh.read_bounded("repos/o/r/pages", false, 1 << 10).await;
        assert_eq!(no_content.unwrap(), "");
        let big = gh
            .read_bounded("repos/o/r/artifacts", false, 1 << 10)
            .await
            .unwrap_err();
        assert!(matches!(big, crate::Error::ResponseTooLarge), "{big:?}");
        assert_eq!(total("GET repos/:o/:r/pages", Outcome::Ok), 1);
        assert_eq!(total("GET repos/:o/:r/pages", Outcome::Failed), 0);
        assert_eq!(total("GET repos/:o/:r/artifacts", Outcome::Failed), 1);
    }

    /// A diff and the JSON of one path are two answers with two validators.
    #[test]
    fn an_accept_header_is_part_of_the_key() {
        let diff = args(&[
            "api",
            "repos/o/r/pulls/1",
            "-H",
            "Accept: application/vnd.github.diff",
        ]);
        let get = plain_get(&diff).unwrap();
        assert_eq!(get.accept, Some("application/vnd.github.diff"));
        let json = args(&["api", "repos/o/r/pulls/1"]);
        let plain = plain_get(&json).unwrap();
        let cache = Etags::default();
        step(
            &cache,
            &get,
            out(true, "HTTP/2.0 200 OK\nEtag: \"d\"\n\ndiff --git"),
        );
        assert_eq!(etag(&cache, &get).as_deref(), Some("\"d\""));
        assert_eq!(etag(&cache, &plain), None);
        // Only an `Accept` header qualifies; any other header of the caller's does not.
        let other = args(&["api", "repos/o/r/pulls/1", "-H", "X-Other: 1"]);
        assert_eq!(plain_get(&other), None);
        let two = args(&["api", "p", "-H", "Accept: a", "-H", "Accept: b"]);
        assert_eq!(plain_get(&two), None);
    }

    #[test]
    fn the_cache_is_bounded() {
        let cache = Etags::default();
        let get = |p: &'static str| held(p);
        for i in 0..(MAX_ENTRIES + 10) {
            let path: &'static str = Box::leak(format!("p{i}").into_boxed_str());
            let text = format!("HTTP/2.0 200 OK\nEtag: \"e{i}\"\n\n[]");
            step(&cache, &get(path), out(true, &text));
        }
        assert_eq!(etag(&cache, &held("p0")), None);
        assert!(etag(&cache, &held(&format!("p{}", MAX_ENTRIES + 9))).is_some());
        let big = format!(
            "HTTP/2.0 200 OK\nEtag: \"big\"\n\n{}",
            "x".repeat(MAX_ENTRY)
        );
        step(&cache, &get("big"), out(true, &big));
        assert_eq!(etag(&cache, &held("big")), None);
    }
}
