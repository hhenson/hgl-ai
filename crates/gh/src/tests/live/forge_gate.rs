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

#[derive(Default)]
struct GitReads {
    headers: Vec<Option<String>>,
    fetches: usize,
}

/// A smart-HTTP Git remote serving one bare repository through `git http-backend`. A
/// request whose `Authorization` is not `expected` gets 401; each request's value is kept.
pub(crate) struct GitHttp {
    pub(crate) url: String,
    seen: Arc<Mutex<GitReads>>,
    task: tokio::task::JoinHandle<()>,
}

impl GitHttp {
    pub(crate) async fn serve(bare: &std::path::Path, path: &str, expected: String) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/{path}", listener.local_addr().unwrap());
        let root = bare.parent().unwrap().to_path_buf();
        let name = bare.file_name().unwrap().to_str().unwrap().to_owned();
        let prefix = format!("/{path}");
        let seen = Arc::new(Mutex::new(GitReads::default()));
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
        self.seen.lock().unwrap().headers.clone()
    }

    fn fetches(&self) -> usize {
        self.seen.lock().unwrap().fetches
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
    record: &Mutex<GitReads>,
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
    {
        let mut reads = record.lock().unwrap();
        reads.headers.push(auth.clone());
        // Count requests for objects, excluding ls-remote and ref discovery.
        if method == "POST"
            && target.ends_with("/git-upload-pack")
            && body.windows(5).any(|w| w == b"want ")
        {
            reads.fetches += 1;
        }
    }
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
    s.gates.get_mut("demo").unwrap().ahead = false;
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
    let read = |auth| crate::land::history::merged_tree_as(&remote.url, &r.head, &r.m1, auth);
    use crate::land::history::GitRead;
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

/// hgl-ai#1898: on a Forgejo repository whose Git remote refuses requests without the
/// profile's `Authorization` header, the landing gate, mechanical pre-check (`PC-2`), and
/// land check (`check` and `current_facts`) all read the landing tree with the profile
/// header and reuse an ahead pass of the same tree after a predecessor lands. A projected
/// local URL in the landing gate skips the remote header and never hits the HTTP remote.
#[tokio::test]
async fn forgejo_gate_precheck_and_land_check_read_landing_tree_with_profile_header() {
    Box::pin(readers_reuse_an_ahead_pass(false)).await;
}

/// hgl-ai#2932: the same readers under a recipe that compares against the base, where the
/// projected base and the landed main are two commits of one tree.
#[tokio::test]
async fn forgejo_readers_reuse_a_base_comparison_of_the_landed_base_tree() {
    Box::pin(readers_reuse_an_ahead_pass(true)).await;
}

async fn readers_reuse_an_ahead_pass(marked: bool) {
    use crate::forge::Forge as _;
    use crate::land::check::{Status as CheckStatus, Verdicts};
    use crate::testutil::forgejo::Fixture;
    use hgl_ai_proto::precheck::{Kind as RuleKind, Rule, Status as RuleStatus};

    let r = GateRig::start_with_slots(0).await.unwrap();
    super::train::parked_builder(&r).await;
    if marked {
        let text = format!(
            "{GATE_RECIPE}env = {{ HGL_AI_REQUIRES_BASE = '1', HGL_AI_BASE_COMPARISON = 'tree' }}\n"
        );
        runs::recipe_put(&r.b, &text, None).await.unwrap();
    }
    let bare = r._tmp.path().join("origin.git");
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);

    let mut fx = Fixture::new(&["demo"]);
    let owner = fx.s.owner_for("demo").to_owned();
    let header = crate::forge::git_read_header(&fx.s, "demo").unwrap();
    let remote = GitHttp::serve(&bare, &format!("{owner}/demo.git"), header.clone()).await;
    fx.s.resolved_repos.get_mut("demo").unwrap().clone_url = remote.url.clone();
    fx.s = without_receipts(fx.s, &["demo"]);
    fx.s.gates.entry("demo".into()).or_default().verdicts = vec![r.name.into()];
    fx.s.gates.get_mut("demo").unwrap().ahead = false;

    let b = commit_on(&r.seed, "b", &r.m1, "b.txt", "b");
    let main = commit_on(&r.seed, "main", &r.m1, "main.txt", "main");
    fx.api.set(|repo| {
        repo.main = main.clone();
        repo.commit(&main, &r.m1);
        repo.commit(&r.head, &r.m1);
        repo.commit(&b, &r.m1);
        repo.file(&r.m1, "crates/gh/a.txt", "a");
        repo.file(&main, "crates/gh/a.txt", "a");
        repo.file(&main, "crates/gh/main.txt", "main");
        repo.file(&b, "crates/gh/a.txt", "a");
        repo.file(&b, "crates/gh/b.txt", "b");
        repo.pull(7, &r.head).branch = Some("codex/7-first".into());
        let p8 = repo.pull(8, &b);
        p8.branch = Some("codex/8-second".into());
        p8.base = Some(main.clone());
    });

    let builds = controller_builds();

    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
        let targets: Vec<Target> = ["7", "8"].iter().map(|t| t.parse().unwrap()).collect();
        let report =
            Box::pin(Queue::default().poll(&forge, &fx.s, &r.b, &builds, "demo", &targets))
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
        let ahead_job_id = jobs[1].id.clone();

        git(&r.seed, &["checkout", "--quiet", "-B", "main", &main]);
        git(
            &r.seed,
            &["merge", "--quiet", "--no-ff", "-m", "land 7", &r.head],
        );
        git(&r.seed, &["push", "--quiet", "--force", "origin", "main"]);
        let landed = git(&r.seed, &["rev-parse", "HEAD"]);
        let expected_tree = merge_tree(&r.seed, &landed, &b);
        assert_eq!(report.positions[1].tree, expected_tree);

        for (job, pos) in jobs.iter().zip(&report.positions) {
            let mut run = runs::run_get(&r.b, &job.id).await.unwrap().unwrap();
            run.base_sha.clone_from(&job.base);
            run.status = BuildStatus::Pass;
            run.tree = Some(pos.tree.clone());
            run.base_tree.clone_from(&pos.base_tree);
            super::ahead::publish(&r.b, job, &run).await;
        }

        // #7 has landed on main; #8 is now behind main on overlapping crate `crates/gh`.
        fx.api.set(|repo| {
            repo.main = landed.clone();
            repo.parents
                .insert(landed.clone(), vec![main.clone(), r.head.clone()]);
            repo.file(&landed, "crates/gh/a.txt", "a");
            repo.file(&landed, "crates/gh/main.txt", "main");
            repo.file(&landed, "crates/gh/head.txt", "head");
            repo.pulls.get_mut(&7).unwrap().merged = Some(landed.clone());
        });

        // 1. Landing gate (`gate::evaluate`): reuses the ahead pass over the Forgejo remote.
        let before = remote.seen().len();
        let pr = crate::gate::fetch_pr(&fx.gh, &fx.s, "demo", 8)
            .await
            .unwrap();
        let outcome = Box::pin(crate::gate::evaluate(
            &fx.gh,
            &fx.s,
            Some(&r.b),
            "demo",
            8,
            &b,
            pr,
            &Default::default(),
            false,
            None,
            None,
        ))
        .await
        .unwrap();
        assert_eq!(
            outcome.kind(),
            crate::gate::Kind::WouldMerge,
            "landing gate should reuse ahead pass: {}",
            outcome.line
        );
        assert!(
            remote.seen().len() > before,
            "landing gate read the landing tree from the forge remote"
        );

        // 2. Train gate with a synthetic projected base that exists only in the local
        // projection (not in `origin.git`): `Need::Verdicts` forwards the projected URL and
        // reuses the ahead pass without hitting the HTTP remote.
        let proj_dir = tempfile::tempdir().unwrap();
        let proj = proj_dir.path().join("projected.git");
        git(
            proj_dir.path(),
            &[
                "clone",
                "--quiet",
                "--bare",
                bare.to_str().unwrap(),
                "projected.git",
            ],
        );
        let landed_tree = git(&proj, &["rev-parse", &format!("{landed}^{{tree}}")]);
        let synth_base = git(
            &proj,
            &[
                "commit-tree",
                &landed_tree,
                "-p",
                &main,
                "-m",
                "synthetic projected base only in local projection",
            ],
        );
        // Confirm `synth_base` is absent from `origin.git` so only the local projection can read it.
        assert!(
            !std::process::Command::new("git")
                .current_dir(&bare)
                .args(["cat-file", "-e", &synth_base])
                .status()
                .unwrap()
                .success(),
            "synthetic base must exist only in the local projection"
        );
        let before = remote.seen().len();
        let pr_train = crate::gate::fetch_pr(&fx.gh, &fx.s, "demo", 8)
            .await
            .unwrap();
        let train_outcome = Box::pin(crate::gate::evaluate_train(
            &fx.gh,
            &fx.s,
            &r.b,
            "demo",
            8,
            &b,
            pr_train,
            crate::train::BuildPosition::synthetic(&synth_base, proj.to_str().unwrap()),
            None,
        ))
        .await
        .unwrap();
        assert_eq!(
            train_outcome.kind(),
            crate::gate::Kind::WouldMerge,
            "train gate should reuse ahead pass from local projection: {}",
            train_outcome.line
        );
        assert_eq!(
            remote.seen().len(),
            before,
            "train gate with projected local URL must not fetch the HTTP remote"
        );

        // Non-HTTP Forgejo clone URLs (such as SSH or file://) skip the HTTP header rather
        // than being rejected by `header_config`.
        let mut non_http = fx.s.clone();
        non_http.resolved_repos.get_mut("demo").unwrap().clone_url =
            format!("file://{}", bare.display());
        let non_http_trees =
            crate::builds::LandingTrees::for_repo(&non_http, "demo", forge.git_read_token());
        assert_eq!(
            non_http_trees.of(&b, &landed).await,
            Some(expected_tree.clone())
        );

        // 3. Precheck (`PC-2`): overlapping crate behind main reuses the ahead pass.
        let rules = crate::precheck::Rules {
            revision: 1,
            rules: vec![Rule {
                id: "PC-2".into(),
                status: RuleStatus::Active,
                kind: RuleKind::Mechanical,
                catches: "stale main".into(),
                check: "verdict on current main".into(),
                applies: vec![],
                ask: String::new(),
                example: String::new(),
                sources: vec![],
                repos: None,
                enforced_by: None,
            }],
        };
        let before = remote.seen().len();
        let assessment = Box::pin(crate::precheck::evaluate_rules(
            &fx.gh, &fx.s, &r.b, "demo", 8, &b, &rules,
        ))
        .await
        .unwrap();
        assert_eq!(assessment.verdict, "pass", "{:?}", assessment.findings);
        assert!(assessment.findings.is_empty(), "{:?}", assessment.findings);
        assert!(
            remote.seen().len() > before,
            "precheck PC-2 read the landing tree from the forge remote"
        );

        // 4. Land check (`check` and `current_facts`): reuses the ahead pass over the remote.
        let before = remote.fetches();
        let rep = Box::pin(crate::land::check::check(
            &forge,
            &fx.s,
            &r.b,
            "demo",
            8,
            Some(&b),
        ))
        .await
        .unwrap();
        let gate_line = rep.lines.iter().find(|l| l.name == "gate").unwrap();
        assert_eq!(
            gate_line.status,
            CheckStatus::Holds,
            "land check gate line should hold: {}",
            rep.text()
        );
        assert_eq!(
            remote.fetches() - before,
            1,
            "land check should fetch the commits in one batch and reuse the tree"
        );

        let before = remote.seen().len();
        let cap_pull = hgl_ai_proto::capacity::Pull {
            number: 8,
            head: b.clone(),
            branch: Some("codex/8-second".into()),
            draft: false,
            release: None,
            ready: true,
            clean: true,
            owner: false,
            reason: String::new(),
        };
        let (_shared, facts) = Box::pin(crate::land::check::current_facts(
            &forge, &fx.s, &r.b, "demo", &landed, &cap_pull,
        ))
        .await
        .unwrap();
        match &facts.verdicts {
            Ok(Verdicts::States(states)) => {
                assert_eq!(states.len(), 1);
                assert!(
                    matches!(&states[0].1, VerdictState::Pass(raw) if raw.contains(&ahead_job_id)),
                    "{states:?}"
                );
            }
            other => panic!("expected passing verdict state, got {other:?}"),
        }
        assert!(
            remote.seen().len() > before,
            "land check current_facts read the landing tree from the forge remote"
        );
    })
    .await;

    let seen = remote.seen();
    assert!(!seen.is_empty());
    assert!(
        seen.iter().all(|a| a.as_deref() == Some(header.as_str())),
        "{seen:?}"
    );
    r.stop().await;
}

