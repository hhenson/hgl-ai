//! What the retained risk evidence rests on, changed after the question with no
//! webhook: the history of a label, the closing issues, and other repositories.
use super::*;

struct Setup<'a> {
    r: Repo<'a>,
    api: String,
    /// The task, in the pull request's repository.
    task: String,
    /// The `risk-high` label of that repository.
    label: Value,
}

async fn issue(forge: &Forge, api: &str) -> String {
    let ask = json!({"title": "an issue"});
    let made = forge
        .api("writer", "POST", &format!("{api}/issues"), ask)
        .await;
    made["number"].to_string()
}

async fn risk_high(forge: &Forge, api: &str) -> Value {
    let label = json!({"name": "risk-high", "color": "#ff0000"});
    let made = forge
        .api("owner", "POST", &format!("{api}/labels"), label)
        .await;
    made["id"].clone()
}

async fn add(forge: &Forge, api: &str, issue: &str, label: &Value) {
    let path = format!("{api}/issues/{issue}/labels");
    let body = json!({"labels": [label]});
    forge.api("owner", "POST", &path, body).await;
}

async fn setup<'a>(forge: &'a Forge, name: &str) -> Setup<'a> {
    let r = Repo::new(forge, name, false).await;
    let api = format!("repos/owner/{name}");
    let task = issue(forge, &api).await;
    let label = risk_high(forge, &api).await;
    Setup {
        r,
        api,
        task,
        label,
    }
}

/// A repository of the same forge, and an issue there that the pull request
/// closes.
async fn elsewhere(s: &Setup<'_>, name: &str) -> (String, String, Value) {
    let forge = s.r.forge;
    let made = json!({"name": name});
    forge.api("owner", "POST", "user/repos", made).await;
    let api = format!("repos/owner/{name}");
    // Its own writer may close an issue there.
    let path = format!("{api}/collaborators/writer");
    let write = json!({"permission": "write"});
    forge.api("owner", "PUT", &path, write).await;
    let there = issue(forge, &api).await;
    let label = risk_high(forge, &api).await;
    let text = json!({"body": format!("closes owner/{name}#{there}")});
    let path = format!("{}/pulls/1", s.api);
    forge.api("writer", "PATCH", &path, text).await;
    (api, there, label)
}

async fn comment(s: &Setup<'_>, text: &str) -> String {
    let path = format!("{}/issues/1/comments", s.api);
    let forge = s.r.forge;
    let made = forge
        .api("writer", "POST", &path, json!({"body": text}))
        .await;
    made["id"].to_string()
}

/// The attempt was made by the evidence from before a change that the hub does
/// not know. The change came first, so neither ref moves.
#[tokio::test]
async fn risk_that_changes_after_the_question_refuses_the_landing() {
    let forge = Forge::start().await;
    for change in [
        "removed",
        "closes",
        "edited",
        "elsewhere",
        "event",
        "event there",
    ] {
        let s = setup(&forge, &change.replace(" ", "-")).await;
        let r = &s.r;
        let other = issue(&forge, &s.api).await;
        let there = match change {
            "elsewhere" | "event there" => {
                let name = change.replace(' ', "-") + "-tools";
                Some(elsewhere(&s, &name).await)
            }
            _ => None,
        };
        let said = comment(&s, "nothing yet").await;
        // The question names only the task, as the lander does.
        let land = r.land_for(&s.task).await;
        let mark = r.mark_after(&r.mark, Some(land));
        r.arm("before");
        let mut push = Repo::spawn(&mut r.landing(&mark));
        r.reached("before", &mut push);
        let closes = format!("closes #{other}");
        match change {
            // The labels are as before. The owner did not clear this one.
            "removed" => {
                add(&forge, &s.api, &s.task, &s.label).await;
                let path = format!("{}/issues/{}/labels/{}", s.api, s.task, s.label);
                forge.api("writer", "DELETE", &path, Value::Null).await;
            }
            "closes" => _ = comment(&s, &closes).await,
            "edited" => {
                let path = format!("{}/issues/comments/{said}", s.api);
                let text = json!({"body": closes});
                forge.api("writer", "PATCH", &path, text).await;
            }
            // Nothing that the evidence reads: the rule names no kinds.
            "event" | "event there" => {
                let task = (&s.api, &s.task);
                let (api, issue) = there.as_ref().map_or(task, |(api, n, _)| (api, n));
                let path = format!("{api}/issues/{issue}");
                let title = json!({"title": "another title"});
                forge.api("owner", "PATCH", &path, title).await;
            }
            _ => {
                let (api, there, label) = there.as_ref().unwrap();
                add(&forge, api, there, label).await;
            }
        }
        r.open("before");
        assert!(!push.wait_with_output().unwrap().status.success());
        r.assert_unmoved(change);
        let why = r.refusals();
        assert!(why.contains("changed on the forge"), "{change}: {why}");
        // Asked again, it lands on what is there now.
        let mark = r.mark_after(&r.mark, Some(r.land_for(&s.task).await));
        ok(&mut r.landing(&mark));
        r.assert_landed(&mark);
    }
}

