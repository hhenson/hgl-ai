//! Integration tier (hgl-ai#833): the Forgejo provider's writes and `thread resolve`
//! against a real Forgejo. A throwaway forge is started from `forgejo` on `PATH` (or
//! `HGL_FORGEJO_BIN`) in a temporary directory: SQLite, loopback, one administrator. No
//! other forge is written to. Skipped, with the reason printed, without the binary.

#![cfg(feature = "integration-tests")]

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use hgl_ai_proto::Seat;

use super::*;
use crate::Settings;
use crate::forge::Fence;
use crate::forge::forgejo::ForgejoForge;
use crate::forge::forgejo::findings::memory::Memory;
use crate::forge::http::{self, Http, Method, Request as HttpRequest, Transport};
use crate::forge::{
    BranchMerge, CommentOutcome, ForgeWrite, NewIssue, NewPullRequest, ReviewSubmission,
    ReviewVerdict, ThreadResolution,
};
use crate::thread_resolve::{self, Asker, Request};

mod adaptor;

struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn forgejo_bin() -> Option<PathBuf> {
    if let Some(b) = std::env::var_os("HGL_FORGEJO_BIN") {
        return Some(PathBuf::from(b));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join("forgejo"))
        .find(|p| p.is_file())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn run(bin: &Path, ini: &Path, work: &Path, args: &[&str]) -> String {
    let out = Command::new(bin)
        .arg("--config")
        .arg(ini)
        .arg("--work-path")
        .arg(work)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "forgejo {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn secret(bin: &Path, name: &str) -> String {
    let out = Command::new(bin)
        .args(["generate", "secret", name])
        .output()
        .unwrap();
    assert!(out.status.success(), "generate secret {name}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A forge, its API base, its web base, and the administrator's token.
fn start(bin: &Path, dir: &Path) -> (Running, String, String, String) {
    let port = free_port();
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let ini = dir.join("app.ini");
    let web = format!("http://127.0.0.1:{port}");
    std::fs::write(
        &ini,
        format!(
            "APP_NAME = scratch\nRUN_MODE = prod\nWORK_PATH = {w}\n\n\
             [server]\nPROTOCOL = http\nHTTP_ADDR = 127.0.0.1\nHTTP_PORT = {port}\n\
             ROOT_URL = {web}/\nDISABLE_SSH = true\nOFFLINE_MODE = true\n\
             LFS_START_SERVER = false\nAPP_DATA_PATH = {d}\n\n\
             [database]\nDB_TYPE = sqlite3\nPATH = {d}/forge.db\n\n\
             [repository]\nROOT = {w}/repos\nDEFAULT_BRANCH = main\n\n\
             [security]\nINSTALL_LOCK = true\nSECRET_KEY = {sk}\nINTERNAL_TOKEN = {it}\n\n\
             [oauth2]\nJWT_SECRET = {jwt}\n\n\
             [service]\nDISABLE_REGISTRATION = true\n\n\
             [mailer]\nENABLED = false\n\n[actions]\nENABLED = false\n\n\
             [session]\nPROVIDER = file\n\n[log]\nMODE = console\nLEVEL = warn\n\n\
             [webhook]\nALLOWED_HOST_LIST = loopback\n",
            w = dir.display(),
            d = data.display(),
            sk = secret(bin, "SECRET_KEY"),
            it = secret(bin, "INTERNAL_TOKEN"),
            jwt = secret(bin, "JWT_SECRET"),
        ),
    )
    .unwrap();
    run(bin, &ini, dir, &["migrate"]);
    run(
        bin,
        &ini,
        dir,
        &[
            "admin",
            "user",
            "create",
            "--admin",
            "--username",
            "fleet",
            "--email",
            "fleet@users.invalid",
            "--random-password",
            "--must-change-password=false",
        ],
    );
    let token = run(
        bin,
        &ini,
        dir,
        &[
            "admin",
            "user",
            "generate-access-token",
            "--username",
            "fleet",
            "--token-name",
            "scratch",
            "--scopes",
            "all",
            "--raw",
        ],
    );
    let server = Running(
        Command::new(bin)
            .arg("--config")
            .arg(&ini)
            .arg("--work-path")
            .arg(dir)
            .arg("web")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let t = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            t.elapsed() < Duration::from_secs(90),
            "the forge did not start"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    (server, format!("{web}/api/v1"), web, token)
}

async fn call(
    http: &Http,
    api: &str,
    token: &str,
    method: Method,
    path: &str,
    body: Value,
) -> Value {
    let authorization = format!("token {token}");
    let reply = http
        .send(HttpRequest::write(
            method,
            &format!("{api}/{path}"),
            Some(&body),
            Some(&authorization),
            1 << 20,
        ))
        .await
        .unwrap();
    assert!(
        (200..300).contains(&reply.status),
        "{path}: HTTP {}",
        reply.status
    );
    serde_json::from_str(&reply.body).unwrap_or(Value::Null)
}

async fn get(http: &Http, api: &str, token: &str, path: &str) -> Value {
    let authorization = format!("token {token}");
    let reply = http
        .send(HttpRequest::get(
            &format!("{api}/{path}"),
            http::JSON,
            Some(&authorization),
            1 << 20,
        ))
        .await
        .unwrap();
    assert_eq!(reply.status, 200, "{path}");
    serde_json::from_str(&reply.body).unwrap()
}

fn file(path: &str, text: &str) -> Value {
    json!({"operation": "create", "path": path,
           "content": base64::engine::general_purpose::STANDARD.encode(text)})
}

#[tokio::test]
async fn live_forgejo_writes_and_thread_resolve() {
    let Some(bin) = forgejo_bin() else {
        eprintln!("skipped: no forgejo binary (PATH or HGL_FORGEJO_BIN)");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (_server, api, web, token) = start(&bin, dir.path());
    let http = Http::new().unwrap();
    let r = "repos/fleet/alpha";
    call(
        &http,
        &api,
        &token,
        Method::Post,
        "user/repos",
        json!({"name": "alpha", "auto_init": true, "default_branch": "main", "readme": "Default"}),
    )
    .await;
    for (branch, path) in [("feature", "src/a.rs"), ("draft", "src/c.rs")] {
        call(
            &http,
            &api,
            &token,
            Method::Post,
            &format!("{r}/contents"),
            json!({
                "branch": "main", "new_branch": branch, "message": format!("add {path}"),
                "files": [file(path, "fn a() {}\nfn b() {}\n")],
            }),
        )
        .await;
    }
    for name in ["ready", "tier-2"] {
        call(
            &http,
            &api,
            &token,
            Method::Post,
            &format!("{r}/labels"),
            json!({"name": name, "color": "#00aabb"}),
        )
        .await;
    }
    let tok = write_secret_file(dir.path(), "fleet.tok", &token);
    let store = Memory::default();
    let forge = ForgejoForge::from_resolved(
        ResolvedRepo::new(
            "alpha",
            ForgeProvider::Forgejo,
            "fleet",
            &web,
            &api,
            format!("{web}/fleet/alpha.git"),
        ),
        RoleCredential {
            role: Some("bridge".into()),
            token_file: Some(tok),
            landing_token_file: None,
        },
    )
    .unwrap()
    .with_findings(&store);

    // Pull requests: opened, retitled; a draft is a draft and stays one.
    let open = |branch: &str, draft: bool| NewPullRequest {
        title: "A change".into(),
        body: "Body".into(),
        branch: branch.into(),
        base: "main".into(),
        draft,
    };
    let n = forge
        .open_pull_request("alpha", &open("feature", false))
        .await
        .unwrap()
        .number;
    forge
        .retitle_pull_request("alpha", n, "Renamed")
        .await
        .unwrap();
    let pr = forge.fetch_pr("alpha", n).await.unwrap();
    assert_eq!((pr.title.as_str(), pr.draft), ("Renamed", false));
    let d = forge
        .open_pull_request("alpha", &open("draft", true))
        .await
        .unwrap()
        .number;
    assert!(forge.fetch_pr("alpha", d).await.unwrap().draft);
    forge
        .retitle_pull_request("alpha", d, "Still a draft")
        .await
        .unwrap();
    let dp = forge.fetch_pr("alpha", d).await.unwrap();
    assert_eq!((dp.title.as_str(), dp.draft), ("Still a draft", true));
    // A draft retitled to a title that itself starts with the prefix reads back as
    // written, and writing what was read changes nothing.
    let literal = "WIP: investigate";
    for title in [literal, literal] {
        forge.retitle_pull_request("alpha", d, title).await.unwrap();
        let dp = forge.fetch_pr("alpha", d).await.unwrap();
        assert_eq!((dp.title.as_str(), dp.draft), (literal, true));
    }

    // Comments.
    let posted = forge
        .post_comment_unless_declined("alpha", n, "hello from the provider")
        .await
        .unwrap();
    assert!(
        matches!(&posted, CommentOutcome::Posted(p) if p.created_at.is_some()),
        "{posted:?}"
    );
    assert!(
        forge
            .issue_comments("alpha", n)
            .await
            .unwrap()
            .iter()
            .any(|c| c.body == "hello from the provider")
    );

    // Labels.
    forge.add_label("alpha", n, "ready").await.unwrap();
    assert!(forge.add_label("alpha", n, "missing").await.is_err());
    let issue = IssueRef::new("fleet/alpha", n);
    assert_eq!(
        forge.issue_labels(&issue).await.unwrap().unwrap(),
        ["ready"]
    );
    forge.remove_label("alpha", n, "ready").await.unwrap();
    forge.remove_label("alpha", n, "ready").await.unwrap();
    assert!(
        forge
            .issue_labels(&issue)
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    forge
        .rename_label("alpha", "tier-2", "tier-3")
        .await
        .unwrap();
    let mut names = forge.repo_label_names("alpha").await.unwrap();
    names.sort();
    assert_eq!(names, ["ready", "tier-3"]);

    // A review thread, opened when seen, resolved once with a reply on the thread.
    let head = pr.head.clone();
    call(&http, &api, &token, Method::Post, &format!("{r}/pulls/{n}/reviews"), json!({
        "event": "COMMENT", "body": "", "commit_id": head,
        "comments": [{"path": "src/a.rs", "body": "[gpt] (r5, gpt) P1: fix this", "new_position": 1}],
    }))
    .await;
    let threads = forge.review_threads("alpha", n).await.unwrap();
    assert_eq!(threads.len(), 1);
    assert!(!threads[0].resolved);
    let thread = threads[0].id.clone();
    let fence = Fence::none();
    let ask = |head: &str| Request {
        number: n,
        thread: thread.clone(),
        head: head.into(),
        reply: "Fixed.".into(),
    };
    let other = "1".repeat(40);
    assert_eq!(
        forge
            .resolve_review_thread("alpha", n, &other, &thread, &fence)
            .await
            .unwrap(),
        ThreadResolution::HeadMoved { head: head.clone() }
    );
    let mut s: Settings = crate::testutil::settings();
    s.owner = "someone-else".into();
    s.note_authors = vec!["fleet".into()];
    assert!(
        thread_resolve::resolve(
            &forge,
            &s,
            "alpha",
            &Asker::Seat(Seat::new("w5").unwrap()),
            &ask(&head),
            &fence,
        )
        .await
        .is_err()
    );
    assert_eq!(
        thread_resolve::resolve(
            &forge,
            &s,
            "alpha",
            &Asker::Seat(Seat::new("r5").unwrap()),
            &ask(&head),
            &fence,
        )
        .await
        .unwrap(),
        ThreadResolution::Resolved
    );
    let threads = forge.review_threads("alpha", n).await.unwrap();
    assert_eq!(threads.len(), 1, "the reply joined the thread: {threads:?}");
    assert!(threads[0].resolved);
    assert_eq!(
        forge
            .resolve_review_thread("alpha", n, &head, &thread, &fence)
            .await
            .unwrap(),
        ThreadResolution::AlreadyResolved
    );
    // Exactly the opening comment and one reply, on the same file and line.
    let reviews = get(&http, &api, &token, &format!("{r}/pulls/{n}/reviews")).await;
    let mut comments = Vec::new();
    for review in reviews.as_array().unwrap() {
        let id = review["id"].as_u64().unwrap();
        let list = get(
            &http,
            &api,
            &token,
            &format!("{r}/pulls/{n}/reviews/{id}/comments"),
        )
        .await;
        comments.extend(list.as_array().unwrap().iter().cloned());
    }
    assert_eq!(comments.len(), 2, "{comments:?}");
    assert!(
        comments
            .iter()
            .all(|c| c["path"] == "src/a.rs" && c["position"] == 1)
    );
    // A thread opened later blocks again; so does a later question at the line just
    // resolved (review 5912.1), which joins that conversation and opens it again.
    for line in [2, 1] {
        call(
            &http,
            &api,
            &token,
            Method::Post,
            &format!("{r}/pulls/{n}/reviews"),
            json!({
                "event": "COMMENT", "body": "", "commit_id": head,
                "comments": [{"path": "src/a.rs", "body": "Why this?", "new_position": line}],
            }),
        )
        .await;
    }
    let threads = forge.review_threads("alpha", n).await.unwrap();
    assert_eq!(threads.len(), 2, "{threads:?}");
    assert_eq!(
        threads.iter().filter(|t| !t.resolved).count(),
        2,
        "{threads:?}"
    );

    // No Git data writes on this forge.
    let merge = BranchMerge {
        branch: "feature".into(),
        expected_head: head.clone(),
        commit: head.clone(),
        message: "m".into(),
    };
    assert!(matches!(
        forge.merge_into_branch("alpha", &merge, &fence).await,
        Err(Error::Unsupported(_))
    ));

    // A review at the exact head, recorded on that commit.
    match forge
        .submit_review("alpha", n, &head, ReviewVerdict::Comment, "noted", &fence)
        .await
        .unwrap()
    {
        ReviewSubmission::Submitted(r) => assert_eq!(r.commit.as_deref(), Some(head.as_str())),
        other => panic!("{other:?}"),
    }

    // An issue once per operation key: the retry finds it.
    let issue = NewIssue {
        key: "q833/live".into(),
        first_attempt: chrono::Utc::now(),
        title: "Follow up".into(),
        body: "body".into(),
        labels: vec!["ready".into()],
    };
    let made = forge.create_issue("alpha", &issue, &fence).await.unwrap();
    assert!(made.created);
    let again = forge.create_issue("alpha", &issue, &fence).await.unwrap();
    assert_eq!((again.number, again.created), (made.number, false));
    let labels = forge
        .issue_labels(&IssueRef::new("fleet/alpha", made.number))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(labels, ["ready"]);

    // hgl-ai#1839: one read gives every label, past Forgejo's default page (30) and
    // largest page (50) of a list.
    let many: Vec<String> = (0..60).map(|i| format!("many-{i:02}")).collect();
    for name in &many {
        call(
            &http,
            &api,
            &token,
            Method::Post,
            &format!("{r}/labels"),
            json!({"name": name, "color": "#00aabb"}),
        )
        .await;
    }
    call(
        &http,
        &api,
        &token,
        Method::Post,
        &format!("{r}/issues/{}/labels", made.number),
        json!({"labels": many}),
    )
    .await;
    let mut labels = forge
        .issue_labels(&IssueRef::new("fleet/alpha", made.number))
        .await
        .unwrap()
        .unwrap();
    labels.sort();
    let mut want = many;
    want.push("ready".into());
    want.sort();
    assert_eq!(labels, want);
}