/// hgl-ai#1898: on a Forgejo HTTP remote requiring the profile `Authorization` header,
/// a generated-file-only commit atop a reviewed commit reaches both `Need::GeneratedCarry`
/// (`carry::from_remote_declared_as`) and `Need::GeneratedProof` (`LandingTrees::for_repo_or_local`)
/// using the profile header, with zero `gh` calls.
#[tokio::test]
async fn forgejo_generated_carry_and_proof_fetch_with_profile_header() {
    use crate::testutil::forgejo::Fixture;
    use hgl_ai_proto::build::{StepStatus, StepSummary};
    use hgl_ai_proto::{Family, ReceiptKind, ReviewReceipt, Seat, Verdict};

    let r = GateRig::start_with_slots(0).await.unwrap();
    super::train::parked_builder(&r).await;
    let bare = r._tmp.path().join("origin.git");
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);

    // Declare `gen.txt` as checked by step `check` in the hub's recipe.
    let recipe_text =
        format!("{GATE_RECIPE}[[generated]]\nstep = \"check\"\npaths = [\"gen.txt\"]\n");
    hgl_ai_build::store::recipe_put(&r.b, &recipe_text, None)
        .await
        .unwrap();

    let mut fx = Fixture::new(&["demo"]);
    let owner = fx.s.owner_for("demo").to_owned();
    let header = crate::forge::git_read_header(&fx.s, "demo").unwrap();
    let remote = GitHttp::serve(&bare, &format!("{owner}/demo.git"), header.clone()).await;
    fx.s.resolved_repos.get_mut("demo").unwrap().clone_url = remote.url.clone();
    let gate = fx.s.gates.entry("demo".into()).or_default();
    gate.verdicts = vec![r.name.into()];
    // The manual gate checks #9 alone on main: with `ahead` enabled an
    // outsider is refused (hgl-ai#2617).
    gate.ahead = false;

    // Commit `reviewed` changes `code.txt`; `gen_head` atop it changes only declared `gen.txt`.
    let reviewed = commit_on(&r.seed, "gen-pr", &r.m1, "code.txt", "v1\n");
    let gen_head = commit_on(&r.seed, "gen-pr", &reviewed, "gen.txt", "generated\n");
    let main = r.m1.clone();
    let expected_tree = merge_tree(&r.seed, &main, &gen_head);

    fx.api.set(|repo| {
        repo.main = main.clone();
        repo.commit(&reviewed, &main);
        repo.commit(&gen_head, &reviewed);
        repo.file(&main, "a.txt", "a");
        repo.file(&reviewed, "a.txt", "a");
        repo.file(&reviewed, "code.txt", "v1\n");
        repo.file(&gen_head, "a.txt", "a");
        repo.file(&gen_head, "code.txt", "v1\n");
        repo.file(&gen_head, "gen.txt", "generated\n");
        let p9 = repo.pull(9, &gen_head);
        p9.branch = Some("codex/9-gen".into());
        p9.base = Some(main.clone());
    });

    // Author family (Gpt) for PR #9 and a clean review receipt (Claude) at `reviewed`.
    r.b.state_put(&crate::authors::key("demo", 9), "family kimi\ntask 9\n")
        .await
        .unwrap();

    let receipt = ReviewReceipt {
        kind: ReceiptKind::Review,
        review_base: None,
        repo: "demo".into(),
        pr: 9,
        head: reviewed.clone(),
        main: main.clone(),
        reviewer: Seat::new("r1").unwrap(),
        family: Family::Claude,
        model: "claude-test".into(),
        verdict: Verdict::Clean,
        evidence: "reviewed code.txt".into(),
        limitations: "unit".into(),
        findings: Vec::new(),
        disputes: Default::default(),
    };
    let mut receipt_note = Note::new(
        Seat::new("r1").unwrap(),
        fx.s.controller.clone(),
        Kind::Receipt,
        serde_json::to_string(&receipt).unwrap(),
    );
    receipt_note.repo = Some("demo".into());
    receipt_note.issue = 9;
    receipt_note.head = Some(reviewed.clone());
    r.b.send(&receipt_note).await.unwrap();

    // Dispatch a build for PR #9 at `gen_head` on `main`, then mark it Pass with `check` passed
    // on `expected_tree`.
    let builds = controller_builds();
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
        let target: Target = "9".parse().unwrap();
        let report =
            Box::pin(Queue::default().poll(&forge, &fx.s, &r.b, &builds, "demo", &[target]))
                .await
                .unwrap();
        assert_eq!(report.stopped, None);
        let inbox = builder_inbox("parked").unwrap();
        let job: BuildJob =
            r.b.read_page(&[inbox], 1, 100)
                .await
                .unwrap()
                .0
                .into_iter()
                .filter(|i| i.note.kind == Kind::Build)
                .map(|i| serde_json::from_str(&i.note.body).unwrap())
                .next()
                .unwrap();
        let mut run = runs::run_get(&r.b, &job.id).await.unwrap().unwrap();
        run.base_sha.clone_from(&job.base);
        run.status = BuildStatus::Pass;
        run.tree = Some(expected_tree.clone());
        run.steps = vec![StepSummary::new("check", StepStatus::Pass)];
        runs::verdict_put(&r.b, &job, &run, None).await.unwrap();
        runs::run_put(&r.b, &run).await.unwrap();

        let before = remote.seen().len();
        let pr = crate::gate::fetch_pr(&fx.gh, &fx.s, "demo", 9)
            .await
            .unwrap();
        let outcome = Box::pin(crate::gate::evaluate(
            &fx.gh,
            &fx.s,
            Some(&r.b),
            "demo",
            9,
            &gen_head,
            pr,
            &Default::default(),
            false,
            None,
            None,
        ))
        .await
        .unwrap();
        assert_eq!(
            outcome.kind(),
            crate::gate::Kind::WouldMerge,
            "generated carry + proof should pass on header-required Forgejo remote: {}",
            outcome.line
        );
        assert!(
            outcome.line.contains("over generated files gen.txt"),
            "expected generated-file carry evidence in gate line: {}",
            outcome.line
        );
        assert!(
            remote.seen().len() > before,
            "generated carry and proof must fetch over the Forgejo remote"
        );
        let report = async || {
            Box::pin(crate::land::check::check(
                &forge,
                &fx.s,
                &r.b,
                "demo",
                9,
                Some(&gen_head),
            ))
            .await
            .unwrap()
        };
        let checked = report().await;
        assert_eq!(
            checked.lines[1].status,
            crate::land::check::Status::Holds,
            "{}",
            checked.text()
        );
        assert!(
            checked.lines[1].record.contains(&reviewed)
                && checked.lines[1].record.contains("gen.txt"),
            "{}",
            checked.text()
        );
        run.tree = Some("a".repeat(40));
        runs::run_put(&r.b, &run).await.unwrap();
        let checked = report().await;
        assert_eq!(
            checked.lines[1].status,
            crate::land::check::Status::Missing,
            "{}",
            checked.text()
        );
        assert!(
            checked.lines[1].record.contains("tree that lands"),
            "{}",
            checked.text()
        );
    })
    .await;

    let seen = remote.seen();
    assert!(!seen.is_empty());
    assert!(
        seen.iter().all(|a| a.as_deref() == Some(header.as_str())),
        "{seen:?}"
    );
    r.stop().await;
}