/// The other order: the landing was accepted, and the label follows it.
#[tokio::test]
async fn a_label_in_another_repository_waits_for_an_accepted_landing() {
    let forge = Forge::start().await;
    let s = setup(&forge, "first").await;
    let r = &s.r;
    let (api, there, label) = elsewhere(&s, "tools").await;
    let mark = r.mark_after(&r.mark, Some(r.land_for(&s.task).await));
    r.arm("held");
    let mut push = Repo::spawn(&mut r.landing(&mark));
    r.reached("held", &mut push);
    let mut db = Command::new("sqlite3");
    db.args(["-batch", "-init", "/dev/null"]);
    db.arg(forge.path("forge.db"));
    db.arg("INSERT INTO issue_label (issue_id, label_id) VALUES (1, 1);");
    assert!(text(&db.output().unwrap()).contains("locked"));
    r.open("held");
    ok_push(push);
    r.assert_landed(&mark);
    add(&forge, &api, &there, &label).await;
}

fn ok_push(push: Child) {
    let out = push.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
}

/// Each input alone. Another issue of the same repository is none.
#[tokio::test]
async fn each_input_of_the_risk_evidence_changes_the_digest() {
    let forge = Forge::start().await;
    let s = setup(&forge, "facts").await;
    let (api, there, label) = elsewhere(&s, "tools").await;
    add(&forge, &api, &there, &label).await;
    comment(&s, "one").await;
    let facts = || s.r.probe(Some(&s.task)).source.unwrap().facts;
    let sql = |text: &str| {
        let mut db = Command::new("sqlite3");
        db.args(["-batch", "-bail", "-init", "/dev/null"]);
        ok(db.arg(forge.path("forge.db")).arg(text))
    };
    let mut last = facts();
    assert_eq!(facts(), last);
    let history = "type = 7";
    let closing = "ref_action = 1";
    for (table, one, change) in [
        ("comment", history, "poster_id = 1"),
        ("comment", history, "original_author = 'someone'"),
        ("comment", history, "content = ''"),
        ("comment", history, "created_unix = created_unix + 1"),
        ("label", "name = 'risk-high'", "name = 'risk'"),
        ("comment", "type = 0", "content = 'two'"),
        ("comment", closing, "ref_action = 2"),
        ("comment", "ref_action = 2", "ref_action = 3"),
    ] {
        let count = sql(&format!("SELECT count(*) > 0 FROM {table} WHERE {one};"));
        assert_eq!(count, "1", "{table}: {one}");
        // The poster was the owner, whose ID is 1.
        let change = change.replace("poster_id = 1", "poster_id = 3");
        sql(&format!("UPDATE {table} SET {change} WHERE {one};"));
        let now = facts();
        assert_ne!(now, last, "{table}: {change}");
        last = now;
    }
    // The issue there is not closed by it any more.
    add(&forge, &api, &issue(&forge, &api).await, &label).await;
    assert_eq!(facts(), last);
}
