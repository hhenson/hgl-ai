//! hgl-ai#1894: `build gate` on a repository Forgejo serves. Its heads and `main` come from
//! the provider (a scripted Forgejo API), its Git reads go to a smart-HTTP remote that
//! refuses a request without the profile's `Authorization` header, and its `gh` fails
//! when run. Scope: integration tier, real `git http-backend` and JetStream.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::builds::{
    VerdictState,
    ahead::{Queue, Target},
};
use crate::exec::{Gh, Output};
use crate::forge::http::scripted::Scripted;
use crate::forge::http::{Method, Reply};
use crate::testutil::{FORGEJO_API, PROFILE_TOKEN};
use hgl_ai_build::store as runs;
use hgl_ai_proto::build::{BuildStatus, builder_inbox};

/// A `gh` that must not run: each run is recorded and fails.
#[derive(Clone, Default)]
struct NoGh(Arc<Mutex<Vec<String>>>);

impl Gh for NoGh {
    async fn exec(&self, args: Vec<String>, _stdin: Option<Vec<u8>>) -> crate::Result<Output> {
        self.0.lock().unwrap().push(args.join(" "));
        Err(Error::Auth("gh must not run".into()))
    }
}

/// A smart-HTTP Git remote serving one bare repository through `git http-backend`. A
/// request whose `Authorization` is not `expected` gets 401; each request's value is kept.
struct GitHttp {
    url: String,
    seen: Arc<Mutex<Vec<Option<String>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl GitHttp {
    async fn serve(bare: &std::path::Path, path: &str, expected: String) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/{path}", listener.local_addr().unwrap());
        let root = bare.parent().unwrap().to_path_buf();
        let name = bare.file_name().unwrap().to_str().unwrap().to_owned();
        let prefix = format!("/{path}");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let task = tokio::spawn(async move {
            loop {
                let (conn, _) = listener.accept().await.unwrap();
                let (root, name, prefix) = (root.clone(), name.clone(), prefix.clone());
                let (record, expected) = (record.clone(), expected.clone());
                tokio::spawn(async move {
                    answer(conn, &root, &name, &prefix, &expected, &record).await;
                });
            }
        });
        Self { url, seen, task }
    }

    fn seen(&self) -> Vec<Option<String>> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for GitHttp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// One request: read it, refuse it without the header, else run `git http-backend`.
async fn answer(
    mut conn: tokio::net::TcpStream,
    root: &std::path::Path,
    name: &str,
    prefix: &str,
    expected: &str,
    record: &Mutex<Vec<Option<String>>>,
) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let end = loop {
        if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match conn.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
    };
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let method = first.next().unwrap_or_default().to_owned();
    let target = first.next().unwrap_or_default().to_owned();
    let headers: BTreeMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let mut body = raw[end..].to_vec();
    if headers
        .get("transfer-encoding")
        .is_some_and(|t| t == "chunked")
    {
        body = chunked(&mut conn, body).await;
    } else if let Some(n) = headers.get("content-length") {
        let n: usize = n.parse().unwrap();
        while body.len() < n {
            match conn.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(k) => body.extend_from_slice(&buf[..k]),
            }
        }
    }
    let auth = headers.get("authorization").cloned();
    record.lock().unwrap().push(auth.clone());
    if auth.as_deref() != Some(expected) {
        let _ = conn
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"forge\"\r\n\
                  Content-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        return;
    }
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let rest = path.strip_prefix(prefix).unwrap_or(path);
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("http-backend")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", format!("/{name}{rest}"))
        .env("REQUEST_METHOD", &method)
        .env("QUERY_STRING", query)
        .env("REMOTE_ADDR", "127.0.0.1")
        .env("CONTENT_LENGTH", body.len().to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (header, var) in [
        ("content-type", "CONTENT_TYPE"),
        ("content-encoding", "HTTP_CONTENT_ENCODING"),
        ("git-protocol", "GIT_PROTOCOL"),
    ] {
        if let Some(v) = headers.get(header) {
            cmd.env(var, v);
        }
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    tokio::spawn(async move {
        let _ = stdin.write_all(&body).await;
    });
    let out = child.wait_with_output().await.unwrap();
    let split = out
        .stdout
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, 4))
        .or_else(|| {
            out.stdout
                .windows(2)
                .position(|w| w == b"\n\n")
                .map(|i| (i, 2))
        });
    let Some((i, sep)) = split else { return };
    let cgi = String::from_utf8_lossy(&out.stdout[..i]).into_owned();
    let mut status = "200 OK".to_owned();
    let mut reply = String::new();
    for line in cgi.lines() {
        match line.split_once(':') {
            Some((k, v)) if k.eq_ignore_ascii_case("status") => status = v.trim().to_owned(),
            Some(_) => reply.push_str(&format!("{line}\r\n")),
            None => {}
        }
    }
    let content = &out.stdout[i + sep..];
    let _ = conn
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\n{reply}Content-Length: {}\r\nConnection: close\r\n\r\n",
                content.len()
            )
            .as_bytes(),
        )
        .await;
    let _ = conn.write_all(content).await;
}