/// hgl-ai#2441: the land check reads a release cut from the landing tree against `main`,
/// and a path exemption never skips the builds of one: a note-only PR that the exemption
/// would let through needs its verdicts once the recipe declares the note's path a release
/// path, and keeps the exemption where the recipe declares none.
#[tokio::test]
async fn land_check_gates_a_release_cut_before_a_path_exemption() {
    use crate::testutil::forgejo::Fixture;

    let r = GateRig::start_with_slots(0).await.unwrap();
    let bare = r._tmp.path().join("origin.git");
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let mut fx = Fixture::new(&["demo"]);
    let owner = fx.s.owner_for("demo").to_owned();
    let header = crate::forge::git_read_header(&fx.s, "demo").unwrap();
    let remote = GitHttp::serve(&bare, &format!("{owner}/demo.git"), header).await;
    fx.s.resolved_repos.get_mut("demo").unwrap().clone_url = remote.url.clone();
    let gate = fx.s.gates.entry("demo".into()).or_default();
    gate.verdicts = vec![r.name.into()];
    gate.verdicts_skip_paths = vec![r"^relnote\.md$".into()];

    let head = commit_on(&r.seed, "release-note", &r.m1, "relnote.md", "note\n");
    let main = r.m1.clone();
    fx.api.set(|repo| {
        repo.main = main.clone();
        repo.commit(&head, &main);
        repo.file(&main, "a.txt", "a");
        repo.file(&head, "a.txt", "a");
        repo.file(&head, "relnote.md", "note\n");
        repo.pull(9, &head);
    });
    let gate_line = async || {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
        let report = Box::pin(crate::land::check::check(
            &forge,
            &fx.s,
            &r.b,
            "demo",
            9,
            Some(&head),
        ))
        .await
        .unwrap();
        report
            .lines
            .iter()
            .find(|l| l.name == "gate")
            .cloned()
            .unwrap()
    };
    fx.run(async {
        // No release declaration: the exemption stands.
        let before = gate_line().await;
        assert!(
            before.record.contains("local verdicts not needed"),
            "{before:?}"
        );
        // The recipe names the note a release path: the verdict is required.
        let text =
            format!("{GATE_RECIPE}[release]\npaths = [\"relnote.md\"]\nsteps = [\"check\"]\n");
        hgl_ai_build::store::recipe_put(&r.b, &text, None)
            .await
            .unwrap();
        let after = gate_line().await;
        assert!(
            !after.record.contains("local verdicts not needed"),
            "{after:?}"
        );
        assert_eq!(
            after.status,
            crate::land::check::Status::Missing,
            "{after:?}"
        );
        assert!(after.record.contains(r.name), "{after:?}");
    })
    .await;
    r.stop().await;
}

