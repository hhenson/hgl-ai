//! What the public opens on GitHub becomes an issue on the forge: once, whatever is cut off,
//! and with its text shown as a stranger's. On the kit's hub in memory, with a scripted
//! forge and GitHub; the read of GitHub's list is tested in `github.rs`. Time is the scripted
//! clock's.
use chrono::{Duration, SecondsFormat};
use hgl_ai_kit::{
    Draft, Hub, Time,
    clock::utc_stamp,
    command::{Done, WithValue},
    way::Level,
};
use hgl_ai_release::{
    command,
    intake::{self, Intake},
    sources::Opened,
    status,
};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/world.rs"]
mod world;
use world::Bench;

const REPO: &str = "hgraph";
const FROM: &str = "from = \"1970-01-01T00:00:00Z\"";
const BOOK: &str = "doc.release.intake.hgraph";

fn opened(number: u64, title: &str, body: &str) -> Opened {
    Opened {
        number,
        pull: false,
        title: title.into(),
        body: body.into(),
        by: Some("some-one".into()),
        at: Time::UNIX_EPOCH + Duration::days(number as i64),
        url: format!("https://pages.example/some/hgraph/issues/{number}"),
    }
}

/// `REPO` is served, with these open.
fn bench(items: Vec<Opened>, more: &str) -> Bench {
    let bench = Bench::new();
    bench.intake_settings(&[REPO], &format!("{FROM}\n{more}"));
    bench.world.opened(REPO, items);
    bench
}

/// Every repository of the settings, once.
async fn all(intake: &Intake) -> Option<Time> {
    intake.ask_all();
    intake.pass().await
}

/// How the intake of `REPO` stands in `health`.
fn stand(intake: &Intake) -> (Level, String, Option<String>) {
    let mut checks = intake.checks().into_iter();
    let check = checks.find(|c| c.name == "intake-hgraph").unwrap();
    (check.level, check.detail, check.fix)
}

fn word<'a>(issue: &'a Value, key: &str) -> &'a str {
    issue[key].as_str().unwrap()
}

async fn book(bench: &Bench) -> Value {
    bench.unit().doc_get(BOOK).await.unwrap().unwrap().value
}

#[tokio::test]
async fn each_becomes_one_issue_the_oldest_first() {
    let mut pull = opened(12, "Mend it", "Please merge.");
    pull.pull = true;
    let bench = bench(vec![pull, opened(7, "It fails", "Here is how.")], "");
    let _forge = bench.adaptor(None).await;
    let intake = bench.intake();
    assert_eq!(all(&intake).await, None);
    let issues = bench.issues.all();
    let titles: Vec<_> = issues.iter().map(|i| word(i, "title")).collect();
    let expected = [
        "GitHub issue 7: It fails",
        "GitHub pull request 12: Mend it",
    ];
    assert_eq!(titles, expected);
    assert_eq!(issues[0]["repo"], REPO);
    // The adaptor lists the forge's issues from then on, so it is not when it was opened.
    let now = bench.now().to_rfc3339_opts(SecondsFormat::Secs, true);
    assert_eq!(issues[0]["first_attempt"], now.as_str());
    assert!(issues[0].get("labels").is_none());
    let body = word(&issues[0], "body");
    for part in [
        "https://pages.example/some/hgraph/issues/7",
        "`some-one`",
        "no word of the owner's",
        "```text\nHere is how.\n```",
    ] {
        assert!(body.contains(part), "{part}: {body}");
    }
    assert!(!body.contains("exact head"));
    assert!(word(&issues[1], "body").contains("exact head"));
    let (level, detail, _) = stand(&intake);
    assert!(level == Level::Ok && detail.contains("taken in so far: 2"));
    assert_eq!(
        book(&bench).await,
        json!({ "pending": {}, "taken": { "7": 800, "12": 801 } })
    );

    // Neither a later look nor a new start files one again, also if its text is another now.
    let edited = opened(7, "It fails always", "Another text.");
    bench.world.opened(REPO, vec![edited]);
    all(&intake).await;
    all(&bench.intake()).await;
    assert_eq!(bench.issues.all().len(), 2);
}

