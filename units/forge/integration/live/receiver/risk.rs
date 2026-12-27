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
        let mut push = r.spawn("push", &mut r.landing(&mark));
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
        r.open("before", &push);
        assert!(
            !r.wait_output("push wait_with_output", push)
                .status
                .success()
        );
        r.assert_unmoved(change);
        let why = r.refusals();
        assert!(why.contains("changed on the forge"), "{change}: {why}");
        // Asked again, it lands on what is there now.
        let mark = r.mark_after(&r.mark, Some(r.land_for(&s.task).await));
        r.ok(&mut r.landing(&mark));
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
    let mut push = r.spawn("push", &mut r.landing(&mark));
    r.reached("held", &mut push);
    let mut db = Command::new("sqlite3");
    db.args(["-batch", "-init", "/dev/null"]);
    db.arg(forge.path("forge.db"));
    db.arg("INSERT INTO issue_label (issue_id, label_id) VALUES (1, 1);");
    assert!(text(&r.output(&mut db)).contains("locked"));
    r.open("held", &push);
    ok_push(r, push);
    r.assert_landed(&mark);
    add(&forge, &api, &there, &label).await;
}

fn ok_push(r: &Repo<'_>, push: Child) {
    let out = r.wait_output("push wait_with_output", push);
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
        s.r.ok(db.arg(forge.path("forge.db")).arg(text))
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

/// The task as the adaptor saves it for the pull request, so that the evidence has it.
async fn bind(s: &Setup<'_>) {
    let hub = s.r.forge.hub.connect("forge", Arc::new(UtcClock)).await;
    let task: u64 = s.task.parse().unwrap();
    let key = <Sha256 as sha2::Digest>::digest(json!([s.r.name, task]).to_string());
    let intent = json!({"repository": format!("owner/{}", s.r.name), "issue": task,
        "branch": "task", "base": "main", "writer_id": 3, "marker": "m", "pr": 1});
    let key = format!("doc.forge.binding.{}", hex::encode(key));
    hub.unwrap().doc_create(&key, intent).await.unwrap();
}

/// The adaptor on this forge and this hub. No webhook tells it anything.
fn adaptor(s: &Setup<'_>) -> tokio::process::Child {
    let forge = s.r.forge;
    let private = |name: &str, text: &str| {
        let path = forge.path(name);
        write(&path, text, 0o600);
        path
    };
    let token = &forge.tokens.iter().find(|t| t.0 == "owner").unwrap().1;
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let hook = format!("http://{}/hook", free.local_addr().unwrap());
    drop(free);
    let settings = json!({"forge": {
        "hub": {"url": forge.hub.url(),
            "credential": private("forge.key", &forge.hub.credential("forge").render())},
        "url": hook, "api_base": format!("http://{}/api/v1", forge.at), "owner": "owner",
        "repositories": [s.r.name], "main_branch": "main", "review_bot": "advisory",
        "events": ["issues"], "token_file": private("forge.token", token),
        "secret_file": private("forge.secret", "fixture signing key"),
    }});
    let file = private("host.toml", &toml::to_string(&settings).unwrap());
    tokio::process::Command::new(program())
        .env("HGL_AI_HOST_FILE", file)
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// The lander asks the adaptor, and has the document that the answer names.
async fn evidence(s: &Setup<'_>) -> Value {
    let lander = s.r.forge.hub.connect("lander", Arc::new(UtcClock)).await;
    let lander = lander.unwrap();
    let ask = Draft::new("req.forge.refresh-risk", json!({"visit": {"by": "opened"}})).about(
        hgl_ai_kit::About {
            repo: Some(s.r.name.clone()),
            pr: Some(1),
            head: Some(s.r.head.clone()),
            ..Default::default()
        },
    );
    let until = lander.clock().now() + chrono::Duration::minutes(5);
    let hgl_ai_kit::Answer::Reply(reply) = lander.request(ask, until).await.unwrap() else {
        panic!("no answer");
    };
    assert_eq!(reply.body["state"], "done", "{}", reply.body);
    let name = format!("doc.forge.risk.{}.1", s.r.name);
    let doc = lander.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(reply.body["value"]["revision"], doc.revision.0);
    doc.value["read"].clone()
}

/// Where the adaptor, the lander and the receiver meet: the adaptor reads the API and the
/// receiver the database of one forge, and both name the same subjects.
#[tokio::test]
async fn the_adaptor_and_the_receiver_find_the_same_subjects() {
    let forge = Forge::start().await;
    let s = setup(&forge, "evidence").await;
    let other = issue(&forge, &s.api).await;
    let named = issue(&forge, &s.api).await;
    let (api, there, label) = elsewhere(&s, "tools").await;
    add(&forge, &api, &there, &label).await;
    comment(&s, &format!("closes #{other}")).await;
    // A reference that closes nothing.
    comment(&s, &format!("see #{named}")).await;
    // The history of the task's label begins on the second page of 50.
    let path = format!("{}/issues/{}", s.api, s.task);
    for n in 0..55 {
        let text = json!({"body": format!("note {n}")});
        let path = format!("{path}/comments");
        forge.api("writer", "POST", &path, text).await;
    }
    add(&forge, &s.api, &s.task, &s.label).await;
    let label = format!("{path}/labels/{}", s.label);
    forge.api("owner", "DELETE", &label, Value::Null).await;
    bind(&s).await;

    let mut child = adaptor(&s);
    let read = tokio::select! {
        status = child.wait() => panic!("the adaptor exited {status:?}"),
        read = evidence(&s) => read,
    };
    child.kill().await.unwrap();

    assert_eq!(read["closing"]["state"], "known", "{read:#}");
    assert_eq!(read["task"]["to"]["number"].to_string(), s.task);
    let subjects = read["subjects"].as_array().unwrap();
    let id = |s: &Value| format!("{}#{}", s["full_repo"].as_str().unwrap(), s["number"]);
    let sql = |text: &str| {
        let mut db = Command::new("sqlite3");
        db.args(["-batch", "-bail", "-readonly", "-init", "/dev/null"]);
        s.r.ok(db.arg(forge.path("forge.db")).arg(text))
    };
    // The pull request, the task and what the forge's own record says that it closes.
    let mut wanted = sql(
        "SELECT DISTINCT u.lower_name || '/' || r.lower_name || '#' || i.\"index\" \
         FROM comment c JOIN issue i ON i.id = c.issue_id JOIN repository r ON r.id = i.repo_id \
         JOIN user u ON u.id = r.owner_id WHERE c.ref_action IN (1, 2);",
    )
    .lines()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    let closing = [
        format!("owner/evidence#{other}"),
        format!("owner/tools#{there}"),
    ];
    for issue in &closing {
        assert!(wanted.contains(issue), "{issue}: {wanted:?}");
    }
    wanted.extend(["1", s.task.as_str()].map(|n| format!("owner/evidence#{n}")));
    wanted.sort();
    let mut found = subjects.iter().map(id).collect::<Vec<_>>();
    found.sort();
    assert_eq!(found, wanted);

    // The histories are whole, the paged one too, as far as the receiver's.
    for subject in subjects {
        let history = &subject["transitions"];
        assert_eq!(history["state"], "known", "{subject:#}");
        let (full, n) = (&subject["full_repo"], &subject["number"]);
        let name = full.as_str().unwrap().strip_prefix("owner/").unwrap();
        let last = sql(&format!(
            "SELECT coalesce(max(c.id), 0) FROM issue i JOIN repository r ON r.id = i.repo_id \
             LEFT JOIN comment c ON c.issue_id = i.id \
             WHERE r.lower_name = '{name}' AND i.\"index\" = {n};"
        ));
        assert_eq!(history["last"].to_string(), last, "{subject:#}");
    }
    let label_of = |who: &str| {
        let subject = subjects.iter().find(|s| id(s) == who).unwrap();
        let latest = subject["transitions"]["latest"].as_array().unwrap();
        assert_eq!(latest.len(), 1, "{subject:#}");
        assert_eq!(latest[0]["label"], "risk-high");
        assert_eq!(latest[0]["actor"]["owner"], true);
        (
            subject["labels"]["names"].clone(),
            latest[0]["action"].clone(),
        )
    };
    let task = format!("owner/evidence#{}", s.task);
    assert_eq!(label_of(&task), (json!([]), json!("removed")));
    assert_eq!(
        label_of(&closing[1]),
        (json!(["risk-high"]), json!("added"))
    );

    // The lander names only the task. The adaptor's subjects add nothing to that digest.
    let facts = |issues: &str| s.r.probe(Some(issues)).source.unwrap().facts;
    let all = format!("{},{other}", s.task);
    assert_eq!(facts(&all), facts(&s.task));
    assert_ne!(facts(&format!("{},{named}", s.task)), facts(&s.task));
}