/// The commits of the dispatch fixture, pinned (fixed metadata and messages) so that their
/// object names, and with them the verdict keys over them, are the same in every run: a
/// root, the head that adds g.txt to it, `reduced_base` that holds the same file already
/// (the head adds nothing there), `release_base` that is the root and an empty commit (the
/// file is the change), and `main`, another such commit. All give the head's own landing
/// tree.
struct PinnedCommits {
    root: String,
    head: String,
    reduced_base: String,
    release_base: String,
    main: String,
}

/// One Git command in `dir` that depends on nothing inherited: no `GIT_*` variable of this
/// process reaches it (identity, dates, configuration entries, repository and index
/// locations alike), no system or global configuration is read, and the identity and dates
/// are set here. `leak` are variables an environment may hold, put in place and then
/// removed with the rest, so that a test can show the removal.
fn pinned_git(dir: &std::path::Path, leak: &[(&str, &str)], args: &[&str]) -> String {
    let date = "2026-12-19T08:00:00+0000";
    let mut git = std::process::Command::new("git");
    git.args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir);
    for (name, value) in leak {
        git.env(name, value);
    }
    let inherited: Vec<String> = std::env::vars()
        .map(|(name, _)| name)
        .chain(leak.iter().map(|(name, _)| (*name).to_owned()))
        .filter(|name| name.starts_with("GIT_"))
        .collect();
    for name in inherited {
        git.env_remove(name);
    }
    let output = git
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// The [`PinnedCommits`] made in `seed` (a clone with an `origin`) and pushed.
fn pinned_commits(seed: &std::path::Path, leak: &[(&str, &str)]) -> PinnedCommits {
    let git = |args: &[&str]| pinned_git(seed, leak, args);
    let commit = |branch: &str, from: Option<&str>, file: Option<(&str, &str)>, message: &str| {
        match from {
            Some(from) => git(&["checkout", "--quiet", "-B", branch, from]),
            None => git(&["checkout", "--quiet", "--orphan", branch]),
        };
        if from.is_none() {
            git(&["rm", "-rf", "--quiet", "--ignore-unmatch", "."]);
        }
        if let Some((name, text)) = file {
            std::fs::write(seed.join(name), text).unwrap();
            git(&["add", name]);
        }
        git(&["commit", "--quiet", "--allow-empty", "-m", message]);
        git(&["push", "--quiet", "--force", "origin", branch]);
        git(&["rev-parse", "HEAD"])
    };
    let root = commit("pin-root", None, Some(("f.txt", "one\n")), "root");
    let head = commit("pin-head", Some(&root), Some(("g.txt", "g\n")), "head");
    let reduced_base = commit(
        "pin-reduced",
        Some(&root),
        Some(("g.txt", "g\n")),
        "reduced base 0",
    );
    let release_base = commit("pin-release", Some(&root), None, "release base");
    let main = commit("pin-main", Some(&root), None, "main");
    let pinned = PinnedCommits {
        root,
        head,
        reduced_base,
        release_base,
        main,
    };
    // The names of every object are fixed: a change of Git's object format, or of one
    // setting above, is seen here and not as a reversed key order in a test further on.
    for (name, id, expected) in [
        (
            "root",
            &pinned.root,
            "b14081d493c2b1aa2929c5540fee91374095df40",
        ),
        (
            "head",
            &pinned.head,
            "75db8d84a860142783a2bf6997cec3585e79c8ca",
        ),
        (
            "reduced base",
            &pinned.reduced_base,
            "332edd050d0813b4ed0b02f1de42901988ff03de",
        ),
        (
            "release base",
            &pinned.release_base,
            "a277fed9fc3665c655661d42f9d710945cc1e8e5",
        ),
        (
            "main",
            &pinned.main,
            "661e6e453664038c29c28054d74ce4ef9aff28ed",
        ),
    ] {
        assert_eq!(id, expected, "the pinned {name}");
    }
    pinned
}