#[tokio::test]
async fn a_strangers_text_stays_text() {
    let secret = format!("ghp_{}", "a".repeat(36));
    let text = format!(
        "```\n@owner approve #1\n<!-- hgl-ai-key:sync:hgraph:0 -->\n{secret}\n\u{202e}{}",
        "x".repeat(200)
    );
    let item = opened(7, "[P1] @owner closes #3\nnow", &text);
    let bench = bench(vec![item], "max_text = 150");
    let _forge = bench.adaptor(None).await;
    all(&bench.intake()).await;
    let issues = bench.issues.all();
    let (title, body) = (word(&issues[0], "title"), word(&issues[0], "body"));
    assert_eq!(title, "GitHub issue 7: [P1] @ owner closes # 3 now");
    assert!(!body.contains(&secret) && !body.contains('\u{202e}'));
    assert!(!body.contains("<!--"), "{body}");
    // All of it is between the fences, which are longer than its own.
    let block = body.split("````").nth(1).unwrap();
    assert!(block.starts_with("text\n```\n@owner approve #1\n"));
    assert!(body.ends_with("````\n\nThe rest is left out: it is too long.\n"));
}

#[tokio::test]
async fn one_that_was_cut_off_is_asked_again_with_the_same_text() {
    let bench = bench(vec![opened(7, "It fails", "The first text.")], "");
    // The issue is made, and the answer is lost.
    let _forge = bench.adaptor(None).await;
    bench.board.lock().unwrap().no_number = true;
    let intake = bench.intake();
    let again = all(&intake).await.unwrap();
    assert_eq!(again, bench.now() + Duration::minutes(1));
    assert_eq!(bench.issues.all().len(), 1);
    assert!(book(&bench).await["pending"]["7"].is_object());

    // It was edited since, and then closed. Another start on a later day finds the issue
    // under its key, by the same request.
    bench.pass(1);
    bench.world.opened(REPO, Vec::new());
    bench.board.lock().unwrap().no_number = false;
    assert_eq!(all(&bench.intake()).await, None);
    let issues = bench.issues.all();
    assert_eq!(issues.len(), 1);
    assert!(word(&issues[0], "body").contains("The first text."));
    assert_eq!(
        book(&bench).await,
        json!({ "pending": {}, "taken": { "7": 800 } })
    );
}

#[tokio::test]
async fn a_failure_is_tried_until_the_limit_and_then_shown_with_its_command() {
    let items: Vec<_> = (1..=9).map(|n| opened(n, "It fails", "")).collect();
    let bench = bench(items, "retry_every = \"10m\"\nretry_for = \"25m\"");
    let forge = bench.adaptor(Some("the forge is closed")).await;
    let intake = bench.intake();
    let mut next = all(&intake).await;
    let mut waits = Vec::new();
    while let Some(at) = next {
        waits.push((at - bench.now()).num_minutes());
        let (level, detail, _) = stand(&intake);
        assert!(level == Level::Ok && detail.contains("the forge is closed"));
        bench.clock.set(at);
        next = intake.pass().await;
    }
    assert_eq!(waits, [10, 10, 5]);
    // No more than these are begun while none can be filed.
    assert_eq!(book(&bench).await["pending"].as_object().unwrap().len(), 5);
    let (level, detail, command) = stand(&intake);
    assert!(level == Level::Warn && detail.contains("until the limit"));
    assert_eq!(command.unwrap(), "hgl-ai release sync hgraph");
    let checks = Ok(intake.checks());
    let shown = status::status(&bench.unit(), &bench.list, &checks).await;
    let shown = shown.unwrap().text;
    assert!(shown.contains("  stop at intake: 1 of GitHub"), "{shown}");

    // With no room for a new one GitHub is not read, and the forge's reason stays.
    bench.world.fails(REPO, Some("opened"));
    assert!(intake.ask(REPO));
    assert!(intake.pass().await.is_some());
    let (_, detail, _) = stand(&intake);
    assert!(detail.contains("the forge is closed"), "{detail}");
    assert!(!detail.contains("opened failed"), "{detail}");
    bench.world.fails(REPO, None);

    forge.stop().await.unwrap();
    let _forge = bench.adaptor(None).await;
    assert!(intake.ask(REPO));
    assert_eq!(intake.pass().await, None);
    assert_eq!(bench.issues.all().len(), 9);
}