/// The decoded body of a chunked request whose first bytes are `have`.
async fn chunked(conn: &mut tokio::net::TcpStream, mut have: Vec<u8>) -> Vec<u8> {
    let mut body = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        while !have.windows(2).any(|w| w == b"\r\n") {
            let n = conn.read(&mut buf).await.unwrap();
            assert!(n > 0, "chunked body ended early");
            have.extend_from_slice(&buf[..n]);
        }
        let eol = have.windows(2).position(|w| w == b"\r\n").unwrap();
        let size = usize::from_str_radix(
            String::from_utf8_lossy(&have[..eol])
                .split(';')
                .next()
                .unwrap()
                .trim(),
            16,
        )
        .unwrap();
        while have.len() < eol + 2 + size + 2 {
            let n = conn.read(&mut buf).await.unwrap();
            assert!(n > 0, "chunked body ended early");
            have.extend_from_slice(&buf[..n]);
        }
        if size == 0 {
            return body;
        }
        body.extend_from_slice(&have[eol + 2..eol + 2 + size]);
        have.drain(..eol + 2 + size + 2);
    }
}

/// A Forgejo API serving `full`'s pull requests and `main` from `state`. Every other
/// request is kept in `unscripted` and fails.
fn forgejo(full: &str, state: Arc<Mutex<Api>>, unscripted: Arc<Mutex<Vec<String>>>) -> Scripted {
    let repo = format!("repos/{full}/");
    let full = full.to_owned();
    Scripted::handler(FORGEJO_API, move |request| {
        let rel = request
            .url
            .strip_prefix(&format!("{FORGEJO_API}/"))
            .unwrap_or(request.url);
        let parts: Vec<&str> = rel
            .strip_prefix(&repo)
            .map(|r| r.split('/').collect())
            .unwrap_or_default();
        let api = state.lock().unwrap();
        Ok(match (request.method, parts.as_slice()) {
            (Method::Get, ["branches", "main"]) => Reply::new(
                200,
                json!({"name": "main", "commit": {"id": api.main}}).to_string(),
            ),
            (Method::Get, ["pulls", n]) if api.heads.contains_key(*n) => {
                let head = &api.heads[*n];
                Reply::new(
                    200,
                    json!({
                        "id": 7000, "number": n.parse::<u64>().unwrap(), "state": "open",
                        "merged": false, "mergeable": true, "draft": false,
                        "merge_commit_sha": null, "title": "Change", "body": "",
                        "html_url": format!("https://forge.example.test/{full}/pulls/{n}"),
                        "head": {"ref": format!("codex/{n}"), "sha": head,
                            "repo": {"full_name": full}},
                        "base": {"ref": "main", "sha": api.main, "repo": {"full_name": full}},
                        "labels": [], "user": {"login": "octo"},
                    })
                    .to_string(),
                )
            }
            _ => {
                unscripted.lock().unwrap().push(rel.to_owned());
                Reply::new(404, json!({"message": "not scripted"}).to_string())
            }
        })
    })
}