/// hgl-ai#2441: the fixture's object names do not depend on the environment it runs in,
/// whatever a `GIT_*` variable says (here a commit encoding, which adds a header to every
/// commit), and the reduced pass's verdict key sorts before the release pass's.
#[test]
fn the_dispatch_fixtures_commits_and_key_order_ignore_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    // A seed clone with its own origin, for each run.
    let seed = |name: &str| {
        let bare = dir.path().join(format!("{name}.git"));
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
        git(
            dir.path(),
            &["clone", "--quiet", bare.to_str().unwrap(), name],
        );
        dir.path().join(name)
    };
    let leak = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "i18n.commitEncoding"),
        ("GIT_CONFIG_VALUE_0", "windows-1252"),
        ("GIT_AUTHOR_NAME", "Test User"),
        ("GIT_COMMITTER_EMAIL", "other@example.invalid"),
    ];
    let (leaked, seed) = (seed("leaked"), seed("plain"));
    let pinned = pinned_commits(&leaked, &leak);
    let again = pinned_commits(&seed, &[]);
    for (a, b) in [
        (&pinned.root, &again.root),
        (&pinned.head, &again.head),
        (&pinned.reduced_base, &again.reduced_base),
        (&pinned.release_base, &again.release_base),
        (&pinned.main, &again.main),
    ] {
        assert_eq!(a, b);
    }
    let key =
        |base: &str| hgl_ai_proto::build::verdict_key("demo", 7, "linux", &pinned.head, base, 2);
    assert!(key(&pinned.reduced_base) < key(&pinned.release_base));
}

