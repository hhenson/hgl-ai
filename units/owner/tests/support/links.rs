//! Links to issues, and bare numbers, on the hub in memory.

use hgl_ai_owner::since::{Start, since};

use super::*;

const FORGE: &str = "https://forge.example/team";
const LINK: &str = "[demo#12](https://forge.example/team/demo/issues/12)";

/// The note of an answer has links by the setting of now, and the record and the event none.
#[tokio::test]
async fn a_note_links_its_issues_by_the_setting_of_now() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.toml");
    std::fs::write(&path, "[owner]\n").unwrap();
    let fleet = Fleet::new().await;
    let live = Arc::new(Live::at(&path));
    let mut up = service::start(fleet.owner(), live).await.unwrap();
    fleet.question(&mut up).await;
    let c = fleet.said("r-1", start("The release cadence")).await;
    let notes = fleet.notes(1).await;
    assert!(!notes[0].2["text"].as_str().unwrap().contains(FORGE));

    std::fs::write(&path, format!("[owner]\nforge_url = \"{FORGE}/\"\n")).unwrap();
    fleet.said("r-2", accept(Q)).await;
    fleet.notes(2).await;
    fleet
        .said("r-3", say(&c, "After demo#12, not `demo#12`."))
        .await;
    let notes = fleet.notes(3).await;
    let has = |text: &str| {
        let mut all = notes.iter().map(|n| n.2["text"].as_str().unwrap());
        assert!(all.any(|t| t.contains(text)), "{text}: {notes:?}");
    };
    has(&format!("Drain wording ({LINK}): accept b"));
    has(&format!("After {LINK}, not `demo#12`."));
    assert_eq!(fleet.texts(&c).await[1], "After demo#12, not `demo#12`.");
    assert!(
        fleet
            .events()
            .iter()
            .all(|e| !e.2.to_string().contains(FORGE))
    );
}

/// What a person reads has the links, and the value is the record's.
#[tokio::test]
async fn the_commands_link_issues() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    fleet.said("r-1", accept(Q)).await;
    let hub = fleet.bus.connect("operator");
    let show = command::parse(&["show", Q]).unwrap();
    let plain = command::read(&hub, &show, None).await.unwrap();
    assert!(plain.text.contains(" demo#12 ") && !plain.text.contains("]("));
    let shown = command::read(&hub, &show, Some(FORGE)).await.unwrap();
    assert!(
        shown.text.contains(&format!("{LINK} Drain wording")),
        "{}",
        shown.text
    );
    assert!(
        shown
            .text
            .contains(&format!("by owner ({LINK}): Drain wording"))
    );
    // The seat that asked looks like an issue, and is none.
    assert!(shown.text.contains("seat impl-demo#12, opened"));
    assert_eq!(shown.value, plain.value);

    let done = since(&hub, &Start::Back, 20, Some(FORGE)).await.unwrap();
    assert!(
        done.text.contains(&format!("by owner ({LINK})")),
        "{}",
        done.text
    );
    let done = since(&hub, &Start::Back, 20, None).await.unwrap();
    assert!(done.text.contains("by owner (demo#12)"), "{}", done.text);
}

#[tokio::test]
async fn a_question_with_a_bare_number_is_refused() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    for (n, field) in ["title", "issue", "context", "question", "reason", "example"]
        .into_iter()
        .enumerate()
    {
        let mut asked = ask();
        asked[field] = json!(if field == "issue" {
            "#980"
        } else {
            "As in #980?"
        });
        let id = format!("bare-{n}");
        fleet.seat_says(worker(), Q, &id, asked).await;
        let Handled::Refused(why) = handled(&mut up, &id).await else {
            panic!("{field} is taken")
        };
        assert!(why.starts_with("#980 names no repository"), "{why}");
    }
    let mut asked = ask();
    asked["options"][0]["consequence"] = json!("It waits for #980.");
    fleet.seat_says(worker(), Q, "bare-option", asked).await;
    let refused = handled(&mut up, "bare-option").await;
    assert!(matches!(refused, Handled::Refused(_)), "{refused:?}");

    // None of them has left anything under the thread's id.
    let mut asked = ask();
    asked["context"] = json!("As in demo#980, `#980`.");
    fleet.seat_says(worker(), Q, "ask-1", asked).await;
    assert_eq!(handled(&mut up, "ask-1").await, Handled::Done);
}

/// The operator's lines are checked, and the owner's own words go as they were said.
#[test]
fn a_command_refuses_a_bare_number_in_its_lines() {
    let c = "c-00000001";
    for args in [
        &["decide", c, "--line", "Land #980 first"][..],
        &["correct", c, "d-1", "--line", "Land #980 first"],
        &["start", "--title", "On #980", "--body", "Go on."],
        &[
            "start", "--title", "On it", "--body", "Go on.", "--issue", "#980",
        ],
        &["decide", c, "--line", "Land it first", "--issue", "#980"],
        &["correct", c, "d-1", "--issue", "#980"],
    ] {
        let why = command::parse(args).unwrap_err().to_string();
        assert!(why.contains("#980 names no repository"), "{why}");
    }
    for args in [
        &["decide", c, "--line", "Land demo#980 first"][..],
        &["say", c, "--body", "Land #980 first"],
        &[
            "start", "--title", "On it", "--body", "Go on.", "--issue", "demo#980",
        ],
        // A thread can be about something else than an issue.
        &[
            "start",
            "--title",
            "On it",
            "--body",
            "Go on.",
            "--issue",
            "the release",
        ],
    ] {
        assert!(command::parse(args).is_ok(), "{args:?}");
    }
}