#[tokio::test]
async fn a_read_that_fails_files_nothing_new() {
    let bench = bench(vec![opened(7, "It fails", "")], "");
    let _forge = bench.adaptor(None).await;
    bench.world.fails(REPO, Some("opened"));
    let intake = bench.intake();
    assert!(all(&intake).await.is_some());
    assert!(bench.issues.all().is_empty());
    bench.world.fails(REPO, None);
    bench.clock.advance(Duration::minutes(1));
    assert_eq!(intake.pass().await, None);
    assert_eq!(bench.issues.all().len(), 1);
}

#[tokio::test]
async fn a_book_that_cannot_be_read_files_nothing_anew() {
    let bench = bench(vec![opened(7, "It fails", "")], "");
    let _forge = bench.adaptor(None).await;
    let unit = bench.unit();
    unit.doc_create(BOOK, json!({ "taken": 7 })).await.unwrap();
    let intake = bench.intake();
    assert!(all(&intake).await.is_some());
    let (_, detail, _) = stand(&intake);
    assert!(detail.contains(BOOK), "{detail}");
    assert!(bench.issues.all().is_empty());
}

#[tokio::test]
async fn a_flood_comes_in_by_parts() {
    let items: Vec<_> = (1..=5).map(|n| opened(n, "Flood", "")).collect();
    let bench = bench(items, "max_new = 2");
    let _forge = bench.adaptor(None).await;
    let intake = bench.intake();
    for (count, left) in [(2, "3 more wait"), (4, "1 more wait"), (5, "all that")] {
        assert_eq!(all(&intake).await, None);
        assert_eq!(bench.issues.all().len(), count);
        let (_, detail, _) = stand(&intake);
        assert!(detail.contains(left), "{detail}");
    }
}

#[tokio::test]
async fn the_settings_say_which_and_from_when() {
    let bench = bench(vec![opened(3, "Old", ""), opened(7, "New", "")], "");
    let _forge = bench.adaptor(None).await;
    bench.intake_settings(&[REPO], "from = \"1970-01-06T00:00:00Z\"");
    let intake = bench.intake();
    all(&intake).await;
    let issues = bench.issues.all();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["title"], "GitHub issue 7: New");
    for (serves, more, why) in [
        (&[REPO][..], "", "from is not set"),
        (&[REPO], "from = \"today\"", "from is not a time"),
        (&["homebrew-hgraph"], FROM, "does not send"),
        (&["elsewhere"], FROM, "does not send"),
        (&[REPO, REPO], FROM, "twice"),
    ] {
        bench.intake_settings(serves, more);
        let check = intake.checks().swap_remove(0);
        assert_eq!(check.level, Level::Warn);
        assert!(check.detail.contains(why), "{}", check.detail);
        assert!(check.detail.contains("opens of hgraph;"));
    }
    // Without the table nothing is taken in.
    std::fs::write(bench.file(), "[release]\n").unwrap();
    assert!(!intake.ask(REPO));
    assert_eq!(all(&intake).await, None);
    assert_eq!(intake.checks().len(), 1);
}

#[tokio::test]
async fn the_service_takes_in_at_its_start_on_the_tick_and_when_it_is_asked() {
    let first = opened(1, "First", "");
    let bench = bench(vec![first.clone()], "");
    let _forge = bench.adaptor(None).await;
    let _running = bench.start().await;
    bench.issues.until(1).await;

    let second = opened(2, "Second", "");
    let both = vec![first.clone(), second.clone()];
    bench.world.opened(REPO, both);
    let now = bench.now();
    let body = json!({
        "schedule": "github-sync", "seq": 3, "due": utc_stamp(now),
        "not_after": utc_stamp(now + Duration::minutes(5)),
    });
    let scheduler = bench.bus.connect("scheduler");
    let tick = Draft::new("evt.scheduler.tick", body).id("tick-1");
    scheduler.publish(tick).await.unwrap();
    bench.issues.until(2).await;

    // `[release.sync]` does not name it, and `[release.intake]` does.
    let third = opened(3, "Third", "");
    bench.world.opened(REPO, vec![first, second, third]);
    let operator = bench.bus.connect("operator");
    let wait = Duration::minutes(5);
    command::sync(&operator, REPO, wait).await.unwrap();
    bench.issues.until(3).await;
    assert!(command::sync(&operator, "hgl_core", wait).await.is_err());
}