/// hgl-ai#2441: the final dispatch decides as the gate does on a release cut. The cut
/// matches a path exemption, which the gate and the dispatch both set aside; and a tree with
/// a reduced pass (made where its pair was no cut) and a release pass (from another base)
/// dispatches on the release pass the gate accepted. Scope: integration tier, a real
/// builder, `git http-backend` and JetStream.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dispatch_follows_the_gate_on_a_release_cut() {
    use crate::builds::{LandingTrees, Requests, verdict_state_checked};
    use crate::testutil::forgejo::Fixture;
    use hgl_ai_forge::Forge as _;
    use hgl_ai_proto::build::VerdictValue;

    let Some(r) = GateRig::start(true).await else {
        return;
    };
    let bare = r._tmp.path().join("origin.git");
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let mut fx = Fixture::new(&["demo"]);
    let owner = fx.s.owner_for("demo").to_owned();
    let header = crate::forge::git_read_header(&fx.s, "demo").unwrap();
    let remote = GitHttp::serve(&bare, &format!("{owner}/demo.git"), header).await;
    fx.s.resolved_repos.get_mut("demo").unwrap().clone_url = remote.url.clone();
    let gate = fx.s.gates.entry("demo".into()).or_default();
    gate.verdicts = vec![r.name.into()];
    gate.verdicts_skip_paths = vec![r"^g\.txt$".into()];

    let PinnedCommits {
        head,
        reduced_base,
        release_base,
        main,
        ..
    } = pinned_commits(&r.seed, &[]);
    let recipe = format!(
        "{GATE_RECIPE}[[step]]\nname = \"full\"\non = [\"nightly\"]\nrun = \"true\"\nmemcap_gb = 1\ntime = \"2m\"\n\
         [release]\npaths = [\"g.txt\"]\nsteps = [\"full\"]\n"
    );
    hgl_ai_build::store::recipe_put(&r.b, &recipe, None)
        .await
        .unwrap();
    // The verdict lookup lists keys, which hash head, base and recipe revision. The reduced
    // pass's key comes before the release pass's, so that the reduced pass is the first
    // candidate of the tree and only the release filter can choose the other. The platform
    // name leads both keys alike, so the order holds on each.
    let revision = r.rev().await;
    assert_eq!(revision, 2, "the rig's recipe, then this one");
    let key =
        |base: &str| hgl_ai_proto::build::verdict_key("demo", 7, r.name, &head, base, revision);
    assert!(
        key(&reduced_base) < key(&release_base),
        "{} {}",
        key(&reduced_base),
        key(&release_base)
    );
    fx.api.set(|repo| {
        repo.main = main.clone();
        repo.commit(&head, &main);
        repo.file(&main, "a.txt", "a");
        repo.file(&head, "a.txt", "a");
        repo.file(&head, "g.txt", "g\n");
        repo.pull(7, &head);
    });
    let builds = controller_builds();
    let reduced = judged(&r.b, &builds, r.name, &head, &reduced_base).await;
    let release = judged(&r.b, &builds, r.name, &head, &release_base).await;
    let (VerdictState::Pass(reduced), VerdictState::Pass(release)) = (reduced, release) else {
        panic!("both builds pass");
    };
    assert!(!VerdictValue::parse(&reduced).unwrap().release, "{reduced}");
    assert!(VerdictValue::parse(&release).unwrap().release, "{release}");

    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
        let facts = crate::gate::Facts {
            pr: crate::gate::fetch_pr(&fx.gh, &fx.s, "demo", 7)
                .await
                .unwrap(),
            ..Default::default()
        };
        let dispatch = crate::gate::DispatchReview {
            settings: &fx.s,
            facts: &facts,
            closes: None,
        };
        // The exemption gives way to the release gate: the build is required.
        let required = dispatch
            .review_requirements(&forge, &r.b, "demo", &main, Some(revision))
            .await
            .unwrap();
        assert_eq!(required, [r.name.to_string()]);
        // No pass is recorded for this pair yet: the tree's own are read, and a release cut
        // takes the release pass, not the reduced one that sorts first.
        let passes = dispatch
            .review_passes(&forge, &r.b, "demo", &main, &required, Some(revision))
            .await
            .unwrap();
        assert_eq!(passes.len(), 1);
        assert_eq!(passes[0].raw, release);
        // The gate takes the same pass.
        let trees = LandingTrees::for_repo(&fx.s, "demo", forge.git_read_token());
        let state = verdict_state_checked(
            Some(&r.b),
            Requests::Landing(None),
            Some(&trees),
            None,
            "demo",
            7,
            r.name,
            &head,
            &main,
        )
        .await
        .unwrap();
        assert_eq!(state, VerdictState::Pass(release.clone()));
        let facts = crate::gate::Facts {
            verdicts: Some(vec![(r.name.to_string(), state)]),
            ..facts
        };
        let dispatch = crate::gate::DispatchReview {
            settings: &fx.s,
            facts: &facts,
            closes: None,
        };
        let passes = dispatch
            .review_passes(&forge, &r.b, "demo", &main, &required, Some(revision))
            .await
            .unwrap();
        assert_eq!(passes[0].raw, release);

        // The recipe revision that declares no release gate leaves the exemption standing,
        // and each revision decides for itself: the one pinned at capture, not the active.
        let (_, plain) = hgl_ai_build::store::recipe_put(&r.b, GATE_RECIPE, None)
            .await
            .unwrap();
        assert_ne!(plain, revision);
        for (pinned, expected) in [
            (Some(plain), Vec::new()),
            (Some(revision), vec![r.name.to_string()]),
            (None, Vec::new()),
        ] {
            let required = dispatch
                .review_requirements(&forge, &r.b, "demo", &main, pinned)
                .await
                .unwrap();
            assert_eq!(required, expected, "pinned {pinned:?}");
        }
    })
    .await;
    r.stop().await;
}

/// hgl-ai#2275: a Land check over a target and 17 peers on shared unlanded history
/// lists the open heads once and reads every commit range from its own checkout. The
/// forge is asked for no range, and each peer is still judged.
#[tokio::test]
async fn land_check_shares_ancestry_across_target_and_peers() {
    use crate::testutil::forgejo::Fixture;

    let r = GateRig::start_with_slots(0).await.unwrap();
    let bare = r._tmp.path().join("origin.git");
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let mut fx = Fixture::new(&["demo"]);
    let owner = fx.s.owner_for("demo").to_owned();
    let header = crate::forge::git_read_header(&fx.s, "demo").unwrap();
    let remote = GitHttp::serve(&bare, &format!("{owner}/demo.git"), header).await;
    fx.s.resolved_repos.get_mut("demo").unwrap().clone_url = remote.url.clone();

    let shared = &r.head;
    let head = commit_on(&r.seed, "target", shared, "target.txt", "target\n");
    let peers: Vec<(u64, String)> = (10..27)
        .map(|n| {
            let file = format!("peer{n}.txt");
            (
                n,
                commit_on(&r.seed, &format!("peer{n}"), shared, &file, "peer\n"),
            )
        })
        .collect();
    fx.api.set(|repo| {
        repo.main = r.m1.clone();
        repo.commit(shared, &r.m1);
        repo.commit(&head, shared);
        repo.pull(9, &head);
        for (n, peer) in &peers {
            repo.commit(peer, shared);
            repo.pull(*n, peer);
        }
    });

    r.b.state_put("train.order.demo", "9 10").await.unwrap();
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
        let report = Box::pin(crate::land::check::check(
            &forge,
            &fx.s,
            &r.b,
            "demo",
            9,
            Some(&head),
        ))
        .await
        .unwrap();
        let gate = report.lines.iter().find(|l| l.name == "gate").unwrap();
        assert!(gate.record.contains("not stacked"), "{}", report.text());
        let batch = report.lines.iter().find(|l| l.name == "batch").unwrap();
        for (n, _) in &peers {
            assert!(batch.record.contains(&format!("#{n}")), "{}", report.text());
        }
    })
    .await;
    let calls = fx.api.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.url.contains("commits?sha="))
            .count(),
        0,
        "every range comes from the checkout"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.url.contains("pulls?state=open"))
            .count(),
        1,
        "the target and every peer rank against one open-head list"
    );

    // A peer behind the target on the shared history is still held by it.
    let (behind, behind_head) = &peers[0];
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
        let report = Box::pin(crate::land::check::check(
            &forge,
            &fx.s,
            &r.b,
            "demo",
            *behind,
            Some(behind_head),
        ))
        .await
        .unwrap();
        let gate = report.lines.iter().find(|l| l.name == "gate").unwrap();
        assert!(gate.record.contains("stacked on #9"), "{}", report.text());
    })
    .await;
    r.stop().await;
}

