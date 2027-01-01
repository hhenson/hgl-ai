//! `req.forge.read`: a commit's statuses and the open issues with a label (hgl-ai#4345).
use super::*;
use crate::http::Reply as Page;
use hgl_ai_kit::{Answer, Clock, Draft, Message, Place, Reply, ScriptedClock, State};
use tokio::sync::Notify;

const API: &str = "https://forge.example/api/v1";
const COMMIT: &str = "89abcdef0123456789abcdef0123456789abcdef";
const AT: &str = "2026-12-24T06:55:00+01:00";
const OPEN: &str = "issues?state=open&type=issues&limit=50";
const LABELS: &str = "labels?limit=50";

fn own(path: &str) -> String {
    format!("repos/Owner/alpha/{path}")
}

fn status_page(page: usize) -> String {
    own(&format!("commits/{COMMIT}/status?limit=50&page={page}"))
}

fn commit_path() -> String {
    own(&format!(
        "git/commits/{COMMIT}?stat=false&verification=false&files=false"
    ))
}

fn row(context: &str, state: &str) -> Value {
    json!({"id":1,"context":context,"status":state,"creator":{"login":"windows-check"},
        "created_at":AT,"description":"3104 passed","target_url":"https://builds.example/1"})
}

fn shown(rows: &[Value]) -> String {
    json!({"sha":COMMIT,"statuses":rows}).to_string()
}

fn blocker(number: u64) -> Value {
    json!({"id":number + 1000,"number":number,"title":format!("Fault {number}"),"state":"open",
        "labels":[{"id":3,"name":"release-blocker"},{"id":4,"name":"P1"}],
        "pull_request":null,"updated_at":AT})
}

fn new() -> Scripted {
    Scripted::new(API)
}

fn list(script: Scripted, path: &str, rows: &[Value]) -> Scripted {
    script.page(&own(path), &json!(rows).to_string(), rows.len(), None)
}

/// The repository that the examples of the contract ask for.
pub(super) fn hgraph() -> ForgejoForge {
    let script = Scripted::handler(API, |req| {
        let path = req.url.strip_prefix(API).unwrap();
        let path = path.strip_prefix("/repos/Owner/hgraph/").unwrap();
        let rows = if path.starts_with("commits/") {
            shown(&[row("windows", "success")])
        } else {
            assert!(path.starts_with("issues?state=open"), "{path}");
            json!([blocker(812)]).to_string()
        };
        Ok(Page::new(200, rows).with_header("x-total-count", "1"))
    });
    let mut repo = provider(Arc::new(script));
    repo.repo = "hgraph".into();
    repo
}

async fn asked(script: &Arc<Scripted>, body: Value) -> Reply {
    let (bus, clock) = MemoryHub::scripted();
    let ingress = fixture(Arc::new(bus.connect(ROLE)), provider(script.clone()));
    let (env, body) = Draft::new(live::REQUEST, body).stamp("release", &clock);
    let place = Place::new("REQ", 1);
    let msg = Message { env, body, place };
    live::answer(&ingress, ingress.hub.as_ref(), &msg).await
}

fn of_commit() -> Value {
    json!({"op":"commit_statuses","repo":"alpha","commit":COMMIT})
}

fn of_label(label: &str) -> Value {
    json!({"op":"open_issues","repo":"alpha","label":label})
}

async fn value(script: Scripted, body: Value) -> Value {
    let reply = asked(&Arc::new(script), body).await;
    assert_eq!(reply.state, State::Done, "{:?}", reply.reason);
    let value = reply.value.unwrap();
    assert!(
        crate::schema::accepts("forge-read-result.v1", &value),
        "{value}"
    );
    value
}

async fn refused(script: Scripted, body: Value) -> String {
    let reply = asked(&Arc::new(script), body).await;
    assert_eq!(reply.state, State::Refused, "{:?}", reply.value);
    assert!(reply.value.is_none());
    reply.reason.unwrap()
}

#[tokio::test(start_paused = true)]
async fn the_statuses_of_every_page_are_given() {
    let mut second = row("later", "skipped");
    second["description"] = json!("");
    second["target_url"] = Value::Null;
    let script = new()
        .page(
            &status_page(1),
            &shown(&[row("windows", "success")]),
            2,
            None,
        )
        .page(&status_page(2), &shown(&[second]), 2, None);
    assert_eq!(
        value(script, of_commit()).await,
        json!({"repo":"alpha","as_of":"20261218T000000Z","commit":COMMIT,"statuses":[
            {"context":"windows","state":"success","by":"windows-check","at":"20261224T055500Z",
                "text":"3104 passed","url":"https://builds.example/1"},
            // The contract has no such state, so it is no pass.
            {"context":"later","state":"error","by":"windows-check","at":"20261224T055500Z"},
        ]})
    );
}

