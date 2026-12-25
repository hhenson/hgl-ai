//! Version 2 of the search (hgl-ai#4550): a list by labels, and one issue whole.
use super::*;

const WHO: &str = "bridge.host-a";

impl Forge {
    fn label(&mut self, number: u64, names: &[&str]) {
        let labels: Vec<_> = names.iter().map(|n| json!({ "name": n })).collect();
        self.items.get_mut(&number).unwrap()["labels"] = json!(labels);
    }
}

impl Rig {
    async fn ask_v2(&self, body: Value) -> Reply {
        answered_in(2, &self.texts, &self.clock, WHO, body).await
    }

    async fn v2(&self, body: Value) -> Value {
        let reply = self.ask_v2(body).await;
        let value = reply.value.unwrap_or_else(|| panic!("{:?}", reply.reason));
        let id = "forge-find-result.v2";
        assert!(crate::schema::accepts(id, &value), "{value}");
        value
    }

    async fn why(&self, body: Value) -> String {
        let reply = self.ask_v2(body).await;
        assert_eq!(reply.state, State::Refused, "{reply:?}");
        reply.reason.unwrap()
    }

    /// The issue in all its parts, each text put together, and how many parts there were.
    async fn whole(&self, number: u64) -> (Vec<Value>, usize) {
        self.whole_within(number, 256 << 10).await
    }

    async fn whole_within(&self, number: u64, limit: usize) -> (Vec<Value>, usize) {
        let (mut texts, mut parts) = (Vec::<Value>::new(), 0);
        let mut body = json!({"issue":{"repo":"alpha","number":number}});
        let mut goes_on = false;
        loop {
            let part = self.v2(body.clone()).await;
            let len = part.to_string().len();
            assert!(len <= limit, "{len} > {limit}: {part}");
            parts += 1;
            for mut text in part["issue"]["texts"].as_array().unwrap().clone() {
                let more = text.as_object_mut().unwrap().remove("goes_on").is_some();
                if goes_on {
                    let last = texts.last_mut().unwrap();
                    assert_eq!(last["comment"], text["comment"]);
                    let both = [&last["text"], &text["text"]].map(|t| t.as_str().unwrap());
                    last["text"] = json!(both.concat());
                } else {
                    texts.push(text);
                }
                goes_on = more;
            }
            let Some(next) = part.get("next") else {
                assert!(!goes_on);
                return (texts, parts);
            };
            body["after"] = next.clone();
        }
    }
}

fn numbers(found: &Value) -> Vec<u64> {
    let rows = found["issues"].as_array().unwrap().iter();
    rows.map(|row| row["issue"].as_u64().unwrap()).collect()
}

/// Six issues, of which 7 is closed, and the pull request 40.
fn labelled() -> Rig {
    let rig = Rig::new();
    {
        let mut forge = rig.forge();
        for n in [3, 5, 20, 21] {
            forge.item(n, "More", "", "2026-12-15T00:00:00Z");
        }
        for (n, names) in [
            (3, &["ready", "unit:forge"][..]),
            (5, &["ready", "bundled"]),
            (7, &["ready"]),
            (12, &["ready"]),
            (20, &["Ready"]),
            (40, &["ready"]),
        ] {
            forge.label(n, names);
        }
    }
    rig
}

#[tokio::test(start_paused = true)]
async fn a_list_is_by_labels_and_number_and_has_no_pull_request() {
    let rig = labelled();
    rig.once().await;
    let list = |more: Value| {
        let mut body = json!({"repos":["alpha"],"state":"open"});
        let more = more.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(more);
        body
    };
    let all = rig.v2(list(json!({}))).await;
    assert_eq!(numbers(&all), [3, 5, 12, 20, 21]);
    assert_eq!(
        all["issues"][0],
        json!({"repo":"alpha","issue":3,"title":"More","state":"open",
            "labels":["ready","unit:forge"],"created_at":"20261201T090000Z",
            "updated_at":"20261215T000000Z"})
    );
    for (more, expected) in [
        (json!({"labels":["ready"]}), &[3, 5, 12][..]),
        (json!({"labels":["ready","unit:forge"]}), &[3]),
        (
            json!({"labels":["ready"],"without_labels":["bundled","x"]}),
            &[3, 12],
        ),
        (json!({"state":"closed"}), &[7]),
        (json!({"to":"20261213T000000Z"}), &[12]),
        (json!({"labels":["absent"]}), &[]),
    ] {
        let found = rig.v2(list(more.clone())).await;
        assert_eq!(numbers(&found), expected, "{more}");
    }
    // A search has the labels too, and still the pull request.
    let found = rig.v2(json!({"words":"page","labels":["ready"]})).await;
    assert_eq!(numbers(&found), [40]);
    assert_eq!(found["issues"][0]["labels"], json!(["ready"]));
    // Version 1 passes over what it does not have, and gives what it gave.
    let old = rig.found(json!({"words":"page","labels":["absent"]})).await;
    assert_eq!(numbers(&old), [40]);
    assert!(old["issues"][0].get("labels").is_none());
}

