use super::*;
use crate::{http::scripted::Scripted, provider};
use hgl_ai_kit::{
    hub::memory::MemoryHub,
    testing::{contract, player::Fixtures},
};
use serde_json::json;
const DATE: &str = "2026-12-18T17:00:00Z";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// With the console's address, as an installed adaptor has it.
fn decided() -> DecidedFigures {
    DecidedFigures {
        console_url: Some("https://console.example".into()),
        ..Default::default()
    }
}

fn fixture(hub: Arc<dyn Hub>, repo: ForgejoForge) -> Arc<Ingress> {
    // No worker of the copy runs here, and nothing can be written at this place.
    let place = Some("/dev/null/copy".into());
    let find = find::Texts::new(vec![repo.clone()], place, FindFigures::default(), None);
    let repos = BTreeMap::from([(repo.full(&repo.repo).to_ascii_lowercase(), repo)]);
    Arc::new(Ingress {
        docs: risk::Documents::new(&repos, Figures::default(), None),
        pulls: pulls::Pulls::new(ReadFigures::default(), None),
        tiers: tiers::Tiers::new(TierFigures::default(), None),
        landings: landings::Landings::new(LandedFigures::default(), None),
        decisions: decisions::Decisions::new(decided(), None),
        receipts: receipts::Receipts::new(ReceiptFigures::default(), None),
        comments: Default::default(),
        find,
        later: Default::default(),
        writes: write::Writes::new(WriteFigures::default(), crate::http::TIMEOUT_S, None),
        standby: figures::Source::new(StandbyFigures::default(), None, |cfg| cfg.standby.valid()),
        rows: ready::Rows::new(Default::default(), None),
        refusals: ready::Refusals::new(RefusedFigures::default(), None),
        comparison: Comparison::new(ComparisonFigures::default(), None),
        turns: Default::default(),
        claims: Default::default(),
        queues: Default::default(),
        path: "/hook".into(),
        key: Hmac::new_from_slice(b"fixture").unwrap(),
        main_branch: "main".into(),
        subscriptions: [
            "issues",
            "issue_label",
            "pull_request",
            "pull_request_label",
            "pull_request_sync",
            "issue_comment",
            "pull_request_comment",
            "pull_request_review",
        ]
        .map(String::from)
        .into(),
        rules: Arc::default(),
        review_bot: "advisory".into(),
        repos,
        hub,
        order: std::array::from_fn(|_| Mutex::new(())),
        deferred: Default::default(),
        snapshots: Default::default(),
        anchors: Default::default(),
        kept: Default::default(),
        stats: Arc::default(),
    })
}