/// What the scripted Forgejo shows: `main` and each pull request's head.
struct Api {
    main: String,
    heads: BTreeMap<String, String>,
}

/// The tree of `head` merged onto `base` as the builder merges it, in the seed.
fn merge_tree(seed: &std::path::Path, base: &str, head: &str) -> String {
    git(seed, &["merge-tree", "--write-tree", base, head])
}

#[tokio::test]
async fn forgejo_gate_ahead_reads_the_provider_fetches_with_the_profile_header_and_runs_no_gh() {
    let r = GateRig::start_with_slots(0).await.unwrap();
    super::train::parked_builder(&r).await;
    let dir = tempfile::tempdir().unwrap();
    let mut s = settings();
    crate::testutil::on_forgejo(&mut s, "demo", dir.path());
    let owner = s.owner_for("demo").to_owned();
    let bare = r._tmp.path().join("origin.git");
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let header = crate::forge::git_read_header(&s, "demo").unwrap();
    let remote = GitHttp::serve(&bare, &format!("{owner}/demo.git"), header.clone()).await;
    let resolved = s.resolved_repo("demo");
    s.resolved_repos.insert(
        s.repo_name("demo"),
        crate::forge::ResolvedRepo::new(
            "demo",
            resolved.provider,
            owner.clone(),
            resolved.web_base.clone(),
            resolved.api_base.clone(),
            remote.url.clone(),
        ),
    );
    assert!(!s.github_serves("demo"));
    s.gates.entry("demo".into()).or_default().verdicts = vec![r.name.into()];
    let b = commit_on(&r.seed, "b", &r.m1, "b.txt", "b");
    let main = commit_on(&r.seed, "main", &r.m1, "main.txt", "main");
    let api = Arc::new(Mutex::new(Api {
        main: main.clone(),
        heads: BTreeMap::from([("7".into(), r.head.clone()), ("8".into(), b.clone())]),
    }));
    let unscripted = Arc::new(Mutex::new(Vec::new()));
    let transport = Arc::new(forgejo(&s.full("demo"), api.clone(), unscripted.clone()));
    let gh = NoGh::default();
    let builds = controller_builds();
    let gate = |pr: u64| {
        let (gh, s, bus, builds) = (&gh, &s, &r.b, &builds);
        async move {
            let (head, on, mut states) =
                Box::pin(crate::builds::gate(gh, s, bus, builds, "demo", pr, None))
                    .await
                    .unwrap();
            (head, on, states.remove(0).1)
        }
    };

    crate::forge::test_transport::CURRENT
        .scope(transport.clone(), async {
            // `build gate demo --ahead 7 --ahead 8`.
            let forge = crate::forge::for_repo(&gh, &s, "demo").unwrap();
            let targets: Vec<Target> = ["7", "8"].iter().map(|t| t.parse().unwrap()).collect();
            let report =
                Box::pin(Queue::default().poll(&forge, &s, &r.b, &builds, "demo", &targets))
                    .await
                    .unwrap();
            assert_eq!(report.stopped, None);
            assert_eq!(report.positions.len(), 2);
            let inbox = builder_inbox("parked").unwrap();
            let jobs: Vec<BuildJob> =
                r.b.read_page(&[inbox], 1, 100)
                    .await
                    .unwrap()
                    .0
                    .into_iter()
                    .filter(|i| i.note.kind == Kind::Build)
                    .map(|i| serde_json::from_str(&i.note.body).unwrap())
                    .collect();
            assert_eq!(jobs.len(), 2);
            // Heads and `main` are the provider's; the first builds on `main`.
            assert_eq!((jobs[0].issue, &jobs[0].head), (7, &r.head));
            assert_eq!((jobs[1].issue, &jobs[1].head), (8, &b));
            assert_eq!(jobs[0].base.as_ref(), Some(&main));
            assert_eq!(jobs[1].train_base, [&main, &r.head].map(String::clone));

            // Each position's tree is its landing's merge-tree: #7 on `main`, then #8 on
            // `main` after #7 lands.
            assert_eq!(
                report.positions[0].tree,
                merge_tree(&r.seed, &main, &r.head)
            );
            git(&r.seed, &["checkout", "--quiet", "-B", "main", &main]);
            git(
                &r.seed,
                &["merge", "--quiet", "--no-ff", "-m", "land 7", &r.head],
            );
            git(&r.seed, &["push", "--quiet", "--force", "origin", "main"]);
            let landed = git(&r.seed, &["rev-parse", "HEAD"]);
            assert_eq!(report.positions[1].tree, merge_tree(&r.seed, &landed, &b));
            for (job, pos) in jobs.iter().zip(&report.positions) {
                assert_eq!(job.base.as_ref(), Some(&pos.base));
                let mut run = runs::run_get(&r.b, &job.id).await.unwrap().unwrap();
                run.base_sha.clone_from(&job.base);
                run.status = BuildStatus::Pass;
                run.tree = Some(pos.tree.clone());
                runs::verdict_put(&r.b, job, &run, None).await.unwrap();
                runs::run_put(&r.b, &run).await.unwrap();
            }

            // `build gate demo 8` once #7 has landed: the provider's new `main`, and the
            // pass of the ahead build of the same tree, read over the forge's Git remote.
            api.lock().unwrap().main = landed.clone();
            let fetched = remote.seen().len();
            let (head, on, state) = gate(8).await;
            assert_eq!((head, on), (b.clone(), landed.clone()));
            assert!(
                matches!(&state, VerdictState::Pass(raw) if raw.contains(&jobs[1].id)),
                "{state:?}"
            );
            assert!(
                remote.seen().len() > fetched,
                "the gate read the landing tree"
            );
        })
        .await;

    // Every Git request carried the profile's header, and nothing asked GitHub.
    let seen = remote.seen();
    assert!(!seen.is_empty());
    assert!(
        seen.iter().all(|a| a.as_deref() == Some(header.as_str())),
        "{seen:?}"
    );
    assert!(header.starts_with("Basic "));
    assert!(
        gh.0.lock().unwrap().is_empty(),
        "{:?}",
        gh.0.lock().unwrap()
    );
    assert!(unscripted.lock().unwrap().is_empty(), "{unscripted:?}");
    let calls = transport.calls();
    assert!(
        calls.iter().any(|c| c.ends_with("/branches/main")),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .all(|c| c.starts_with(&format!("repos/{owner}/demo/"))),
        "{calls:?}"
    );
    assert!(
        transport
            .seen()
            .iter()
            .all(|q| q.authorization.as_deref() == Some(&format!("token {PROFILE_TOKEN}"))),
        "the API reads used the profile's token"
    );
    r.stop().await;
}

#[tokio::test]
async fn the_forge_remote_refuses_a_git_read_without_the_profile_header() {
    let r = GateRig::start_with_slots(0).await.unwrap();
    let bare = r._tmp.path().join("origin.git");
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let remote = GitHttp::serve(&bare, "acme/demo.git", "Basic right".into()).await;
    let read = |auth| crate::train::history::merged_tree_as(&remote.url, &r.head, &r.m1, auth);
    use crate::train::history::GitRead;
    assert!(read(GitRead::Github(None)).await.is_err());
    assert!(read(GitRead::Header("Basic wrong")).await.is_err());
    assert_eq!(
        read(GitRead::Header("Basic right")).await.unwrap(),
        Some(git(
            &r.seed,
            &["rev-parse", &format!("{}^{{tree}}", r.head)]
        ))
    );
    assert!(remote.seen().contains(&None));
    r.stop().await;
}