#[tokio::test(start_paused = true)]
async fn a_list_goes_on_past_an_issue_that_changes_meanwhile() {
    let rig = labelled();
    rig.once().await;
    let mut body = json!({"repos":["alpha"],"state":"open","limit":2});
    let first = rig.v2(body.clone()).await;
    assert_eq!(numbers(&first), [3, 5]);
    rig.forge().item(20, "Moved", "", "2026-12-18T01:00:00Z");
    rig.hear(20);
    rig.once().await;
    body["after"] = first["next"].clone();
    let second = rig.v2(body.clone()).await;
    assert_eq!(numbers(&second), [12, 20]);
    body["after"] = second["next"].clone();
    let last = rig.v2(body.clone()).await;
    assert_eq!(numbers(&last), [21]);
    assert!(last.get("next").is_none());
    body["state"] = json!("closed");
    assert!(rig.why(body).await.contains("`after`"));
}

#[tokio::test(start_paused = true)]
async fn a_list_follows_the_order_of_the_repositories() {
    let mut rig = Rig::new();
    let both = ["alpha", "beta"].map(|name| {
        let mut repo = provider(rig.script.clone());
        repo.repo = name.into();
        repo
    });
    let dir = Some(rig.dir.path().to_owned());
    rig.texts = find::Texts::new(both.into(), dir, FindFigures::default(), None);
    rig.once().await;
    rig.forge().item(13, "New", "", "2026-12-18T01:00:00Z");
    rig.hear(13);
    rig.once().await;
    let mut body = json!({"repos":["beta","alpha","Beta"],"state":"open","limit":2});
    let first = rig.v2(body.clone()).await;
    let place = |row: &Value| format!("{}#{}", row["repo"].as_str().unwrap(), row["issue"]);
    let places =
        |v: &Value| -> Vec<String> { v["issues"].as_array().unwrap().iter().map(place).collect() };
    assert_eq!(places(&first), ["beta#12", "alpha#12"]);
    body["after"] = first["next"].clone();
    assert_eq!(places(&rig.v2(body).await), ["alpha#13"]);
}

#[tokio::test(start_paused = true)]
async fn a_list_with_labels_while_the_copy_is_filled_says_so() {
    let mut rig = labelled();
    // The repository and the first page. The comment of 40 fails, and so does the next page.
    rig.forge().left = Some(2);
    rig.once().await;
    let body = json!({"repos":["alpha"],"state":"open","labels":["ready"]});
    let part = rig.v2(body.clone()).await;
    assert_eq!(numbers(&part), [3, 5, 12]);
    assert_eq!(
        (&part["filling"], &part["as_of"]),
        (&json!(true), &json!(NEVER))
    );
    let missing = json!({"issue":{"repo":"alpha","number":99}});
    let why = rig.why(missing.clone()).await;
    assert!(why.contains("still being filled"), "{why}");
    // A copy without the labels, from before them, is not taken for a whole one.
    rig.forge().left = None;
    rig.clock.pass(1);
    rig.once().await;
    assert!(rig.v2(body.clone()).await.get("filling").is_none());
    let mark = rig.dir.path().join("alpha/copy.json");
    let mut old: Value = serde_json::from_slice(&std::fs::read(&mark).unwrap()).unwrap();
    old["v"] = json!(1);
    std::fs::write(&mark, old.to_string()).unwrap();
    rig.restart();
    rig.forge().left = Some(1);
    rig.once().await;
    let empty = rig.v2(body.clone()).await;
    assert_eq!((numbers(&empty), &empty["filling"]), (vec![], &json!(true)));
    rig.forge().left = None;
    rig.clock.pass(1);
    rig.once().await;
    assert_eq!(numbers(&rig.v2(body).await), [3, 5, 12]);
    let why = rig.why(missing).await;
    assert!(why.ends_with("is not in the copy of the issues"), "{why}");
}