/// hgl-ai#2275 r1: candidates rank against the listed heads, so a peer whose pull read
/// shows another head moved during the check. Here #4 moves from an unrelated tip onto
/// an unlanded ancestor of the target, under an unchanged order. The check scans again
/// and finds the target stacked on #4.
#[tokio::test]
async fn land_check_rescans_when_a_peer_moves_between_the_list_and_its_read() {
    use crate::testutil::forgejo::{Fixture, Hook};

    let r = GateRig::start_with_slots(0).await.unwrap();
    let bare = r._tmp.path().join("origin.git");
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let mut fx = Fixture::new(&["demo"]);
    let owner = fx.s.owner_for("demo").to_owned();
    let header = crate::forge::git_read_header(&fx.s, "demo").unwrap();
    let remote = GitHttp::serve(&bare, &format!("{owner}/demo.git"), header).await;
    fx.s.resolved_repos.get_mut("demo").unwrap().clone_url = remote.url.clone();

    let ancestor = commit_on(&r.seed, "ancestor", &r.m1, "ancestor.txt", "a\n");
    let head = commit_on(&r.seed, "target", &ancestor, "target.txt", "target\n");
    let unrelated = commit_on(&r.seed, "peer", &r.m1, "peer.txt", "peer\n");
    fx.api.set(|repo| {
        repo.main = r.m1.clone();
        repo.commit(&ancestor, &r.m1);
        repo.commit(&head, &ancestor);
        repo.commit(&unrelated, &r.m1);
        repo.pull(9, &head);
        repo.pull(4, &unrelated);
    });
    r.b.state_put("train.order.demo", "9 4").await.unwrap();
    let (arrived, held) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    fx.api
        .on(Method::Get, "pulls/4", 1, Hook::Hold(arrived, wait));
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
        let mut check = Box::pin(crate::land::check::check(
            &forge,
            &fx.s,
            &r.b,
            "demo",
            9,
            Some(&head),
        ));
        tokio::select! {
            result = &mut check => panic!("missed the peer read: {:?}", result.err()),
            arrived = held => arrived.unwrap(),
        }
        fx.api.set(|repo| {
            repo.pull(4, &ancestor);
        });
        resume.send(()).unwrap();
        let report = check.await.unwrap();
        let gate = report.lines.iter().find(|l| l.name == "gate").unwrap();
        assert!(gate.record.contains("stacked on #4"), "{}", report.text());
    })
    .await;
    assert_eq!(
        fx.api
            .calls()
            .iter()
            .filter(|c| c.url.contains("pulls?state=open"))
            .count(),
        2,
        "the moved head made the check list and scan again"
    );
    r.stop().await;
}

/// hgl-ai#2275 r2: open membership counts as well as heads. #4 is listed open at an
/// unlanded ancestor of the target, then closes unmerged at the same SHA before its own
/// read. The check scans again, so the closed PR no longer stacks the target.
#[tokio::test]
async fn land_check_rescans_when_a_listed_peer_closes_before_its_read() {
    use crate::testutil::forgejo::{Fixture, Hook};

    let r = GateRig::start_with_slots(0).await.unwrap();
    let bare = r._tmp.path().join("origin.git");
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let mut fx = Fixture::new(&["demo"]);
    let owner = fx.s.owner_for("demo").to_owned();
    let header = crate::forge::git_read_header(&fx.s, "demo").unwrap();
    let remote = GitHttp::serve(&bare, &format!("{owner}/demo.git"), header).await;
    fx.s.resolved_repos.get_mut("demo").unwrap().clone_url = remote.url.clone();

    let ancestor = commit_on(&r.seed, "ancestor", &r.m1, "ancestor.txt", "a\n");
    let head = commit_on(&r.seed, "target", &ancestor, "target.txt", "target\n");
    fx.api.set(|repo| {
        repo.main = r.m1.clone();
        repo.commit(&ancestor, &r.m1);
        repo.commit(&head, &ancestor);
        repo.pull(9, &head);
        repo.pull(4, &ancestor);
    });
    r.b.state_put("train.order.demo", "4 9").await.unwrap();
    let (arrived, held) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    fx.api
        .on(Method::Get, "pulls/4", 1, Hook::Hold(arrived, wait));
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo").unwrap();
        let mut check = Box::pin(crate::land::check::check(
            &forge,
            &fx.s,
            &r.b,
            "demo",
            9,
            Some(&head),
        ));
        tokio::select! {
            result = &mut check => panic!("missed the peer read: {:?}", result.err()),
            arrived = held => arrived.unwrap(),
        }
        fx.api.set(|repo| repo.issue(4).closed = true);
        resume.send(()).unwrap();
        let report = check.await.unwrap();
        let gate = report.lines.iter().find(|l| l.name == "gate").unwrap();
        assert!(gate.record.contains("not stacked"), "{}", report.text());
    })
    .await;
    assert_eq!(
        fx.api
            .calls()
            .iter()
            .filter(|c| c.url.contains("pulls?state=open"))
            .count(),
        2,
        "the closed peer made the check list and scan again"
    );
    r.stop().await;
}