fn receiver(bus: &MemoryHub) -> Arc<Ingress> {
    fixture(
        Arc::new(bus.connect(ROLE)),
        provider(Arc::new(Scripted::new("https://forge.example/api/v1")
        .ok("repos/Owner/alpha/issues/comments/18",r#"{"id":18,"body":"comment","user":{"login":"person"}}"#)
        .ok("repos/Owner/alpha/issues/12",&issue(12).to_string())
        .ok("repos/Owner/alpha/pulls/40",&json!({"number":40,"state":"open","head":{"sha":HEAD},"updated_at":DATE,"labels":[]}).to_string()))),
    )
}

fn issue(n: u64) -> Value {
    json!({"number":n,"title":"Build","body":"details","created_at":DATE,"updated_at":DATE,"state":"open",
    "labels":[{"id":8,"name":"ready"},{"id":1,"name":"unit:sample"}],"user":{"login":"tester"}})
}

fn signed(event: &str, mut payload: Value) -> Request {
    if payload.get("repository").is_none() {
        payload["repository"] = json!({"full_name":"Owner/alpha"});
    }
    let bytes = serde_json::to_vec(&payload).unwrap();
    let mut key = Hmac::<Sha256>::new_from_slice(b"fixture").unwrap();
    key.update(&bytes);
    Request::post("/hook")
        .header(EVENT, event)
        .header(SIGNATURE, hex::encode(key.finalize().into_bytes()))
        .body(Body::from(bytes))
        .unwrap()
}

fn contracts() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let files: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/examples.rs"));
    for (name, data) in files {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
    dir
}

/// A timeline as Forgejo 15 answers it: all of it for page zero or no page, a count of
/// the rows in the answer alone, no link, and `null` for none.
fn timeline_page(rows: &[Value], query: &str) -> crate::http::Reply {
    let field = |name: &str| {
        let value = query.split('&').find_map(|part| part.strip_prefix(name));
        value.map(|n| n.parse::<usize>().unwrap())
    };
    let rows = match field("page=").unwrap_or(0) {
        0 => rows,
        page => {
            let size = field("limit=").unwrap_or(30).min(50);
            rows.chunks(size).nth(page - 1).unwrap_or_default()
        }
    };
    let body = if rows.is_empty() {
        Value::Null
    } else {
        json!(rows)
    };
    crate::http::Reply::new(200, body.to_string())
        .with_header("x-total-count", rows.len().to_string())
}

/// Records of an issue that say nothing of a label, a reference or its state.
fn remarks(ids: std::ops::Range<u64>) -> Vec<Value> {
    ids.map(|id| json!({"id":id,"type":"comment","created_at":DATE}))
        .collect()
}

/// The pull requests that the examples of the two refresh requests ask for.
fn demo() -> Scripted {
    const API: &str = "https://forge.example/api/v1";
    const ASKED: &str = "a1f03c5b7d9e2f4a6b8c0d1e3f5a7b9c1d2e4f60";
    Scripted::handler(API, |req| {
        let path = req.url.strip_prefix(API).unwrap();
        let path = path.trim_start_matches("/repos/Owner/demo/");
        let push = |id: u64| {
            json!([{"type":"pull_push","id":id,"user":{"id":7},"created_at":DATE,
                "body":json!({"is_force_push":false,"commit_ids":[ASKED]}).to_string()}])
        };
        let pull = |n: u64| {
            json!({"number":n,"state":"open","title":"t","body":"","updated_at":DATE,"labels":[],
                "head":{"ref":"work","sha":ASKED},
                "base":{"ref":"main","sha":HEAD,"repo":{"full_name":"Owner/demo"}}})
        };
        let value = match path {
            "pulls/40" => pull(40),
            "pulls/41" => pull(41),
            // The two that the examples close are closed already.
            "issues/31" => json!({"number":31,"state":"closed","pull_request":null}),
            "issues/32" => json!({"number":32,"state":"closed","pull_request":null}),
            "/user" => json!({"id":7}),
            "/users/Owner" => json!({"id":8,"login":"Owner"}),
            // A Ready that is taken waits for the forge.
            "issues/12" => return Ok(crate::http::Reply::new(503, "")),
            _ if path.starts_with("issues/40/timeline") => push(81),
            _ if path.starts_with("issues/41/timeline") => push(87),
            _ => json!([]),
        };
        let count = value.as_array().map_or(0, Vec::len);
        let reply = crate::http::Reply::new(200, value.to_string());
        Ok(reply.with_header("x-total-count", count.to_string()))
    })
}

#[tokio::test(start_paused = true)]
async fn contracts_for_signed_facts_and_read() {
    let dir = contracts();
    let path = dir.path().join("unit.toml");
    std::fs::write(&path, include_str!("../../../unit.toml")).unwrap();
    // Its `after` is of another adaptor's search: `issues` has that one refused.
    let next = "forge/req.forge.find.v1.examples/ok/every-field.json";
    std::fs::remove_file(dir.path().join(next)).unwrap();
    // Nor has this adaptor's copy an issue: `issues::whole` reads one, in parts too.
    for name in ["words-every-field", "issue", "issue-next-part"] {
        let file = format!("forge/req.forge.find.v2.examples/ok/{name}.json");
        std::fs::remove_file(dir.path().join(file)).unwrap();
    }
    let copy = dir.path().join("copy");
    let bound = "bridge/doc.bridge.seat.v3.examples/ok/worker-running.json";
    let bound = std::fs::read(dir.path().join(bound)).unwrap();
    let bound = serde_json::from_slice(&bound).unwrap();
    let docs = Fixtures::new().doc("doc.bridge.seat.v3", "worker.impl.demo.12", bound);
    let docs = docs.key("doc.rules.v2", "rules");
    let roots = [dir.path().to_owned()];
    let prepare = |p: &mut hgl_ai_kit::testing::player::Player| p.fixtures = docs;
    let report = contract::service_with(&roots, &path, prepare, |hub| async move {
        // The `read` is of 2410, and the writes are on the other two.
        let board = writes::Board::shared(&[2385, 2392, 2410]);
        let repo = writes::repository("hgl-ai", &board);
        let mut ingress = fixture(hub.clone(), repo);
        let mut demo = provider(Arc::new(demo()));
        demo.repo = "demo".into();
        let service = Arc::get_mut(&mut ingress).unwrap();
        service.repos.insert("owner/demo".into(), demo);
        service.docs = risk::Documents::new(&service.repos, Figures::default(), None);
        service.rows = binding::rows(&["demo", "hgl-ai"]);
        let copied = service.repos.values().cloned().collect();
        service.find = find::Texts::new(copied, Some(copy), FindFigures::default(), None).public();
        service.repos.insert("owner/hgraph".into(), reads::hgraph());
        tokio::spawn(risk::work(ingress.clone(), risk::Kind::Risk));
        tokio::spawn(risk::work(ingress.clone(), risk::Kind::OwnerReview));
        Service::new(ROLE, "test", hub.clone())
            .boot(hub.clock().now(), None)
            .consume(&[
                ready::SUBJECT,
                tiers::SUBJECT,
                landings::SUBJECT,
                decisions::DECIDED,
                decisions::ANSWER,
                receipts::SUBJECT,
                receipts::BLOCKED,
                receipts::DONE,
            ])
            .ways(&["read"])
            .start(read::Reader(ingress))
            .await
    })
    .await;
    assert!(report.not_run.is_empty());
    // The examples in v2's form name no worker by its parts, so nothing says
    // who may send them. The v3 form, `first-issue-branch`, is taken.
    let v2 = ["override", "ready", "v3-no-authors"];
    assert_eq!(report.findings.len(), v2.len(), "{:#?}", report.findings);
    for (finding, name) in report.findings.iter().zip(v2) {
        let file = format!("evt.roles.ready.v1.examples/ok/{name}.json: Refused(");
        assert!(finding.contains(&file), "{finding}");
        assert!(
            finding.contains("seat_parts do not name impl-demo#"),
            "{finding}"
        );
    }
    assert!(!report.played.is_empty());

    let (bus, _) = MemoryHub::scripted();
    let ingress = receiver(&bus);
    let pull = json!({"number":40,"head":{"sha":HEAD},"updated_at":DATE,"labels":[]});
    let examples = [
        ("issues", json!({"action":"opened","issue":issue(12)})),
        (
            "issues",
            json!({"action":"label_updated","issue":issue(12)}),
        ),
        (
            "pull_request",
            json!({"action":"opened","pull_request":pull}),
        ),
        (
            "pull_request",
            json!({"action":"label_cleared","pull_request":pull}),
        ),
        (
            "issue_comment",
            json!({"action":"created","issue":issue(12),"comment":{"id":18,"body":"comment","user":{"login":"person"}}}),
        ),
        (
            "pull_request_approved",
            json!({"action":"reviewed","pull_request":pull,"sender":{"id":2,"login":"reviewer"},
                "review":{"type":"pull_request_review_approved","id":9,"commit_id":HEAD,"content":"approved"}}),
        ),
    ];
    for (header, payload) in &examples {
        for _ in 0..2 {
            delivery(&ingress, signed(header, payload.clone()))
                .await
                .unwrap();
        }
    }
    let messages = bus
        .stored()
        .into_iter()
        .map(|s| s.decode().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(messages.len(), examples.len() + 1);
    assert_eq!(bus.sent_calls().len(), messages.len());
    for m in &messages {
        let errors = contract::check(
            &[dir.path().to_owned()],
            &format!("{}.v1", m.env.kind),
            &m.to_json(),
        );
        assert!(errors.is_empty(), "{errors:?}");
    }
    assert_eq!(messages[1].body["names"], json!(["unit:sample", "ready"]));
    assert_eq!(messages[3].env.about.as_ref().unwrap().pr, Some(40));
    assert_eq!(messages[3].env.about.as_ref().unwrap().issue, None);
    assert_eq!(
        messages[2].body,
        json!({"kind":"review-threads","blocking":null})
    );
    assert_eq!(messages[5].body["body"], "comment");
    assert_eq!(messages[6].body["blocking"], Value::Null);
    assert_eq!(messages[6].body["body"], "approved");
}

#[tokio::test(start_paused = true)]
async fn restart_finishes_before_next_event_even_after_lost_receipt() {
    let opened = || signed("issues", json!({"action":"opened","issue":issue(12)}));
    let (control, _) = MemoryHub::scripted();
    delivery(&receiver(&control), opened()).await.unwrap();
    let id = control.stored()[0].decode().unwrap().env.id;
    for (key, after) in [
        ("evt.forge.issue".to_owned(), 0),
        (format!("doc.forge.seen.{id}"), 0),
        ("evt.forge.issue".to_owned(), 1),
        (record::key("alpha", 12), 1),
    ] {
        let (bus, _) = MemoryHub::scripted();
        bus.cut(&key, after);
        assert_eq!(
            delivery(&receiver(&bus), opened()).await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        let restarted = receiver(&bus);
        delivery(
            &restarted,
            signed("issues", json!({"action":"edited","issue":issue(12)})),
        )
        .await
        .unwrap();
        delivery(&restarted, opened()).await.unwrap();
        assert_eq!(bus.sent_calls().len(), 3);
        let kinds = bus
            .stored()
            .into_iter()
            .map(|m| m.decode().unwrap().body["kind"].clone())
            .collect::<Vec<_>>();
        assert_eq!(kinds, ["issue-opened", "issue-labelled", "issue-edited"]);
    }
}

#[tokio::test(start_paused = true)]
async fn catch_up_and_concurrent_delivery_share_one_record() {
    let (bus, _) = MemoryHub::scripted();
    let script = Arc::new(
        Scripted::new("https://forge.example/api/v1")
            .page(
                "repos/Owner/alpha/issues?state=open&limit=50",
                r#"[{"number":12}]"#,
                1,
                None,
            )
            .ok("repos/Owner/alpha/issues/12", &issue(12).to_string()),
    );
    let ingress = fixture(Arc::new(bus.connect(ROLE)), provider(script.clone()));
    ingress.reconcile().await.unwrap();
    let request = || {
        signed(
            "issues",
            json!({"action":"label_updated","issue":issue(12)}),
        )
    };
    let (a, b) = tokio::join!(delivery(&ingress, request()), delivery(&ingress, request()));
    a.unwrap();
    b.unwrap();
    assert!(script.all_authenticated());
    assert_eq!(bus.stored().len(), 2);
    assert_eq!(bus.sent_calls().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn foreign_or_ambiguous_facts_do_not_reach_the_hub() {
    let (bus, _) = MemoryHub::scripted();
    let ingress = receiver(&bus);
    let mut payload =
        json!({"action":"opened","issue":issue(12),"repository":{"full_name":"another/alpha"}});
    delivery(&ingress, signed("issues", payload.clone()))
        .await
        .unwrap();
    payload["repository"]["full_name"] = json!("owner/alpha");
    payload["number"] = json!(13);
    assert_eq!(
        delivery(&ingress, signed("issues", payload)).await,
        Err(StatusCode::BAD_REQUEST)
    );
    assert!(bus.stored().is_empty());
}

#[tokio::test(start_paused = true)]
async fn edit_hashes_whole_text_before_utf8_cut() {
    let (bus, _) = MemoryHub::scripted();
    let rows = ["é", "ê"].map(|suffix| {
        let mut data = issue(12);
        data["title"] = json!(format!("{}{suffix}", "a".repeat(1023)));
        data["body"] = json!(format!("{}{suffix}", "a".repeat(262143)));
        data
    });
    let ingress = fixture(
        Arc::new(bus.connect(ROLE)),
        provider(Arc::new(
            Scripted::new("https://forge.example/api/v1")
                .ok("repos/Owner/alpha/issues/12", &rows[0].to_string())
                .ok("repos/Owner/alpha/issues/12", &rows[1].to_string()),
        )),
    );
    for data in rows {
        delivery(
            &ingress,
            signed("issues", json!({"action":"edited","issue":data})),
        )
        .await
        .unwrap();
    }
    assert_eq!(bus.stored().len(), 2);
    let m = bus.stored()[0].decode().unwrap();
    assert_eq!(m.body["body"].as_str().unwrap().len(), 262143);
    assert_eq!(m.body["cut"], 262145);
    assert_eq!(m.body["title_cut"], 1025);
}

mod binding;
mod issues;
mod reads;
mod recovery;
mod risk_document;
mod words;
mod writes;