#[tokio::test(start_paused = true)]
async fn labels_that_change_without_a_new_time_are_found_by_the_next_full_read() {
    let rig = labelled();
    rig.once().await;
    rig.forge().label(21, &["ready"]);
    rig.clock.pass(7);
    rig.once().await;
    let body = json!({"repos":["alpha"],"state":"open","labels":["ready"]});
    assert_eq!(numbers(&rig.v2(body).await), [3, 5, 12, 21]);
}

#[tokio::test(start_paused = true)]
async fn one_issue_is_given_whole() {
    let rig = Rig::new();
    rig.forge()
        .comment(12, 902, "And one more.", "2026-12-12T12:00:00Z");
    rig.forge().label(12, &["ready"]);
    rig.once().await;
    let body = json!({"issue":{"repo":"Alpha","number":12}});
    assert_eq!(
        rig.v2(body).await,
        json!({"as_of":utc_stamp(rig.clock.now()),"issue":{"repo":"alpha","issue":12,
        "title":"Passkeys","state":"open","labels":["ready"],
        "created_at":"20261201T090000Z","updated_at":"20261212T100000Z","texts":[
            {"by":"ada","at":"20261201T090000Z","text":"One for each device."},
            {"comment":902,"by":"bob","at":"20261212T120000Z","text":"And one more."},
        ]}})
    );
}