/// PR #1957 round 4 P2: `RECEIPT_CARRY_REPO` (`hgl-ai`) uses `receipt_carry_url` for
/// same-tree verdict reuse during Trial E; remote fetches must carry repository-scoped
/// credentials instead of using the credential-free local reader.
#[tokio::test]
async fn trial_e_receipt_carry_repo_reuses_same_tree_verdict_over_authenticated_http_remote() {
    use hgl_ai_proto::{Family, Verdict};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let original: String = (1..=40).map(|i| format!("line {i}\n")).collect();
    let repo_work = r._tmp.path().join("hgl-ai-work");
    let bare = r._tmp.path().join("hgl-ai-origin.git");
    git(
        r._tmp.path(),
        &["init", "--quiet", "--bare", "hgl-ai-origin.git"],
    );
    git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    git(
        r._tmp.path(),
        &[
            "clone",
            "--quiet",
            bare.to_str().unwrap(),
            repo_work.to_str().unwrap(),
        ],
    );
    git(&repo_work, &["checkout", "-qb", "main"]);
    std::fs::write(repo_work.join("code"), &original).unwrap();
    git(&repo_work, &["add", "code"]);
    git(&repo_work, &["commit", "-qm", "base"]);
    let base = git(&repo_work, &["rev-parse", "HEAD"]);

    // PR touches line 10 of `code`.
    git(&repo_work, &["checkout", "-qb", "pr-e", &base]);
    std::fs::write(
        repo_work.join("code"),
        original.replace("line 10", "pr-change"),
    )
    .unwrap();
    git(&repo_work, &["commit", "-qam", "pr"]);
    let reviewed = git(&repo_work, &["rev-parse", "HEAD"]);

    // `main_1` touches line 30 of `code` (so ordinary carry refuses, while Trial E holds).
    git(&repo_work, &["checkout", "main"]);
    std::fs::write(
        repo_work.join("code"),
        original.replace("line 30", "main-change"),
    )
    .unwrap();
    git(&repo_work, &["commit", "-qam", "main1"]);
    let main_1 = git(&repo_work, &["rev-parse", "HEAD"]);

    git(&repo_work, &["checkout", "pr-e"]);
    git(&repo_work, &["merge", "--no-edit", "main"]);
    let head = git(&repo_work, &["rev-parse", "HEAD"]);
    let expected_tree = git(&repo_work, &["rev-parse", &format!("{head}^{{tree}}")]);

    // `main_2` advances `main` with the same tree as `main_1` so same-tree reuse applies.
    git(&repo_work, &["checkout", "main"]);
    git(&repo_work, &["commit", "--allow-empty", "-qm", "main2"]);
    let main_2 = git(&repo_work, &["rev-parse", "HEAD"]);
    git(
        &repo_work,
        &[
            "push",
            "-q",
            "origin",
            "main:refs/heads/main",
            &format!("{head}:refs/pull/7/head"),
        ],
    );

    let mut s = settings();
    {
        let rules = s.gates.entry("hgl-ai".into()).or_default();
        rules.review_receipt = true;
        rules.carry_same_patch = true;
        rules.train = false;
        rules.verdicts = vec!["linux".into()];
    }

    let mut fx = crate::testutil::forgejo::Fixture::with_settings(s, &["hgl-ai"]);
    let owner = fx.s.owner_for("hgl-ai").to_owned();
    let header = crate::forge::git_read_header(&fx.s, "hgl-ai").unwrap();
    let remote = GitHttp::serve(&bare, &format!("{owner}/hgl-ai.git"), header.clone()).await;
    fx.s.resolved_repos.get_mut("hgl-ai").unwrap().clone_url = remote.url.clone();
    fx.s.receipt_carry_url.clone_from(&remote.url);
    fx.api.set(|repo| {
        repo.main = main_2.clone();
        repo.parents.insert(base.clone(), vec![]);
        repo.parents.insert(reviewed.clone(), vec![base.clone()]);
        repo.parents.insert(main_1.clone(), vec![base.clone()]);
        repo.parents.insert(main_2.clone(), vec![main_1.clone()]);
        repo.parents
            .insert(head.clone(), vec![reviewed.clone(), main_1.clone()]);
        let pr = repo.pull(7, &head);
        pr.branch = Some("codex/980-format-patterns".into());
        pr.base = Some(main_2.clone());
    });

    register_pr_author(&r.b, "hgl-ai").await;
    crate::authors::record(&r.b, "hgl-ai", 980, [980], [Family::Kimi])
        .await
        .unwrap();
    crate::authors::record(&r.b, "hgl-ai", 7, [980], [Family::Kimi])
        .await
        .unwrap();

    let mut receipt: hgl_ai_proto::ReviewReceipt =
        serde_json::from_str(&fixture("receipt.json")).unwrap();
    receipt.repo = "hgl-ai".into();
    receipt.head.clone_from(&reviewed);
    receipt.main.clone_from(&base);
    receipt.family = Family::Claude;
    receipt.verdict = Verdict::Clean;
    let reviewer = receipt.reviewer.clone();
    let mut rnote = Note::new(
        reviewer,
        fx.s.controller.clone(),
        Kind::Receipt,
        serde_json::to_string(&receipt).unwrap(),
    );
    rnote.repo = Some("hgl-ai".into());
    rnote.issue = 7;
    rnote.head = Some(reviewed.clone());
    r.b.send(&rnote).await.unwrap();

    // Put a passing verdict for `(head, main_1)` (`expected_tree`), while `(head, main_2)`
    // has no exact-key verdict and must reuse via remote `LandingTrees` lookup.
    let (_, rev) =
        hgl_ai_build::store::recipe_put(&r.b, &GATE_RECIPE.replace("demo", "hgl-ai"), None)
            .await
            .unwrap();
    let build_id = "20261211-120000-111111";
    let run: hgl_ai_proto::build::Summary = serde_json::from_value(json!({
        "v": 1, "id": build_id, "repo": "hgl-ai", "pr": 7, "head": head,
        "base_sha": main_1, "tree": expected_tree, "dirty": false,
        "host": "linux-1", "platform": "linux", "executor": "local",
        "status": BuildStatus::Pass, "recipe_rev": rev,
        "started_at": "20261211T120000Z", "steps": [], "log_dir": "",
        "reason": "test", "requester": "w1"
    }))
    .unwrap();
    runs::run_put(&r.b, &run).await.unwrap();
    let old_key = hgl_ai_proto::build::verdict_key("hgl-ai", 7, "linux", &head, &main_1, rev);
    r.b.verdict_put(
        &old_key,
        &format!("{head} {main_1} pass {build_id} linux-1 r{rev} tree={expected_tree}"),
    )
    .await
    .unwrap();

    let carried = fx
        .run(crate::gate::has_carried_receipt(
            &fx.gh, &fx.s, &r.b, "hgl-ai", 7, &head, &main_2,
        ))
        .await
        .unwrap();
    assert!(
        carried,
        "Trial E must reuse same-tree verdict over authenticated receipt_carry_url remote"
    );
    let seen = remote.seen();
    assert!(!seen.is_empty());
    assert!(
        seen.iter().all(|a| a.as_deref() == Some(header.as_str())),
        "all git HTTP fetches must send repository-scoped Authorization header: {seen:?}"
    );
    r.stop().await;
}