#[tokio::test(start_paused = true)]
async fn a_commit_without_statuses_is_told_from_one_that_is_not_there() {
    let none = || new().ok(&status_page(1), "{}");
    let there = none().ok(&commit_path(), &json!({ "sha": COMMIT }).to_string());
    let given = value(there, of_commit()).await;
    assert_eq!(given["statuses"], json!([]));
    let why = refused(none().status(&commit_path(), 404), of_commit()).await;
    assert!(why.contains("not in the repository"), "{why}");
    for script in [
        none().status(&commit_path(), 503),
        none().ok(&commit_path(), &json!({ "sha": HEAD }).to_string()),
    ] {
        refused(script, of_commit()).await;
    }
}

#[tokio::test(start_paused = true)]
async fn statuses_that_cannot_be_had_whole_are_refused() {
    let one = |row: Value| new().page(&status_page(1), &shown(&[row]), 1, None);
    let without = |field: &str| {
        let mut row = row("windows", "success");
        row[field] = Value::Null;
        one(row)
    };
    let first = shown(&[row("windows", "success")]);
    for script in [
        new().status(&status_page(1), 503),
        new().status(&status_page(1), 404),
        new()
            .page(&status_page(1), &first, 2, None)
            .status(&status_page(2), 503),
        new()
            .page(&status_page(1), &first, 2, None)
            .page(&status_page(2), "{}", 2, None),
        without("context"),
        without("status"),
        without("creator"),
        without("created_at"),
    ] {
        refused(script, of_commit()).await;
    }
}

#[tokio::test(start_paused = true)]
async fn the_issues_of_every_page_are_given_by_number() {
    // The forge gives the newest first.
    let all: Vec<Value> = (1..=51).rev().map(blocker).collect();
    let page = |rows: &[Value]| json!(rows).to_string();
    let second = format!("{OPEN}&page=2");
    let script = new().page(&own(OPEN), &page(&all[..50]), 51, None).page(
        &own(&second),
        &page(&all[50..]),
        51,
        None,
    );
    let given = value(script, of_label("release-blocker")).await;
    let numbers = given["issues"].as_array().unwrap().iter();
    let numbers: Vec<u64> = numbers.map(|i| i["issue"].as_u64().unwrap()).collect();
    assert_eq!(numbers, (1..=51).collect::<Vec<_>>());
    assert_eq!(
        given["issues"][0],
        json!({"issue":1,"title":"Fault 1","labels":["release-blocker","P1"],
            "updated_at":"20261224T055500Z"})
    );
    // The second page is away: the first alone is no answer.
    let script = new()
        .page(&own(OPEN), &page(&all[..50]), 51, None)
        .status(&own(&second), 503);
    refused(script, of_label("release-blocker")).await;
}

#[tokio::test(start_paused = true)]
async fn a_list_that_changes_is_read_once_more() {
    let body = json!([blocker(1)]).to_string();
    let second = own(&format!("{OPEN}&page=2"));
    let script = new()
        .page(&own(OPEN), &body, 2, None)
        .page(&second, "[]", 1, None)
        .page(&own(OPEN), &body, 1, None);
    let given = value(script, of_label("release-blocker")).await;
    assert_eq!(given["issues"].as_array().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn no_issue_is_said_only_of_a_label_that_is_there() {
    let label = |name: &str| json!({"id":name.len(),"name":name});
    let none = || list(new(), OPEN, &[]);
    let script = list(none(), LABELS, &[label("P1"), label("release-blocker")]);
    let given = value(script, of_label("release-blocker")).await;
    assert_eq!(given["issues"], json!([]));

    // The name is compared exactly, and a pull request is no issue.
    let mut other = blocker(7);
    other["labels"] = json!([label("Release-Blocker")]);
    let mut pull = blocker(8);
    pull["pull_request"] = json!({});
    let every = list(new(), OPEN, &[pull, other]);
    let script = list(every, LABELS, &[label("Release-Blocker")]);
    let why = refused(script, of_label("release-blocker")).await;
    assert!(why.contains("no label"), "{why}");

    let away = none().status(&own(LABELS), 503);
    refused(away, of_label("release-blocker")).await;
}

#[tokio::test(start_paused = true)]
async fn issues_that_cannot_be_read_are_refused() {
    for status in [401, 404, 429, 503] {
        let script = new().status(&own(OPEN), status);
        let why = refused(script, of_label("release-blocker")).await;
        assert!(!why.contains("secret-in-body"), "{why}");
    }
    for (field, bad) in [
        ("labels", Value::Null),
        ("labels", json!([{"id":3}])),
        ("number", json!(0)),
        ("title", Value::Null),
        ("state", json!("closed")),
        ("updated_at", json!("today")),
    ] {
        let mut row = blocker(1);
        row[field] = bad;
        let script = list(new(), OPEN, &[row]);
        refused(script, of_label("release-blocker")).await;
    }
    let mut long = blocker(1);
    long["title"] = json!("x".repeat(hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES));
    let script = list(new(), OPEN, &[long]);
    let why = refused(script, of_label("release-blocker")).await;
    assert!(why.contains("too large"), "{why}");
}

// The forge's own filter wants both of two labels with one name, and splits one at a comma.
#[tokio::test(start_paused = true)]
async fn an_issue_with_either_of_two_labels_of_one_name_is_found() {
    let label = |id: u64, name: &str| json!({"id":id,"name":name});
    let mut rows = [blocker(6), blocker(5), blocker(4)];
    rows[0]["labels"] = json!([label(3, "release-blocker")]);
    rows[1]["labels"] = json!([label(9, "release-blocker")]);
    rows[2]["labels"] = json!([label(10, "x,y")]);
    let script = Arc::new(list(new(), OPEN, &rows));
    for (name, expected) in [("release-blocker", vec![5, 6]), ("x,y", vec![4])] {
        let given = asked(&script, of_label(name)).await.value.unwrap();
        let numbers = given["issues"].as_array().unwrap().iter();
        let numbers: Vec<u64> = numbers.map(|i| i["issue"].as_u64().unwrap()).collect();
        assert_eq!(numbers, expected, "{name}");
    }
    assert!(script.calls().iter().all(|url| !url.contains("labels")));
}

#[tokio::test(start_paused = true)]
async fn what_the_contract_or_the_settings_do_not_have_is_refused_unread() {
    let script = Arc::new(new());
    for body in [
        json!({"op":"open_issues","repo":"other","label":"release-blocker"}),
        json!({"op":"open_issues","repo":"alpha"}),
        json!({"op":"commit_statuses","repo":"alpha","commit":"main"}),
        json!({"op":"pull_requests","repo":"alpha"}),
    ] {
        assert_eq!(asked(&script, body).await.state, State::Refused);
    }
    assert!(script.calls().is_empty());
}

// The schema takes these: it does not forbid the field of the other read (hgl-ai#5201).
#[tokio::test(start_paused = true)]
async fn a_read_with_the_field_of_the_other_is_refused_unread() {
    let script = Arc::new(new());
    for (mut body, field, text) in [
        (of_commit(), "label", "release-blocker"),
        (of_label("release-blocker"), "commit", COMMIT),
    ] {
        body[field] = json!(text);
        assert!(crate::schema::accepts("req.forge.read.v1", &body), "{body}");
        let reply = asked(&script, body).await;
        assert_eq!(reply.state, State::Refused);
        let why = reply.reason.unwrap();
        assert!(why.contains(field), "{why}");
    }
    assert!(script.calls().is_empty());
}

/// A forge that takes a request and never answers.
struct Silent(Arc<Notify>);

impl Transport for Silent {
    fn send<'a>(
        &'a self,
        _: crate::http::Request<'a>,
    ) -> crate::http::Boxed<'a, crate::Result<Page>> {
        self.0.notify_one();
        Box::pin(std::future::pending())
    }

    fn send_create<'a>(
        &'a self,
        _: crate::http::Request<'a>,
    ) -> crate::http::Boxed<'a, crate::Result<Page>> {
        Box::pin(std::future::pending())
    }
}