#[tokio::test(start_paused = true)]
async fn an_issue_with_more_text_than_one_answer_holds_comes_in_parts() {
    let rig = Rig::new();
    // Characters of several bytes, and some that JSON writes longer.
    let long = "\u{1}é\"\n".repeat(70_000);
    rig.forge().item(50, "Long", &long, "2026-12-17T00:00:00Z");
    for id in 1..=3 {
        let text = format!("{id}{}", "x".repeat(100_000));
        rig.forge().comment(50, id, &text, "2026-12-17T00:00:00Z");
    }
    rig.once().await;
    let (texts, parts) = rig.whole(50).await;
    assert!(parts > 3, "{parts}");
    assert_eq!(texts.len(), 4);
    assert_eq!(texts[0]["text"], long.as_str());
    for (id, comment) in (1..).zip(&texts[1..]) {
        let text = format!("{id}{}", "x".repeat(100_000));
        assert_eq!(
            (&comment["comment"], &comment["text"]),
            (&json!(id), &json!(text))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn whole_issue_parts_follow_configured_answer_bytes() {
    let mut rig = Rig::new();
    let body = "abcdefghij".repeat(20);
    rig.forge().item(50, "Short", &body, "2026-12-17T00:00:00Z");
    let figures = FindFigures {
        answer_bytes: 340,
        ..FindFigures::default()
    };
    let repo = provider(rig.script.clone());
    let dir = Some(rig.dir.path().to_owned());
    rig.texts = find::Texts::new(vec![repo], dir, figures, None);
    rig.once().await;
    let (texts, parts) = rig.whole_within(50, 340).await;
    assert!(parts > 1, "{parts}");
    assert_eq!(texts.len(), 1);
    assert_eq!(texts[0]["text"], body);

    // Cursor sizing follows the actual cut: 283 bytes fits a 1-byte first page with `-0-1`,
    // 292 bytes settles on 9 bytes with `-0-9` at the 1-to-2-digit offset boundary without
    // oscillating, and 282/160 bytes cannot fit minimum content and are refused.
    for (answer_bytes, expected_len, expected_text, suffix) in [
        (283, 283, "a", "-0-1"),
        (292, 291, "abcdefghi", "-0-9"),
    ] {
        let tight = FindFigures {
            answer_bytes,
            ..FindFigures::default()
        };
        let repo = provider(rig.script.clone());
        let dir = Some(rig.dir.path().to_owned());
        rig.texts = find::Texts::new(vec![repo], dir, tight, None);
        rig.once().await;
        let first = rig.v2(json!({"issue":{"repo":"alpha","number":50}})).await;
        assert_eq!(first.to_string().len(), expected_len, "{first}");
        assert_eq!(first["issue"]["texts"][0]["text"], expected_text);
        let next = first["next"].as_str().unwrap();
        assert!(next.ends_with(suffix), "{first}");
    }

    for small in [282, 160] {
        let figures = FindFigures {
            answer_bytes: small,
            ..FindFigures::default()
        };
        let repo = provider(rig.script.clone());
        let dir = Some(rig.dir.path().to_owned());
        rig.texts = find::Texts::new(vec![repo], dir, figures, None);
        rig.once().await;
        let why = rig.why(json!({"issue":{"repo":"alpha","number":50}})).await;
        assert!(why.contains("answer_bytes"), "{small}: {why}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_part_after_a_text_that_changed_is_refused() {
    let rig = Rig::new();
    let long = "a".repeat(300_000);
    rig.forge().item(50, "Long", &long, "2026-12-17T00:00:00Z");
    rig.once().await;
    let mut body = json!({"issue":{"repo":"alpha","number":50}});
    body["after"] = rig.v2(body.clone()).await["next"].clone();
    // A new comment changes nothing that was given.
    rig.forge().comment(50, 9, "new", "2026-12-18T01:00:00Z");
    rig.hear(50);
    rig.once().await;
    let rest = rig.v2(body.clone()).await;
    assert_eq!(rest["issue"]["texts"].as_array().unwrap().len(), 2);
    // Its end was not given yet, but the text that it is of was begun.
    let edited = format!("{long}b");
    rig.forge().items.get_mut(&50).unwrap()["body"] = json!(edited);
    rig.hear(50);
    rig.once().await;
    let why = rig.why(body.clone()).await;
    assert!(why.contains("has changed"), "{why}");
    for after in ["p-0002", "x-y-0-0", "x-y-z-0"] {
        body["after"] = json!(after);
        let why = rig.why(body.clone()).await;
        assert!(why.contains("not the `next`"), "{why}");
    }
}

#[tokio::test(start_paused = true)]
async fn one_issue_and_a_list_of_a_private_repository_are_for_the_operator_only() {
    let rig = Rig::new();
    rig.forge().private = true;
    rig.once().await;
    for body in [
        json!({"issue":{"repo":"alpha","number":12}}),
        json!({"repos":["alpha"],"state":"open"}),
    ] {
        let why = rig.why(body.clone()).await;
        assert!(why.contains("alpha"), "{why}");
        let reply = answered_in(2, &rig.texts, &rig.clock, "operator", body).await;
        assert_eq!(reply.state, State::Done);
    }
}

#[tokio::test(start_paused = true)]
async fn an_issue_whose_file_is_gone_is_read_again() {
    let rig = Rig::filled().await;
    std::fs::remove_file(rig.dir.path().join("alpha/12.json")).unwrap();
    let body = json!({"issue":{"repo":"alpha","number":12}});
    assert!(rig.why(body.clone()).await.contains("ask again later"));
    rig.once().await;
    assert_eq!(rig.v2(body).await["issue"]["title"], "Passkeys");
}

#[tokio::test(start_paused = true)]
async fn another_version_or_form_is_refused() {
    let rig = Rig::filled().await;
    let list = json!({"repos":["alpha"],"state":"open"});
    for (v, body) in [
        (1, list.clone()),
        (3, list),
        (2, json!({"repos":["alpha"]})),
        (2, json!({"repos":[],"state":"open"})),
        (2, json!({"words":"\"\""})),
        (2, json!({"repos":["other"],"state":"open"})),
        (2, json!({"issue":{"repo":"other","number":12}})),
    ] {
        let reply = answered_in(v, &rig.texts, &rig.clock, "operator", body.clone()).await;
        assert_eq!(reply.state, State::Refused, "{v} {body}");
    }
}
