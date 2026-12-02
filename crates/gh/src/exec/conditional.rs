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
    pub path: &'a str,
    /// The caller's `Accept` header: a diff and the JSON of one path are different answers.
    pub accept: Option<&'a str>,
    pub include: bool,
}

impl PlainGet<'_> {
    fn key(&self) -> String {
        match self.accept {
            Some(a) => format!("{}\n{a}", self.path),
            None => self.path.to_string(),
        }
    }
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
    while let Some(a) = it.next() {
        match a {
            "--include" => include = true,
            "--method" if it.next()? != "GET" => return None,
            "--method" => {}
            "--hostname" if it.next()? != "github.com" => return None,
            "--hostname" => {}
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
    let path = path.filter(|p| !p.is_empty() && *p != "graphql" && !p.contains(['\n', '\r']))?;
    Some(PlainGet {
        path,
        accept,
        include,
    })
}

/// `args` with the headers requested and, when `etag` is known, its `If-None-Match`.
pub fn request_args(args: &[String], etag: Option<&str>) -> Vec<String> {
    let mut out = vec!["api".to_string()];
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

impl Etags {
    /// The `ETag` held for `path`.
    pub fn etag(&self, get: &PlainGet<'_>) -> Option<String> {
        let s = self.0.lock().ok()?;
        s.by_path.get(&get.key()).map(|e| e.etag.clone())
    }

    /// Read the answer of a run made with [`request_args`] (`ran`) for `get`, and keep it
    /// when it is a new `200` with an `ETag`.
    pub fn settle(&self, get: &PlainGet<'_>, ran: Output) -> Settled {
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
                let held = self.0.lock().ok().and_then(|mut s| {
                    s.touch(&key);
                    s.by_path.get(&key).map(|e| e.text.clone())
                });
                match held {
                    Some(text) => Settled::NotModified(shape(&text, true, String::new())),
                    // Not asked for, or evicted meanwhile: a failed read, retried by the caller.
                    None => Settled::Other(shape(&ran.stdout, false, ran.stderr)),
                }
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
fn status_of(headers: &str) -> Option<u16> {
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
            path,
            accept: None,
            include: false,
        }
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
                "-H",
                "If-None-Match: W/\"a\"",
                "--include",
                "repos/o/r/x"
            ])
        );
        assert_eq!(
            request_args(&args(&["api", "--include", "repos/o/r/x"]), None),
            args(&["api", "--include", "repos/o/r/x"])
        );
    }

    const FRESH: &str =
        "HTTP/2.0 200 OK\nEtag: W/\"v1\"\nLink: <https://api.github.com/p2>; rel=\"next\"\n\n[1]";

    #[test]
    fn a_not_modified_returns_the_held_answer_in_the_shape_asked() {
        let cache = Etags::default();
        let plain = PlainGet {
            path: "p",
            accept: None,
            include: false,
        };
        let with = PlainGet {
            path: "p",
            accept: None,
            include: true,
        };
        assert_eq!(
            cache.settle(&plain, out(true, FRESH)),
            Settled::Fresh(out(true, "[1]"))
        );
        assert_eq!(cache.etag(&held("p")).as_deref(), Some("W/\"v1\""));
        let not_modified = out(false, "HTTP/2.0 304 Not Modified\nEtag: W/\"v1\"\n\n");
        assert_eq!(
            cache.settle(&plain, not_modified.clone()),
            Settled::NotModified(out(true, "[1]"))
        );
        // The same answer keeps its `Link` header for a caller that follows pages.
        assert_eq!(
            cache.settle(&with, not_modified),
            Settled::NotModified(out(true, FRESH))
        );
    }

    #[test]
    fn a_changed_answer_replaces_the_held_one() {
        let cache = Etags::default();
        let get = PlainGet {
            path: "p",
            accept: None,
            include: false,
        };
        cache.settle(&get, out(true, FRESH));
        let next = "HTTP/2.0 200 OK\nEtag: W/\"v2\"\n\n[1,2]";
        assert_eq!(
            cache.settle(&get, out(true, next)),
            Settled::Fresh(out(true, "[1,2]"))
        );
        assert_eq!(cache.etag(&held("p")).as_deref(), Some("W/\"v2\""));
    }

    #[test]
    fn failures_read_as_they_did_without_headers() {
        let cache = Etags::default();
        let get = PlainGet {
            path: "p",
            accept: None,
            include: false,
        };
        let failed = Output {
            ok: false,
            stdout: "HTTP/2.0 403 Forbidden\nX-Ratelimit-Remaining: 0\n\n{\"message\":\"API rate limit exceeded\"}".into(),
            stderr: "gh: API rate limit exceeded (HTTP 403)".into(),
        };
        match cache.settle(&get, failed) {
            Settled::Other(o) => {
                assert!(!o.ok);
                assert_eq!(o.stdout, "{\"message\":\"API rate limit exceeded\"}");
                assert!(o.stderr.contains("rate limit"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(cache.etag(&held("p")), None);
        // A `304` with nothing held is a failed read, never an empty answer.
        match cache.settle(&get, out(false, "HTTP/2.0 304 Not Modified\n\n")) {
            Settled::Other(o) => assert!(!o.ok),
            other => panic!("{other:?}"),
        }
    }

    /// A `gh` that serves versioned resources with ETags as GitHub does: a request that names
    /// the current version gets a `304` (exit 1, as `gh api` ends), any other the body.
    /// `costly` lists the requests that would cost quota.
    fn served(dir: &std::path::Path) -> crate::exec::GhCli {
        use std::os::unix::fs::PermissionsExt as _;
        let d = dir.display();
        let script = format!(
            r#"#!/bin/sh
inm=""; path=""
while [ $# -gt 0 ]; do
  case "$1" in
    -H) inm="${{2#If-None-Match: }}"; shift ;;
    api|--include|--method|GET|--hostname|github.com|--) ;;
    *) path="$1" ;;
  esac
  shift
done
key=$(printf %s "$path" | tr '/?=&:' '_____')
ver=$(cat "{d}/ver.$key" 2>/dev/null || echo 1)
echo "$path" >> "{d}/seen"
case "$path" in */secret) printf 'HTTP/2.0 403 Forbidden\n\n{{"message":"API rate limit exceeded"}}'; echo 'gh: API rate limit exceeded (HTTP 403)' >&2; exit 1 ;; esac
if [ "$inm" = "W/\"$ver\"" ]; then
  printf 'HTTP/2.0 304 Not Modified\nEtag: W/"%s"\n\n' "$ver"; echo 'gh: HTTP 304' >&2; exit 1
fi
echo "$path" >> "{d}/costly"
printf 'HTTP/2.0 200 OK\nEtag: W/"%s"\n\n{{"v":%s}}' "$ver" "$ver"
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

    fn count(dir: &std::path::Path, file: &str) -> usize {
        std::fs::read_to_string(dir.join(file)).map_or(0, |t| t.lines().count())
    }

    /// hgl-ai#753: a polled read of an unchanged resource costs quota once, not per round;
    /// a changed resource is read in full; a refusal is read as it always was.
    #[tokio::test]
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

        // A paginated read and a bounded read use the same cache, each page apart.
        let list = exec::get_list(&gh, "repos/o/r/issues/9/comments")
            .await
            .unwrap();
        assert_eq!(list.len(), 1);
        let again = exec::get_list(&gh, "repos/o/r/issues/9/comments")
            .await
            .unwrap();
        assert_eq!(list, again);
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
        assert_eq!(count(dir.path(), "costly"), 7);

        // A clone shares what is held.
        let clone = gh.clone();
        exec::get(&clone, "repos/o/r/pulls/1").await.unwrap();
        assert_eq!(count(dir.path(), "costly"), 7);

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
        cache.settle(
            &get,
            out(true, "HTTP/2.0 200 OK\nEtag: \"d\"\n\ndiff --git"),
        );
        assert_eq!(cache.etag(&get).as_deref(), Some("\"d\""));
        assert_eq!(cache.etag(&plain), None);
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
            cache.settle(&get(path), out(true, &text));
        }
        assert_eq!(cache.etag(&held("p0")), None);
        assert!(
            cache
                .etag(&held(&format!("p{}", MAX_ENTRIES + 9)))
                .is_some()
        );
        let big = format!(
            "HTTP/2.0 200 OK\nEtag: \"big\"\n\n{}",
            "x".repeat(MAX_ENTRY)
        );
        cache.settle(&get("big"), out(true, &big));
        assert_eq!(cache.etag(&held("big")), None);
    }
}