/// Ask over the hub, as the operator.
fn sent(
    bus: &MemoryHub,
    clock: &ScriptedClock,
    draft: Draft,
    minutes: i64,
) -> tokio::task::JoinHandle<Answer> {
    let hub = bus.connect("operator");
    let until = clock.now() + chrono::Duration::minutes(minutes);
    tokio::spawn(async move { hub.request(draft, until).await.unwrap() })
}

#[tokio::test(start_paused = true)]
async fn a_forge_that_does_not_answer_holds_no_other_request_and_gives_no_list() {
    let (bus, clock) = MemoryHub::scripted();
    bus.only(live::REQUEST, &["operator"]);
    bus.only("req.forge.health", &["operator"]);
    let begun = Arc::new(Notify::new());
    let mut repo = provider(Arc::new(new()));
    repo.transport = Arc::new(Silent(begun.clone()));
    let ingress = fixture(Arc::new(bus.connect(ROLE)), repo);
    let work = tokio::spawn(later::work(ingress.clone()));
    let hub = Arc::new(later::LaterHub::new(ingress.clone()));
    let running = Service::new(ROLE, "test", hub)
        .boot(clock.now(), None)
        .started(clock.now())
        .start(read::Reader(ingress.clone()))
        .await
        .unwrap();
    let draft = Draft::new(live::REQUEST, of_label("release-blocker"));
    let read = sent(&bus, &clock, draft, 5);
    begun.notified().await;
    let health = Draft::new("req.forge.health", json!({}));
    match sent(&bus, &clock, health, 5).await.unwrap() {
        Answer::Reply(reply) => assert_eq!(reply.body["state"], "done"),
        other => panic!("{other:?}"),
    }
    assert!(!read.is_finished());
    running.stop().await.unwrap();
    work.abort();
    read.abort();

    // At the end of its time it is refused, and not answered with an empty list.
    let (mut env, body) =
        Draft::new(live::REQUEST, of_label("release-blocker")).stamp("release", &clock);
    env.until = Some(clock.now() + chrono::Duration::minutes(5));
    let place = Place::new("REQ", 9);
    let msg = Message { env, body, place };
    let hub = ingress.hub.clone();
    let asking = live::answer(&ingress, hub.as_ref(), &msg);
    let over = async {
        begun.notified().await;
        clock.advance(chrono::Duration::minutes(5));
    };
    let (reply, ()) = tokio::join!(asking, over);
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("in time"));
    assert!(reply.value.is_none());
}