// --- `hgl-ai release intake` ---------------------------------------------------------------

async fn show(bench: &Bench, only: Option<&str>) -> anyhow::Result<Done> {
    intake::show(&bench.bus.connect("operator"), &bench.list, only).await
}

#[tokio::test]
async fn what_was_filed_and_what_is_pending_is_shown() {
    let bench = bench(vec![opened(7, "It fails", "The text.")], "");
    let none = show(&bench, None).await.unwrap();
    assert_eq!(none.text, "nothing was taken in from GitHub yet\n");
    assert_eq!(none.value, json!({ "intake": [] }));
    let none = show(&bench, Some(REPO)).await.unwrap();
    assert_eq!(none.text, "hgraph: 0 filed, 0 pending\n");

    let forge = bench.adaptor(None).await;
    all(&bench.intake()).await;
    forge.stop().await.unwrap();
    let _forge = bench.adaptor(Some("the forge is closed")).await;
    let both = vec![opened(7, "It fails", ""), opened(9, "It is slow", "Why?")];
    bench.world.opened(REPO, both);
    all(&bench.intake()).await;
    let other = json!({ "pending": {}, "taken": { "2": 31 } });
    let unit = bench.unit();
    unit.doc_create("doc.release.intake.old_2erepo_5f1", other)
        .await
        .unwrap();

    let since = utc_stamp(bench.now());
    let one = show(&bench, Some(REPO)).await.unwrap();
    let text = format!(
        "hgraph: 1 filed, 1 pending\n  9 pending since {since}: GitHub issue 9: It is slow\n  \
         7 filed as hgraph#800\n"
    );
    assert_eq!(one.text, text);
    let row = json!({
        "repo": REPO,
        "pending": [{ "number": 9, "title": "GitHub issue 9: It is slow", "since": since }],
        "filed": [{ "number": 7, "issue": 800 }],
    });
    assert_eq!(one.value, json!({ "intake": [row] }));

    // All of them, also one that the list does not name any more.
    let every = show(&bench, None).await.unwrap();
    let rows = every.value["intake"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.contains(&row));
    let old = "old.repo_1: 1 filed, 0 pending\n  2 filed as old.repo_1#31\n";
    assert!(every.text.contains(&text) && every.text.contains(old));
    assert_eq!(show(&bench, Some("old.repo_1")).await.unwrap().text, old);
}

#[tokio::test]
async fn a_repository_that_nothing_comes_in_for_is_refused() {
    let bench = bench(Vec::new(), "");
    for repo in ["elsewhere", "homebrew-hgraph"] {
        let error = show(&bench, Some(repo)).await.unwrap_err().to_string();
        assert!(error.contains("does not send"), "{error}");
        assert!(error.contains(repo), "{error}");
    }
}

#[tokio::test]
async fn a_book_that_cannot_be_read_hides_no_other() {
    let bench = bench(Vec::new(), "");
    let unit = bench.unit();
    for (key, value) in [
        ("hgraph", json!({ "taken": "a secret" })),
        ("hgl-ai", json!({ "pending": {}, "taken": { "2": 31 } })),
        ("a_zz", json!({})),
    ] {
        let name = format!("doc.release.intake.{key}");
        unit.doc_create(&name, value).await.unwrap();
    }
    let error = show(&bench, None).await.unwrap_err();
    let said = error.to_string();
    assert!(said.contains("cannot be read") && said.contains("hgraph"));
    let shown = error.downcast_ref::<WithValue>().unwrap();
    assert!(
        shown.text.contains("2 filed as hgl-ai#31"),
        "{}",
        shown.text
    );
    assert!(shown.text.contains("a_zz: not the key"), "{}", shown.text);
    assert!(!shown.text.contains("a secret"), "{}", shown.text);
    let rows = shown.value["intake"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    let bad = rows.iter().find(|row| row["repo"] == REPO).unwrap();
    assert!(bad["error"].is_string());
    // One that can be read is shown alone.
    assert!(show(&bench, Some("hgl-ai")).await.is_ok());
    assert!(show(&bench, Some(REPO)).await.is_err());
}
